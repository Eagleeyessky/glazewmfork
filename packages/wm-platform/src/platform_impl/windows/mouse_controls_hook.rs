use std::{
  cell::RefCell,
  collections::HashSet,
  sync::{
    atomic::{AtomicU32, AtomicU8, Ordering},
    Arc, OnceLock, RwLock,
  },
};

use tokio::sync::mpsc;
use windows::Win32::{
  Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM},
  UI::{
    Input::KeyboardAndMouse::{
      GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD,
      KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LCONTROL, VK_LMENU,
      VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
    },
    WindowsAndMessaging::{
      CallNextHookEx, GetAncestor, GetSystemMetrics, SetWindowsHookExW,
      UnhookWindowsHookEx, WindowFromPoint, GA_ROOT, HHOOK,
      MSLLHOOKSTRUCT, SM_SWAPBUTTON, WH_MOUSE_LL, WM_LBUTTONDOWN,
      WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP,
    },
  },
};

use crate::{
  mouse_controls_hook::{
    modifiers_match_exact, physical_mouse_vk, MOD_ALT, MOD_CTRL,
    MOD_SHIFT, MOD_WIN,
  },
  Dispatcher, MouseControlEvent, MouseControlModifiers, Point, WindowId,
};

/// Active button state constants for [`HookSharedState::active_button`].
const BUTTON_NONE: u8 = 0;
const BUTTON_LEFT: u8 = 1;
const BUTTON_RIGHT: u8 = 2;

/// `LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED` flags on `MSLLHOOKSTRUCT`.
const LLMHF_ANY_INJECTED: u32 = 0x0000_0001 | 0x0000_0002;

/// Minimum interval (ms) between emitted `DragMove` events (~125 Hz).
const DRAG_MOVE_MIN_INTERVAL_MS: u32 = 8;

/// Unassigned virtual-key code used as a harmless mask key to suppress
/// `Alt` menu-bar activation (`SC_KEYMENU`) and `Win` Start Menu popups.
const VK_MENU_MASK: u16 = 0xE8;

/// Sets of managed, non-minimized, non-fullscreen root HWNDs eligible for
/// modifier + mouse drag (`move_hwnds`) and resize (`resize_hwnds`).
///
/// Checked non-blockingly (`try_read`) inside `WH_MOUSE_LL` so clicks on
/// the desktop, taskbar, Start Menu, ignored apps, fullscreen games, or
/// non-resizable windows (on right-click) pass straight through to the OS.
#[derive(Default)]
struct EligibleTargets {
  move_hwnds: HashSet<isize>,
  resize_hwnds: HashSet<isize>,
}

fn eligible_target_hwnds() -> &'static RwLock<EligibleTargets> {
  static TARGETS: OnceLock<RwLock<EligibleTargets>> = OnceLock::new();
  TARGETS.get_or_init(|| RwLock::new(EligibleTargets::default()))
}

pub(crate) fn update_mouse_control_targets(
  move_targets: impl IntoIterator<Item = WindowId>,
  resize_targets: impl IntoIterator<Item = WindowId>,
) {
  let next_move: HashSet<isize> = move_targets.into_iter().map(|id| id.0).collect();
  let next_resize: HashSet<isize> =
    resize_targets.into_iter().map(|id| id.0).collect();

  // Skip acquiring the exclusive write lock when target sets are unchanged
  // so `WH_MOUSE_LL`'s non-blocking `try_read()` never drops a click.
  if let Ok(read_guard) = eligible_target_hwnds().read() {
    if read_guard.move_hwnds == next_move
      && read_guard.resize_hwnds == next_resize
    {
      return;
    }
  }

  let mut guard = eligible_target_hwnds()
    .write()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  guard.move_hwnds = next_move;
  guard.resize_hwnds = next_resize;
}

pub(crate) fn remove_mouse_control_target(window_id: WindowId) {
  let mut guard = eligible_target_hwnds()
    .write()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  guard.move_hwnds.remove(&window_id.0);
  guard.resize_hwnds.remove(&window_id.0);
}

fn is_point_over_eligible_window(
  pt: windows::Win32::Foundation::POINT,
  is_resize: bool,
) -> bool {
  let raw_hwnd = unsafe { WindowFromPoint(pt) };
  if raw_hwnd.0 == 0 {
    return false;
  }
  let root = unsafe { GetAncestor(raw_hwnd, GA_ROOT) };
  let check_handle = if root.0 != 0 { root.0 } else { raw_hwnd.0 };

  eligible_target_hwnds().try_read().is_ok_and(|targets| {
    if is_resize {
      targets.resize_hwnds.contains(&check_handle)
    } else {
      targets.move_hwnds.contains(&check_handle)
    }
  })
}

struct HookSharedState {
  required_modifiers: AtomicU8,
  active_button: AtomicU8,
  /// Bitmask (`BUTTON_LEFT | BUTTON_RIGHT`) of button-up events that must
  /// still be swallowed after cancelling an active drag via the opposite
  /// mouse button so the underlying app never receives an orphaned up.
  swallow_next_up: AtomicU8,
  last_move_time_ms: AtomicU32,
  event_tx: mpsc::UnboundedSender<MouseControlEvent>,
}

thread_local! {
  static MOUSE_HOOK_STATE: RefCell<Option<Arc<HookSharedState>>> =
    const { RefCell::new(None) };
}

/// Windows `WH_MOUSE_LL` implementation of [`crate::MouseControlsHook`].
pub(crate) struct MouseControlsHook {
  handle: Option<isize>,
  shared: Arc<HookSharedState>,
  dispatcher: Dispatcher,
}

impl MouseControlsHook {
  pub(crate) fn new(
    enabled: bool,
    modifiers: MouseControlModifiers,
    event_tx: mpsc::UnboundedSender<MouseControlEvent>,
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    let shared = Arc::new(HookSharedState {
      required_modifiers: AtomicU8::new(modifiers.to_bits()),
      active_button: AtomicU8::new(BUTTON_NONE),
      swallow_next_up: AtomicU8::new(0),
      last_move_time_ms: AtomicU32::new(0),
      event_tx,
    });

    let mut hook = Self {
      handle: None,
      shared,
      dispatcher: dispatcher.clone(),
    };

    if enabled {
      hook.install()?;
    }

    Ok(hook)
  }

  pub(crate) fn update(
    &mut self,
    enabled: bool,
    modifiers: MouseControlModifiers,
  ) -> crate::Result<()> {
    self
      .shared
      .required_modifiers
      .store(modifiers.to_bits(), Ordering::SeqCst);

    if enabled {
      if self.handle.is_none() {
        self.install()?;
      }
    } else {
      self.uninstall();
    }

    Ok(())
  }

  fn install(&mut self) -> crate::Result<()> {
    if self.handle.is_some() {
      return Ok(());
    }

    let shared = Arc::clone(&self.shared);
    let handle = self.dispatcher.dispatch_sync(move || {
      MOUSE_HOOK_STATE.with(|slot| {
        *slot.borrow_mut() = Some(shared);
      });

      let res = unsafe {
        SetWindowsHookExW(
          WH_MOUSE_LL,
          Some(Self::hook_proc),
          HINSTANCE::default(),
          0,
        )
      };

      if res.is_err() {
        MOUSE_HOOK_STATE.with(|slot| {
          *slot.borrow_mut() = None;
        });
      }

      res.map(|h| h.0)
    })??;

    self.handle = Some(handle);
    Ok(())
  }

  fn uninstall(&mut self) {
    let Some(raw_handle) = self.handle.take() else {
      return;
    };

    self.shared.swallow_next_up.store(0, Ordering::SeqCst);

    // If a drag was in flight when disabled or shut down, notify the WM so
    // it never stays stuck in an active drag state.
    if self
      .shared
      .active_button
      .swap(BUTTON_NONE, Ordering::SeqCst)
      != BUTTON_NONE
    {
      let _ = self
        .shared
        .event_tx
        .send(MouseControlEvent::DragEnd { position: None });
    }

    let _ = self.dispatcher.dispatch_sync(move || {
      let _ = unsafe { UnhookWindowsHookEx(HHOOK(raw_handle)) };
      MOUSE_HOOK_STATE.with(|slot| {
        *slot.borrow_mut() = None;
      });
    });
  }

  #[allow(clippy::too_many_lines)]
  extern "system" fn hook_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
  ) -> LRESULT {
    if code < 0 || lparam.0 == 0 {
      return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    #[allow(clippy::cast_possible_truncation)]
    let msg = wparam.0 as u32;

    // Fast path: only inspect the five messages we care about.
    if msg != WM_MOUSEMOVE
      && msg != WM_LBUTTONDOWN
      && msg != WM_LBUTTONUP
      && msg != WM_RBUTTONDOWN
      && msg != WM_RBUTTONUP
    {
      return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let should_swallow = MOUSE_HOOK_STATE.with(|slot| {
      let borrow = slot.borrow();
      let Some(shared) = borrow.as_ref() else {
        return false;
      };

      let active = shared.active_button.load(Ordering::Relaxed);

      // Ultra-fast path: 99.9%+ of calls are `WM_MOUSEMOVE` while not
      // dragging. Zero Win32 API calls, zero locks, ~5 ns.
      if active == BUTTON_NONE && msg == WM_MOUSEMOVE {
        return false;
      }

      // SAFETY: `code >= 0` and `lparam != 0` guarantee `lparam` points
      // to a valid `MSLLHOOKSTRUCT`.
      let info = unsafe { *(lparam.0 as *const MSLLHOOKSTRUCT) };

      // Ignore synthetic/injected events (such as `NativeWindow::focus`).
      if info.flags & LLMHF_ANY_INJECTED != 0 {
        return false;
      }

      let pos = Point {
        x: info.pt.x,
        y: info.pt.y,
      };

      match msg {
        WM_MOUSEMOVE => {
          // UIPI self-healing: if the button was released over an elevated
          // or UAC window, Windows omits `WM_*BUTTONUP`. Verify live
          // Throttle move emissions & UIPI button-up liveness checks using
          // the OS-provided tick timestamp so 1–8 kHz gaming mice don't
          // hammer `GetSystemMetrics` / `GetAsyncKeyState` on every move.
          let last = shared.last_move_time_ms.load(Ordering::Relaxed);
          if info.time.wrapping_sub(last) >= DRAG_MOVE_MIN_INTERVAL_MS {
            shared.last_move_time_ms.store(info.time, Ordering::Relaxed);

            // UIPI / elevated-window liveness check: verify the real
            // physical button state (accounting for `SM_SWAPBUTTON` on
            // left-handed mice!) so a drag can never stick or falsely abort.
            let buttons_swapped =
              unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
            let still_held = match active {
              BUTTON_LEFT => is_vk_down(VIRTUAL_KEY(physical_mouse_vk(
                false,
                buttons_swapped,
              ))),
              BUTTON_RIGHT => is_vk_down(VIRTUAL_KEY(physical_mouse_vk(
                true,
                buttons_swapped,
              ))),
              _ => false,
            };
            if !still_held {
              shared.active_button.store(BUTTON_NONE, Ordering::SeqCst);
              shared.swallow_next_up.store(0, Ordering::SeqCst);
              let _ = shared
                .event_tx
                .send(MouseControlEvent::DragEnd { position: None });
              return false;
            }

            let _ = shared
              .event_tx
              .send(MouseControlEvent::DragMove { position: pos });
          }
          // Never swallow mouse moves so the OS cursor moves normally.
          false
        }
        WM_LBUTTONDOWN => {
          if active != BUTTON_NONE {
            shared.active_button.store(BUTTON_NONE, Ordering::SeqCst);
            shared
              .swallow_next_up
              .fetch_or(active | BUTTON_LEFT, Ordering::SeqCst);
            let _ = shared
              .event_tx
              .send(MouseControlEvent::DragEnd { position: None });
            return true;
          }

          let required = shared.required_modifiers.load(Ordering::Relaxed);
          if modifiers_match_exact(required, current_modifier_bits())
            && is_point_over_eligible_window(info.pt, false)
          {
            shared.active_button.store(BUTTON_LEFT, Ordering::SeqCst);
            shared
              .swallow_next_up
              .fetch_and(!BUTTON_LEFT, Ordering::SeqCst);
            shared.last_move_time_ms.store(info.time, Ordering::Relaxed);
            let _ = shared
              .event_tx
              .send(MouseControlEvent::MoveStart { position: pos });
            return true;
          }

          // Clear any stale orphaned-up swallow bit (e.g. if an earlier
          // cancelled drag ended over an elevated UIPI window) so normal
          // clicks never lose their `WM_LBUTTONUP`.
          shared
            .swallow_next_up
            .fetch_and(!BUTTON_LEFT, Ordering::SeqCst);
          false
        }
        WM_RBUTTONDOWN => {
          if active != BUTTON_NONE {
            shared.active_button.store(BUTTON_NONE, Ordering::SeqCst);
            shared
              .swallow_next_up
              .fetch_or(active | BUTTON_RIGHT, Ordering::SeqCst);
            let _ = shared
              .event_tx
              .send(MouseControlEvent::DragEnd { position: None });
            return true;
          }

          let required = shared.required_modifiers.load(Ordering::Relaxed);
          if modifiers_match_exact(required, current_modifier_bits())
            && is_point_over_eligible_window(info.pt, true)
          {
            shared.active_button.store(BUTTON_RIGHT, Ordering::SeqCst);
            shared
              .swallow_next_up
              .fetch_and(!BUTTON_RIGHT, Ordering::SeqCst);
            shared.last_move_time_ms.store(info.time, Ordering::Relaxed);
            let _ = shared
              .event_tx
              .send(MouseControlEvent::ResizeStart { position: pos });
            return true;
          }

          shared
            .swallow_next_up
            .fetch_and(!BUTTON_RIGHT, Ordering::SeqCst);
          false
        }
        WM_LBUTTONUP => {
          if active == BUTTON_LEFT {
            shared.active_button.store(BUTTON_NONE, Ordering::SeqCst);
            let _ = shared
              .event_tx
              .send(MouseControlEvent::DragEnd {
                position: Some(pos),
              });
            return true;
          }
          let prev = shared
            .swallow_next_up
            .fetch_and(!BUTTON_LEFT, Ordering::SeqCst);
          (prev & BUTTON_LEFT) != 0
        }
        WM_RBUTTONUP => {
          if active == BUTTON_RIGHT {
            shared.active_button.store(BUTTON_NONE, Ordering::SeqCst);
            let _ = shared
              .event_tx
              .send(MouseControlEvent::DragEnd {
                position: Some(pos),
              });
            return true;
          }
          let prev = shared
            .swallow_next_up
            .fetch_and(!BUTTON_RIGHT, Ordering::SeqCst);
          (prev & BUTTON_RIGHT) != 0
        }
        _ => false,
      }
    });

    if should_swallow {
      return LRESULT(1);
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
  }
}

impl Drop for MouseControlsHook {
  fn drop(&mut self) {
    self.uninstall();
  }
}

fn is_vk_down(vk: VIRTUAL_KEY) -> bool {
  #[allow(clippy::cast_sign_loss)]
  let state = unsafe { GetAsyncKeyState(i32::from(vk.0)) } as u16;
  (state & 0x8000) != 0
}

/// Reads the live pressed modifier bitmask across all four modifier
/// families (`Alt`, `Win`, `Ctrl`, `Shift`).
fn current_modifier_bits() -> u8 {
  let mut bits = 0u8;
  if is_vk_down(VK_LMENU) || is_vk_down(VK_RMENU) {
    bits |= MOD_ALT;
  }
  if is_vk_down(VK_LWIN) || is_vk_down(VK_RWIN) {
    bits |= MOD_WIN;
  }
  if is_vk_down(VK_LCONTROL) || is_vk_down(VK_RCONTROL) {
    bits |= MOD_CTRL;
  }
  if is_vk_down(VK_LSHIFT) || is_vk_down(VK_RSHIFT) {
    bits |= MOD_SHIFT;
  }
  bits
}

/// Implements [`crate::suppress_modifier_menu`].
pub(crate) fn suppress_modifier_menu() {
  let inputs = [
    INPUT {
      r#type: INPUT_KEYBOARD,
      Anonymous: INPUT_0 {
        ki: KEYBDINPUT {
          wVk: VIRTUAL_KEY(VK_MENU_MASK),
          ..Default::default()
        },
      },
    },
    INPUT {
      r#type: INPUT_KEYBOARD,
      Anonymous: INPUT_0 {
        ki: KEYBDINPUT {
          wVk: VIRTUAL_KEY(VK_MENU_MASK),
          dwFlags: KEYEVENTF_KEYUP,
          ..Default::default()
        },
      },
    },
  ];

  #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
  unsafe {
    let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
  }
}

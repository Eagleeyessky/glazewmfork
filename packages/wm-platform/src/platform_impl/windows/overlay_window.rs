use std::{
  collections::VecDeque,
  sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex, OnceLock,
  },
};

use windows::{
  core::w,
  Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
    Graphics::{
      Dwm::DwmFlush,
      Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
        SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP,
        HDC, HGDIOBJ,
      },
    },
    System::{
      LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId,
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
      GetMessageW, GetWindow, GetWindowLongPtrW, PeekMessageW,
      PostThreadMessageW, RegisterClassW, SetWindowPos, ShowWindow,
      TranslateMessage, UpdateLayeredWindow, GWL_EXSTYLE, GW_HWNDPREV,
      HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, MSG, PM_NOREMOVE,
      SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
      SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA, UPDATE_LAYERED_WINDOW_FLAGS,
      WM_APP, WM_USER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    },
  },
};

use crate::{
  overlay_window::{
    overlay_corner_margin, rasterize_overlay_bgra, ClearRegion,
  },
  Dispatcher, OverlayStyle, OverlayZOrder, Rect,
};

const WM_OVERLAY_WAKE: u32 = WM_APP + 42;

/// Dedicated background Win32 UI thread exclusively for overlay HWND
/// creation, DIB rasterization, `UpdateLayeredWindow`, and z-order
/// updates.
///
/// Completely isolates heavy GDI/SDF work from the `WH_KEYBOARD_LL` event
/// loop thread so animations and drag previews can never induce keyboard
/// hook lag or trigger `LowLevelHooksTimeout`.
type OverlayTask = (u64, Box<dyn FnOnce() + Send>);

struct OverlayThread {
  thread_id: u32,
  next_task_id: AtomicU64,
  tasks: Mutex<VecDeque<OverlayTask>>,
}

impl OverlayThread {
  fn global() -> &'static Arc<Self> {
    static THREAD: OnceLock<Arc<OverlayThread>> = OnceLock::new();
    THREAD.get_or_init(|| {
      let (tx, rx) = std::sync::mpsc::channel::<u32>();
      let queue_holder: Arc<OnceLock<Arc<OverlayThread>>> =
        Arc::new(OnceLock::new());
      let worker_holder = Arc::clone(&queue_holder);

      let _ = std::thread::Builder::new()
        .name("glazewm-overlay".to_string())
        .spawn(move || {
          // Force Win32 to create this thread's message queue *before*
          // publishing its thread ID so the first `PostThreadMessageW` can
          // never fail with `ERROR_INVALID_THREAD_ID`.
          let mut msg = MSG::default();
          unsafe {
            let _ = PeekMessageW(
              &raw mut msg,
              None,
              WM_USER,
              WM_USER,
              PM_NOREMOVE,
            );
          }

          let tid = unsafe { GetCurrentThreadId() };
          let _ = tx.send(tid);

          while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 > 0 {
            if msg.message == WM_OVERLAY_WAKE {
              if let Some(ov_thread) = worker_holder.get() {
                loop {
                  let task = {
                    let mut q = ov_thread
                      .tasks
                      .lock()
                      .unwrap_or_else(std::sync::PoisonError::into_inner);
                    q.pop_front()
                  };
                  match task {
                    Some((_, f)) => f(),
                    None => break,
                  }
                }
              }
            } else {
              unsafe {
                let _ = TranslateMessage(&raw const msg);
                DispatchMessageW(&raw const msg);
              }
            }
          }
        });

      let thread_id = rx.recv().unwrap_or(0);
      let thread = Arc::new(Self {
        thread_id,
        next_task_id: AtomicU64::new(1),
        tasks: Mutex::new(VecDeque::new()),
      });
      let _ = queue_holder.set(Arc::clone(&thread));
      thread
    })
  }

  fn post(&self, task: impl FnOnce() + Send + 'static) -> bool {
    if self.thread_id == 0 {
      return false;
    }
    let task_id = self.next_task_id.fetch_add(1, Ordering::Relaxed);
    {
      let mut q = self
        .tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      q.push_back((task_id, Box::new(task)));
    }
    let posted = unsafe {
      PostThreadMessageW(
        self.thread_id,
        WM_OVERLAY_WAKE,
        WPARAM(0),
        LPARAM(0),
      )
    }
    .is_ok();
    if !posted {
      let mut q = self
        .tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      if let Some(pos) = q.iter().rposition(|(id, _)| *id == task_id) {
        let _ = q.remove(pos);
      }
    }
    posted
  }
}

/// Coalesced overlay operation pending execution on the dedicated overlay
/// thread.
#[derive(Clone, PartialEq)]
enum PendingOverlayOp {
  Show {
    rect: Rect,
    style: OverlayStyle,
    z_order: OverlayZOrder,
  },
  /// Lightweight z-order check without re-rasterizing or moving the
  /// surface (recovers cleanly if another window briefly raised above
  /// it).
  VerifyZOrder(OverlayZOrder),
  Hide,
}

/// Posts a task onto the dedicated `glazewm-overlay` Win32 UI thread.
pub(super) fn post_on_overlay_thread(
  task: impl FnOnce() + Send + 'static,
) -> bool {
  OverlayThread::global().post(task)
}

/// Persistent reusable high-water-mark 32-bit top-down BGRA DIB surface
/// owned exclusively by the dedicated overlay thread.
///
/// Allocated in 256 px quantized buckets so animated window resizes reuse
/// the existing DIB with zero GDI allocations or kernel zero-page faults.
struct CachedDib {
  mem_dc: isize,
  hbitmap: isize,
  prev_obj: isize,
  bits: usize,
  capacity: (u32, u32),
}

impl CachedDib {
  /// Maximum single overlay dimension (guards against absurd YAML values).
  const MAX_DIM: u32 = 8192;

  fn quantize_dim(dim: u32) -> u32 {
    dim.saturating_add(255) & !255
  }

  fn create(width: u32, height: u32) -> Option<Self> {
    let cap_w = Self::quantize_dim(width).clamp(256, Self::MAX_DIM);
    let cap_h = Self::quantize_dim(height).clamp(256, Self::MAX_DIM);
    if width == 0
      || height == 0
      || width > Self::MAX_DIM
      || height > Self::MAX_DIM
    {
      return None;
    }

    // Passing `None` creates a memory DC compatible with the current
    // screen without acquiring/releasing `GetDC(None)` on every frame.
    let mem_dc = unsafe { CreateCompatibleDC(None) };
    if mem_dc.is_invalid() {
      return None;
    }

    #[allow(clippy::cast_possible_wrap)]
    let bmi = BITMAPINFO {
      bmiHeader: BITMAPINFOHEADER {
        #[allow(clippy::cast_possible_truncation)]
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: cap_w as i32,
        // Negative height creates a top-down DIB so row 0 is at the top.
        biHeight: -(cap_h as i32),
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
      },
      ..Default::default()
    };

    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let Ok(hbitmap) = (unsafe {
      CreateDIBSection(
        mem_dc,
        &raw const bmi,
        DIB_RGB_COLORS,
        &raw mut bits,
        None,
        0,
      )
    }) else {
      unsafe {
        let _ = DeleteDC(mem_dc);
      }
      return None;
    };

    if bits.is_null() {
      unsafe {
        let _ = DeleteObject(hbitmap);
        let _ = DeleteDC(mem_dc);
      }
      return None;
    }

    let prev_obj = unsafe { SelectObject(mem_dc, hbitmap) };

    Some(Self {
      mem_dc: mem_dc.0,
      hbitmap: hbitmap.0,
      prev_obj: prev_obj.0,
      bits: bits as usize,
      capacity: (cap_w, cap_h),
    })
  }

  fn release(self) {
    drop(self);
  }
}

impl Drop for CachedDib {
  fn drop(&mut self) {
    if self.mem_dc != 0 {
      unsafe {
        let mem_dc = HDC(self.mem_dc);
        SelectObject(mem_dc, HGDIOBJ(self.prev_obj));
        let _ = DeleteObject(HBITMAP(self.hbitmap));
        let _ = DeleteDC(mem_dc);
      }
      self.mem_dc = 0;
      self.hbitmap = 0;
      self.prev_obj = 0;
      self.bits = 0;
    }
  }
}

/// Lightweight caller-facing queue state (held only for nanoseconds).
struct MailboxState {
  destroyed: bool,
  last_requested: Option<PendingOverlayOp>,
  pending: Option<PendingOverlayOp>,
}

/// Tracks what was last rasterized into a reused DIB so subsequent frames
/// clear only the minimal dirty region instead of zeroing the full
/// capacity buffer (up to 35 MB on 4K).
#[derive(Clone, Copy, Debug)]
enum PrevDibPaint {
  Unknown,
  HollowRing { w: u32, h: u32, margin: usize },
  FilledRect { w: u32, h: u32 },
}

/// Win32 state accessed exclusively on the dedicated overlay thread (no
/// contention with callers or `WH_KEYBOARD_LL`).
struct WorkerLocalState {
  hwnd: isize,
  always_topmost: bool,
  current_topmost: bool,
  last_pos: Option<(i32, i32)>,
  last_size: (u32, u32),
  last_style: Option<OverlayStyle>,
  prev_paint: PrevDibPaint,
  cached_dib: Option<CachedDib>,
  visible: bool,
}

struct OverlayInner {
  mailbox: Mutex<MailboxState>,
  worker: Mutex<WorkerLocalState>,
  dispatch_scheduled: AtomicBool,
}

impl Drop for OverlayInner {
  fn drop(&mut self) {
    {
      let mut mb = self
        .mailbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      mb.destroyed = true;
      mb.pending = None;
    }

    let (raw_hwnd, dib) = {
      let mut wk = self
        .worker
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      wk.visible = false;
      let h = wk.hwnd;
      wk.hwnd = 0;
      let d = wk.cached_dib.take();
      (h, d)
    };

    if raw_hwnd != 0 || dib.is_some() {
      let _ = OverlayThread::global().post(move || {
        if let Some(dib) = dib {
          dib.release();
        }
        if raw_hwnd != 0 {
          let _ = unsafe { DestroyWindow(HWND(raw_hwnd)) };
        }
      });
    }
  }
}

/// Platform-specific Windows implementation of [`crate::OverlayWindow`].
#[derive(Clone)]
pub(crate) struct OverlayWindow {
  inner: Arc<OverlayInner>,
}

impl OverlayWindow {
  /// Creates a lazily-initialized Win32 layered overlay window backed by
  /// the dedicated overlay thread.
  pub(crate) fn new(topmost: bool, _dispatcher: Dispatcher) -> Self {
    // Ensure the dedicated overlay thread is started up front.
    let _ = OverlayThread::global();

    Self {
      inner: Arc::new(OverlayInner {
        mailbox: Mutex::new(MailboxState {
          destroyed: false,
          last_requested: Some(PendingOverlayOp::Hide),
          pending: None,
        }),
        worker: Mutex::new(WorkerLocalState {
          hwnd: 0,
          always_topmost: topmost,
          current_topmost: topmost,
          last_pos: None,
          last_size: (0, 0),
          last_style: None,
          prev_paint: PrevDibPaint::Unknown,
          cached_dib: None,
          visible: false,
        }),
        dispatch_scheduled: AtomicBool::new(false),
      }),
    }
  }

  /// Shows or updates the overlay window with caller-side deduplication
  /// and single-slot coalescing on the dedicated overlay thread.
  pub(crate) fn show(
    &self,
    rect: &Rect,
    style: &OverlayStyle,
    z_order: OverlayZOrder,
  ) {
    if rect.width() <= 0 || rect.height() <= 0 {
      self.hide();
      return;
    }

    self.enqueue(PendingOverlayOp::Show {
      rect: rect.clone(),
      style: style.clone(),
      z_order,
    });
  }

  /// Verifies and repairs only the overlay's z-order without
  /// re-rasterizing.
  pub(crate) fn ensure_z_order(&self, z_order: OverlayZOrder) {
    self.enqueue_z_verify(z_order);
  }

  /// Hides the overlay window and frees its cached DIB memory.
  pub(crate) fn hide(&self) {
    self.enqueue(PendingOverlayOp::Hide);
  }

  fn enqueue_z_verify(&self, z_order: OverlayZOrder) {
    {
      let mut mb = self
        .inner
        .mailbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

      if mb.destroyed
        || matches!(mb.last_requested, Some(PendingOverlayOp::Hide) | None)
        || mb.pending.is_some()
      {
        return;
      }

      mb.pending = Some(PendingOverlayOp::VerifyZOrder(z_order));
    }

    self.schedule_drain();
  }

  fn enqueue(&self, op: PendingOverlayOp) {
    {
      let mut mb = self
        .inner
        .mailbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

      if mb.destroyed {
        return;
      }

      if mb.last_requested.as_ref() == Some(&op) {
        // Even when rect/style/z-order match, verify stacking for
        // `Above`/`Below` overlays so an external app click or delayed
        // `HWND_NOTOPMOST` cannot leave the border buried permanently.
        if let PendingOverlayOp::Show { z_order, .. } = op {
          if matches!(
            z_order,
            OverlayZOrder::Above(_) | OverlayZOrder::Below(_)
          ) && mb.pending.is_none()
          {
            mb.pending = Some(PendingOverlayOp::VerifyZOrder(z_order));
          } else {
            return;
          }
        } else {
          return;
        }
      } else {
        mb.last_requested = Some(op.clone());
        mb.pending = Some(op);
      }
    }

    self.schedule_drain();
  }

  fn schedule_drain(&self) {
    if !self.inner.dispatch_scheduled.swap(true, Ordering::AcqRel) {
      let inner = Arc::clone(&self.inner);
      if !OverlayThread::global().post(move || {
        drain_pending_overlay_ops(&inner);
      }) {
        self
          .inner
          .dispatch_scheduled
          .store(false, Ordering::Release);
      }
    }
  }
}

/// Drains the latest coalesced overlay command on the dedicated overlay
/// thread.
fn drain_pending_overlay_ops(inner: &Arc<OverlayInner>) {
  loop {
    let op = {
      let mut mb = inner
        .mailbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

      if mb.destroyed {
        inner.dispatch_scheduled.store(false, Ordering::Release);
        return;
      }

      let Some(op) = mb.pending.take() else {
        inner.dispatch_scheduled.store(false, Ordering::Release);
        if mb.pending.is_some()
          && !inner.dispatch_scheduled.swap(true, Ordering::AcqRel)
        {
          continue;
        }
        return;
      };
      op
    };

    if !apply_overlay_op(inner, op) {
      // Clear `last_requested` on failure so the next identical `show()`
      // retries cleanly instead of being dropped as a duplicate.
      let mut mb = inner
        .mailbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      if mb.pending.is_none() {
        mb.last_requested = None;
      }
    }
  }
}

/// Applies topmost band synchronization and exact z-order placement for a
/// visible overlay window.
#[allow(clippy::too_many_lines)]
fn apply_overlay_z_order(
  wk: &mut WorkerLocalState,
  hwnd: HWND,
  z_order: OverlayZOrder,
  show_window: bool,
) -> bool {
  let target_topmost = match z_order {
    OverlayZOrder::TopMost => true,
    OverlayZOrder::Above(id) | OverlayZOrder::Below(id) => {
      wk.always_topmost || is_hwnd_topmost(HWND(id.0))
    }
  };

  // Sync topmost band transitions cleanly; only update `current_topmost`
  // when Win32 accepts the band transition.
  if wk.current_topmost != target_topmost {
    let band_hwnd = if target_topmost {
      HWND_TOPMOST
    } else {
      HWND_NOTOPMOST
    };
    if unsafe {
      SetWindowPos(
        hwnd,
        band_hwnd,
        0,
        0,
        0,
        0,
        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
      )
    }
    .is_ok()
    {
      wk.current_topmost = target_topmost;
    }
  }

  let mut swp_flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
  if show_window {
    swp_flags |= SWP_SHOWWINDOW;
  }

  let insert_after = match z_order {
    OverlayZOrder::TopMost => HWND_TOPMOST,
    OverlayZOrder::Below(target_id) => {
      let target_hwnd = HWND(target_id.0);
      // Fast no-op check: if overlay is already directly below `target`,
      // skip `SetWindowPos` when no show transition is needed.
      if !show_window
        && unsafe { GetWindow(hwnd, GW_HWNDPREV) } == target_hwnd
      {
        return true;
      }
      target_hwnd
    }
    OverlayZOrder::Above(target_id) => {
      let target_hwnd = HWND(target_id.0);
      let prev = unsafe { GetWindow(target_hwnd, GW_HWNDPREV) };

      if prev == hwnd {
        if !show_window {
          return true;
        }
        swp_flags |= SWP_NOZORDER;
        HWND_TOP
      } else if target_topmost {
        if prev.0 == 0 || !is_hwnd_topmost(prev) {
          HWND_TOPMOST
        } else {
          prev
        }
      } else if prev.0 == 0 || is_hwnd_topmost(prev) {
        HWND_TOP
      } else {
        prev
      }
    }
  };

  let positioned =
    unsafe { SetWindowPos(hwnd, insert_after, 0, 0, 0, 0, swp_flags) }
      .is_ok();

  if positioned {
    return true;
  }

  // UIPI fallback: if `GW_HWNDPREV` belongs to an elevated process,
  // relative `SetWindowPos` fails with `ERROR_ACCESS_DENIED`.
  // - For `Below(_)` (drag preview), NEVER promote to `HWND_TOP`/`TOPMOST`
  //   above the dragged window; keep current z-order (`SWP_NOZORDER`) so
  //   `SWP_SHOWWINDOW` still succeeds beneath the dragged window.
  // - For `Above(_)`, fall back to band-top placement so the border stays
  //   visible rather than stuck hidden.
  match z_order {
    OverlayZOrder::Below(_) => {
      if !show_window {
        return true;
      }
      unsafe {
        SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, swp_flags | SWP_NOZORDER)
      }
      .is_ok()
    }
    OverlayZOrder::Above(_) => {
      let fallback_after = if target_topmost {
        HWND_TOPMOST
      } else {
        HWND_TOP
      };
      unsafe { SetWindowPos(hwnd, fallback_after, 0, 0, 0, 0, swp_flags) }
        .is_ok()
    }
    OverlayZOrder::TopMost => false,
  }
}

/// Executes a single show/verify/hide operation on the dedicated overlay
/// thread.
///
/// Returns `true` if the Win32 commit succeeded.
#[allow(clippy::too_many_lines)]
fn apply_overlay_op(
  inner: &Arc<OverlayInner>,
  op: PendingOverlayOp,
) -> bool {
  let mut wk = inner
    .worker
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);

  match op {
    PendingOverlayOp::Hide => {
      if wk.hwnd != 0 && wk.visible {
        unsafe {
          let _ = ShowWindow(HWND(wk.hwnd), SW_HIDE);
        }
        wk.visible = false;
      }
      // Release the backing DIB immediately on hide so hidden overlays
      // never pin tens of megabytes of RAM indefinitely.
      if let Some(dib) = wk.cached_dib.take() {
        dib.release();
      }
      wk.last_pos = None;
      wk.last_size = (0, 0);
      wk.last_style = None;
      wk.prev_paint = PrevDibPaint::Unknown;
      true
    }
    PendingOverlayOp::VerifyZOrder(z_order) => {
      if wk.hwnd == 0 || !wk.visible {
        return true;
      }
      let hwnd = HWND(wk.hwnd);
      apply_overlay_z_order(&mut wk, hwnd, z_order, false)
    }
    PendingOverlayOp::Show {
      rect,
      style,
      z_order,
    } => {
      if wk.hwnd == 0 {
        let Ok(hwnd) = create_overlay_hwnd(wk.always_topmost) else {
          return false;
        };
        wk.hwnd = hwnd;
        wk.current_topmost = wk.always_topmost;
      }

      let hwnd = HWND(wk.hwnd);
      let pos = (rect.x(), rect.y());
      #[allow(clippy::cast_sign_loss)]
      let size = (rect.width() as u32, rect.height() as u32);
      let same_pos = wk.visible && wk.last_pos == Some(pos);
      let same_size = wk.last_size == size;
      let needs_redraw =
        !same_size || wk.last_style.as_ref() != Some(&style);

      // When only border color/gradient/glow-intensity changed on an
      // identical-geometry hollow frame (e.g. continuous gradient spin or
      // breathing glow), every previously painted pixel is overwritten
      // in-place, eliminating the entire per-frame ring-clear pass!
      let can_skip_clear = same_size
        && wk.last_style.as_ref().is_some_and(|prev| {
          prev.fill_color.is_none()
            && style.fill_color.is_none()
            && prev.border_width == style.border_width
            && prev.corner_radius == style.corner_radius
            && prev.glow_radius == style.glow_radius
            && prev.edge_insets == style.edge_insets
            && (prev.glow_intensity > 0.0) == (style.glow_intensity > 0.0)
        });

      if needs_redraw {
        if update_layered_surface(
          hwnd,
          &rect,
          &style,
          wk.prev_paint,
          can_skip_clear,
          same_pos && same_size,
          &mut wk.cached_dib,
        ) {
          wk.last_pos = Some(pos);
          wk.last_size = size;
          wk.prev_paint = if style.fill_color.is_none() {
            PrevDibPaint::HollowRing {
              w: size.0,
              h: size.1,
              margin: overlay_corner_margin(&style),
            }
          } else {
            PrevDibPaint::FilledRect {
              w: size.0,
              h: size.1,
            }
          };
          wk.last_style = Some(style);
        } else {
          wk.prev_paint = PrevDibPaint::Unknown;
          return false;
        }
      } else {
        // Fast path: move existing layered surface without re-rasterizing.
        let dst_pt = POINT {
          x: rect.x(),
          y: rect.y(),
        };
        let moved = unsafe {
          UpdateLayeredWindow(
            hwnd,
            None,
            Some(&raw const dst_pt),
            None,
            None,
            None,
            None,
            None,
            UPDATE_LAYERED_WINDOW_FLAGS(0),
          )
        }
        .is_ok();

        if !moved {
          if update_layered_surface(
            hwnd,
            &rect,
            &style,
            PrevDibPaint::Unknown,
            false,
            false,
            &mut wk.cached_dib,
          ) {
            wk.last_pos = Some(pos);
            wk.last_size = size;
            wk.prev_paint = if style.fill_color.is_none() {
              PrevDibPaint::HollowRing {
                w: size.0,
                h: size.1,
                margin: overlay_corner_margin(&style),
              }
            } else {
              PrevDibPaint::FilledRect {
                w: size.0,
                h: size.1,
              }
            };
            wk.last_style = Some(style);
          } else {
            wk.prev_paint = PrevDibPaint::Unknown;
            return false;
          }
        } else {
          wk.last_pos = Some(pos);
        }
      }

      // Skip redundant `GetWindow`/`SetWindowPos` z-order work on pure
      // in-place content updates (e.g. ambient spin frames) when the
      // overlay is already visible at the same position & size.
      if wk.visible && same_pos && same_size && can_skip_clear {
        return true;
      }

      let show_window = !wk.visible;
      let positioned =
        apply_overlay_z_order(&mut wk, hwnd, z_order, show_window);
      if positioned {
        wk.visible = true;
      }

      positioned
    }
  }
}

/// Returns whether `hwnd` currently has the `WS_EX_TOPMOST` extended
/// style.
pub(super) fn is_hwnd_topmost(hwnd: HWND) -> bool {
  let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
  #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
  let ex_bits = ex_style as u32;
  (ex_bits & WS_EX_TOPMOST.0) != 0
}

/// Blocks until the next DWM composition frame (`VSync`).
///
/// Falls back to an 8 ms sleep if `DwmFlush` fails or returns immediately
/// (<500 µs), preventing 100% CPU spin loops under RDP, headless sessions,
/// or DWM composition resets.
pub(crate) fn dwm_flush() {
  let started = std::time::Instant::now();
  if unsafe { DwmFlush() }.is_err()
    || started.elapsed() < std::time::Duration::from_micros(500)
  {
    std::thread::sleep(std::time::Duration::from_millis(8));
  }
}

/// Minimal window procedure for click-through overlay windows.
unsafe extern "system" fn overlay_wnd_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Registers the overlay window class (idempotent) and creates a hidden
/// layered click-through popup window on the dedicated overlay thread.
fn create_overlay_hwnd(topmost: bool) -> crate::Result<isize> {
  let hinstance =
    unsafe { GetModuleHandleW(None) }.map_or_default(Into::into);
  let class_name = w!("GlazeWMOverlayWindow");
  let wnd_class = WNDCLASSW {
    hInstance: hinstance,
    lpszClassName: class_name,
    lpfnWndProc: Some(overlay_wnd_proc),
    ..Default::default()
  };

  unsafe { RegisterClassW(&raw const wnd_class) };

  let mut ex_style = WS_EX_LAYERED
    | WS_EX_TRANSPARENT
    | WS_EX_NOACTIVATE
    | WS_EX_TOOLWINDOW;
  if topmost {
    ex_style |= WS_EX_TOPMOST;
  }

  let hwnd = unsafe {
    CreateWindowExW(
      ex_style,
      class_name,
      w!("GlazeWM Overlay"),
      WS_POPUP,
      0,
      0,
      1,
      1,
      None,
      None,
      hinstance,
      None,
    )
  };

  if hwnd.0 == 0 {
    return Err(crate::Error::Platform(
      "Failed to create overlay window.".to_string(),
    ));
  }

  Ok(hwnd.0)
}

/// Rasterizes the overlay surface into the persistent high-water-mark
/// 32-bit top-down BGRA DIB and commits it atomically with
/// `UpdateLayeredWindow`.
#[allow(clippy::too_many_lines)]
fn update_layered_surface(
  hwnd: HWND,
  rect: &Rect,
  style: &OverlayStyle,
  prev_paint: PrevDibPaint,
  can_skip_clear: bool,
  content_only: bool,
  cached_dib: &mut Option<CachedDib>,
) -> bool {
  let width = rect.width();
  let height = rect.height();
  if width <= 0 || height <= 0 {
    return false;
  }

  #[allow(clippy::cast_sign_loss)]
  let (w, h) = (width as u32, height as u32);
  let mut freshly_allocated = false;

  // Reuse existing high-water-mark DIB whenever it fits `(w, h)` and its
  // total pixel area is <= 4x the active area (handles single-axis
  // shrinkage like 3840x2160 -> 3840x300 cleanly without thrashing).
  let active_area = u64::from(w).saturating_mul(u64::from(h));
  let needs_new_dib = cached_dib.as_ref().is_none_or(|d| {
    let cap_area =
      u64::from(d.capacity.0).saturating_mul(u64::from(d.capacity.1));
    d.capacity.0 < w
      || d.capacity.1 < h
      || cap_area > active_area.saturating_mul(4).max(512 * 512)
  });

  if needs_new_dib {
    if let Some(old) = cached_dib.take() {
      old.release();
    }
    *cached_dib = CachedDib::create(w, h);
    freshly_allocated = true;
  }

  if let Some(dib) = cached_dib.as_ref() {
    let stride = dib.capacity.0;
    let byte_len = (stride as usize)
      .saturating_mul(dib.capacity.1 as usize)
      .saturating_mul(4);

    // SAFETY: `dib.bits` points to `capacity.0 * capacity.1 * 4` bytes of
    // writable 32-bit BGRA memory owned by `dib.hbitmap`.
    let pixels = unsafe {
      std::slice::from_raw_parts_mut(dib.bits as *mut u8, byte_len)
    };

    let clear_region = if freshly_allocated || can_skip_clear {
      ClearRegion::AlreadyZeroed
    } else {
      match (prev_paint, style.fill_color.is_some()) {
        (
          PrevDibPaint::HollowRing {
            w: pw,
            h: ph,
            margin,
          },
          false,
        ) => ClearRegion::HollowRing {
          prev_w: pw,
          prev_h: ph,
          margin,
        },
        (PrevDibPaint::FilledRect { w: pw, h: ph }, true) => {
          // Filled -> filled (e.g. animated drag preview morph): clear
          // only any shrunk right/bottom strips beyond `(w, h)` and let
          // `FullActiveRect` clear `(w, h)` instead of zeroing the entire
          // quantized high-water-mark capacity (saves up to ~30 MB/frame).
          let stride_cols = stride as usize;
          let cap_rows = dib.capacity.1 as usize;
          let prev_cols = (pw as usize).min(stride_cols);
          let prev_rows = (ph as usize).min(cap_rows);
          let cur_cols = w as usize;
          let cur_rows = h as usize;
          if prev_cols > cur_cols {
            for y in 0..cur_rows.min(prev_rows) {
              let row = y * stride_cols * 4;
              pixels[row + cur_cols * 4..row + prev_cols * 4].fill(0);
            }
          }
          if prev_rows > cur_rows {
            for y in cur_rows..prev_rows {
              let row = y * stride_cols * 4;
              pixels[row..row + prev_cols * 4].fill(0);
            }
          }
          ClearRegion::FullActiveRect
        }
        _ => {
          // Unknown previous dirty bounds or filled <-> hollow transition:
          // zero full DIB capacity so a later growth never exposes stale
          // pixels beyond `(w, h)`.
          pixels.fill(0);
          ClearRegion::AlreadyZeroed
        }
      }
    };

    rasterize_overlay_bgra(w, h, stride, style, pixels, clear_region);

    let dst_pt = POINT {
      x: rect.x(),
      y: rect.y(),
    };
    let src_pt = POINT { x: 0, y: 0 };
    let size = SIZE {
      cx: width,
      cy: height,
    };
    #[allow(clippy::cast_possible_truncation)]
    let blend = BLENDFUNCTION {
      BlendOp: AC_SRC_OVER as u8,
      BlendFlags: 0,
      SourceConstantAlpha: 255,
      AlphaFormat: AC_SRC_ALPHA as u8,
    };

    let dst_opt = (!content_only).then_some(&raw const dst_pt);
    let size_opt = (!content_only).then_some(&raw const size);

    return unsafe {
      UpdateLayeredWindow(
        hwnd,
        None,
        dst_opt,
        size_opt,
        HDC(dib.mem_dc),
        Some(&raw const src_pt),
        None,
        Some(&raw const blend),
        ULW_ALPHA,
      )
    }
    .is_ok();
  }

  false
}

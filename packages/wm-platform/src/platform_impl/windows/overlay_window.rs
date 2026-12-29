use std::sync::{
  atomic::{AtomicBool, Ordering},
  Arc, Mutex,
};

use windows::{
  core::w,
  Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
    Graphics::{
      Dwm::DwmFlush,
      Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
        GetDC, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
        DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
      },
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindow,
      GetWindowLongPtrW, RegisterClassW, SetWindowPos, ShowWindow,
      UpdateLayeredWindow, GWL_EXSTYLE, GW_HWNDPREV, HWND_NOTOPMOST,
      HWND_TOP, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
      SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA,
      UPDATE_LAYERED_WINDOW_FLAGS, WNDCLASSW, WS_EX_LAYERED,
      WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
      WS_EX_TRANSPARENT, WS_POPUP,
    },
  },
};

use crate::{
  overlay_window::rasterize_overlay_bgra, Dispatcher, OverlayStyle,
  OverlayZOrder, Rect,
};

/// Coalesced overlay operation pending execution on the Win32 event loop
/// thread.
#[derive(Clone, PartialEq)]
enum PendingOverlayOp {
  Show {
    rect: Rect,
    style: OverlayStyle,
    z_order: OverlayZOrder,
  },
  Hide,
}

/// Persistent reusable 32-bit top-down BGRA DIB surface owned by an
/// overlay window on the event-loop thread, eliminating repeated GDI
/// allocations during style changes and animated transitions.
struct CachedDib {
  mem_dc: isize,
  hbitmap: isize,
  prev_obj: isize,
  bits: usize,
  size: (u32, u32),
}

impl CachedDib {
  /// Creates a new top-down 32-bit BGRA DIB section of `(width, height)`.
  fn create(screen_dc: HDC, width: u32, height: u32) -> Option<Self> {
    if width == 0 || height == 0 {
      return None;
    }

    let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
    if mem_dc.is_invalid() {
      return None;
    }

    #[allow(clippy::cast_possible_wrap)]
    let bmi = BITMAPINFO {
      bmiHeader: BITMAPINFOHEADER {
        #[allow(clippy::cast_possible_truncation)]
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width as i32,
        // Negative height creates a top-down DIB so row 0 is at the top.
        biHeight: -(height as i32),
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
      size: (width, height),
    })
  }

  /// Releases the underlying Win32 GDI objects.
  fn release(self) {
    unsafe {
      let mem_dc = HDC(self.mem_dc);
      SelectObject(mem_dc, HGDIOBJ(self.prev_obj));
      let _ = DeleteObject(HBITMAP(self.hbitmap));
      let _ = DeleteDC(mem_dc);
    }
  }
}

/// Mutable state owned by an overlay window instance.
#[allow(clippy::struct_excessive_bools)]
struct OverlayState {
  hwnd: isize,
  always_topmost: bool,
  current_topmost: bool,
  last_size: (u32, u32),
  last_style: Option<OverlayStyle>,
  cached_dib: Option<CachedDib>,
  visible: bool,
  destroyed: bool,
  /// Last requested operation for caller-side deduplication so 1000 Hz
  /// drag events with unchanged target rects cost zero Win32 messages.
  last_requested: Option<PendingOverlayOp>,
  /// Latest coalesced command awaiting event-loop execution.
  pending: Option<PendingOverlayOp>,
}

struct OverlayInner {
  state: Mutex<OverlayState>,
  dispatch_scheduled: AtomicBool,
  dispatcher: Dispatcher,
}

impl Drop for OverlayInner {
  fn drop(&mut self) {
    let (raw_hwnd, dib) = {
      let mut guard = self
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      guard.destroyed = true;
      guard.pending = None;
      guard.visible = false;
      let h = guard.hwnd;
      guard.hwnd = 0;
      let d = guard.cached_dib.take();
      (h, d)
    };

    if raw_hwnd != 0 || dib.is_some() {
      let _ = self.dispatcher.dispatch_async(move || {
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
  /// Creates a lazily-initialized Win32 layered overlay window.
  pub(crate) fn new(topmost: bool, dispatcher: Dispatcher) -> Self {
    Self {
      inner: Arc::new(OverlayInner {
        state: Mutex::new(OverlayState {
          hwnd: 0,
          always_topmost: topmost,
          current_topmost: topmost,
          last_size: (0, 0),
          last_style: None,
          cached_dib: None,
          visible: false,
          destroyed: false,
          last_requested: Some(PendingOverlayOp::Hide),
          pending: None,
        }),
        dispatch_scheduled: AtomicBool::new(false),
        dispatcher,
      }),
    }
  }

  /// Shows or updates the overlay window with caller-side deduplication
  /// and single-slot event-loop coalescing.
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

    let op = PendingOverlayOp::Show {
      rect: rect.clone(),
      style: style.clone(),
      z_order,
    };
    self.enqueue(op);
  }

  /// Hides the overlay window with deduplication and coalescing.
  pub(crate) fn hide(&self) {
    self.enqueue(PendingOverlayOp::Hide);
  }

  fn enqueue(&self, op: PendingOverlayOp) {
    {
      let mut guard = self
        .inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

      if guard.destroyed {
        return;
      }

      if guard.last_requested.as_ref() == Some(&op) {
        return;
      }

      guard.last_requested = Some(op.clone());
      guard.pending = Some(op);
    }

    // Coalesce rapid updates: at most one closure is ever queued on the
    // Win32 event-loop (`WH_KEYBOARD_LL`) thread at a time.
    if !self.inner.dispatch_scheduled.swap(true, Ordering::AcqRel) {
      let inner = Arc::clone(&self.inner);
      let _ = self.inner.dispatcher.dispatch_async(move || {
        drain_pending_overlay_ops(&inner);
      });
    }
  }
}

/// Drains the latest coalesced overlay command on the Win32 event loop
/// thread.
fn drain_pending_overlay_ops(inner: &Arc<OverlayInner>) {
  loop {
    let op = {
      let mut guard = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

      if guard.destroyed {
        inner.dispatch_scheduled.store(false, Ordering::Release);
        return;
      }

      let Some(op) = guard.pending.take() else {
        inner.dispatch_scheduled.store(false, Ordering::Release);
        // Re-check after clearing flag to prevent a missed wakeup race.
        if guard.pending.is_some()
          && !inner.dispatch_scheduled.swap(true, Ordering::AcqRel)
        {
          continue;
        }
        return;
      };
      op
    };

    apply_overlay_op(inner, op);
  }
}

/// Executes a single show/hide operation on the Win32 event loop thread.
#[allow(clippy::too_many_lines)]
fn apply_overlay_op(inner: &Arc<OverlayInner>, op: PendingOverlayOp) {
  let mut guard = inner
    .state
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);

  if guard.destroyed {
    return;
  }

  match op {
    PendingOverlayOp::Hide => {
      if guard.hwnd != 0 && guard.visible {
        unsafe {
          let _ = ShowWindow(HWND(guard.hwnd), SW_HIDE);
        }
        guard.visible = false;
      }
    }
    PendingOverlayOp::Show {
      rect,
      style,
      z_order,
    } => {
      if guard.hwnd == 0 {
        let Ok(hwnd) = create_overlay_hwnd(guard.always_topmost) else {
          return;
        };
        guard.hwnd = hwnd;
        guard.current_topmost = guard.always_topmost;
      }

      let hwnd = HWND(guard.hwnd);
      #[allow(clippy::cast_sign_loss)]
      let size = (rect.width() as u32, rect.height() as u32);
      let needs_redraw =
        guard.last_size != size || guard.last_style.as_ref() != Some(&style);

      if needs_redraw {
        if update_layered_surface(
          hwnd,
          &rect,
          &style,
          &mut guard.cached_dib,
        ) {
          guard.last_size = size;
          guard.last_style = Some(style);
        } else {
          return;
        }
      } else {
        // Fast path: move existing layered surface without re-rasterizing.
        // Win32 requires `dwFlags = 0` when `hdcSrc` is `NULL`.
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
            &mut guard.cached_dib,
          ) {
            guard.last_size = size;
            guard.last_style = Some(style);
          } else {
            return;
          }
        }
      }

      let target_topmost = match z_order {
        OverlayZOrder::TopMost => true,
        OverlayZOrder::Above(id) | OverlayZOrder::Below(id) => {
          guard.always_topmost || is_hwnd_topmost(HWND(id.0))
        }
      };

      let mut swp_flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
      if !guard.visible {
        swp_flags |= SWP_SHOWWINDOW;
      }

      // Sync topmost band transitions cleanly before relative placement.
      if guard.current_topmost != target_topmost {
        let band_hwnd = if target_topmost {
          HWND_TOPMOST
        } else {
          HWND_NOTOPMOST
        };
        let _ = unsafe {
          SetWindowPos(
            hwnd,
            band_hwnd,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
          )
        };
        guard.current_topmost = target_topmost;
      }

      let insert_after = match z_order {
        OverlayZOrder::TopMost => HWND_TOPMOST,
        OverlayZOrder::Below(target_id) => {
          // Place overlay directly *beneath* `target_hwnd` (so drag
          // drop-zone previews glow cleanly underneath the dragged window).
          HWND(target_id.0)
        }
        OverlayZOrder::Above(target_id) => {
          let target_hwnd = HWND(target_id.0);
          let prev = unsafe { GetWindow(target_hwnd, GW_HWNDPREV) };

          if prev == hwnd {
            // Already directly above `target_hwnd`; preserve z-order.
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

      let _ = unsafe {
        SetWindowPos(hwnd, insert_after, 0, 0, 0, 0, swp_flags)
      };

      guard.visible = true;
    }
  }
}

/// Returns whether `hwnd` currently has the `WS_EX_TOPMOST` extended style.
fn is_hwnd_topmost(hwnd: HWND) -> bool {
  let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
  #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
  let ex_bits = ex_style as u32;
  (ex_bits & WS_EX_TOPMOST.0) != 0
}

/// Blocks until the next DWM composition frame (`VSync`).
pub(crate) fn dwm_flush() {
  if unsafe { DwmFlush() }.is_err() {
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
/// layered click-through popup window.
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

  // `RegisterClassW` safely returns 0 if already registered.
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

/// Rasterizes the overlay surface into the persistent reusable 32-bit
/// top-down BGRA DIB and commits it atomically with `UpdateLayeredWindow`.
///
/// Returns `true` if `UpdateLayeredWindow` succeeded.
fn update_layered_surface(
  hwnd: HWND,
  rect: &Rect,
  style: &OverlayStyle,
  cached_dib: &mut Option<CachedDib>,
) -> bool {
  let width = rect.width();
  let height = rect.height();
  if width <= 0 || height <= 0 {
    return false;
  }

  let screen_dc = unsafe { GetDC(None) };
  if screen_dc.is_invalid() {
    return false;
  }

  #[allow(clippy::cast_sign_loss)]
  let target_size = (width as u32, height as u32);
  let mut already_zeroed = false;

  // Reuse existing DIB if dimensions match; otherwise replace cleanly.
  if cached_dib.as_ref().is_none_or(|d| d.size != target_size) {
    if let Some(old) = cached_dib.take() {
      old.release();
    }
    *cached_dib =
      CachedDib::create(screen_dc, target_size.0, target_size.1);
    already_zeroed = true;
  }

  let mut succeeded = false;

  if let Some(dib) = cached_dib.as_ref() {
    let byte_len = (target_size.0 as usize) * (target_size.1 as usize) * 4;
    // SAFETY: `dib.bits` points to `width * height * 4` bytes of writable
    // 32-bit BGRA memory owned by `dib.hbitmap` (alive for the duration
    // of this borrow).
    let pixels = unsafe {
      std::slice::from_raw_parts_mut(dib.bits as *mut u8, byte_len)
    };

    rasterize_overlay_bgra(
      target_size.0,
      target_size.1,
      style,
      pixels,
      already_zeroed,
    );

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

    succeeded = unsafe {
      UpdateLayeredWindow(
        hwnd,
        screen_dc,
        Some(&raw const dst_pt),
        Some(&raw const size),
        HDC(dib.mem_dc),
        Some(&raw const src_pt),
        None,
        Some(&raw const blend),
        ULW_ALPHA,
      )
    }
    .is_ok();
  }

  unsafe {
    ReleaseDC(None, screen_dc);
  }

  succeeded
}

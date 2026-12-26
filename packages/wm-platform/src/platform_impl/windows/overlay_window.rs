use std::sync::{Arc, Mutex};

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
        DIB_RGB_COLORS,
      },
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindow,
      RegisterClassW, SetWindowPos, ShowWindow, UpdateLayeredWindow,
      GW_HWNDPREV, HWND_TOP, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
      SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WNDCLASSW,
      WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
      WS_EX_TRANSPARENT, WS_POPUP,
    },
  },
};

use crate::{
  overlay_window::rasterize_overlay_bgra, Dispatcher, OverlayStyle, Rect,
  WindowId,
};

/// Cached Win32 state for a layered overlay window (accessed on the event
/// loop thread).
struct OverlayState {
  hwnd: isize,
  topmost: bool,
  last_size: (u32, u32),
  last_style: Option<OverlayStyle>,
  visible: bool,
}

/// Platform-specific Windows implementation of [`crate::OverlayWindow`].
pub(crate) struct OverlayWindow {
  state: Arc<Mutex<OverlayState>>,
  dispatcher: Dispatcher,
}

impl OverlayWindow {
  /// Creates a lazily-initialized Win32 layered overlay window.
  pub(crate) fn new(topmost: bool, dispatcher: Dispatcher) -> Self {
    Self {
      state: Arc::new(Mutex::new(OverlayState {
        hwnd: 0,
        topmost,
        last_size: (0, 0),
        last_style: None,
        visible: false,
      })),
      dispatcher,
    }
  }

  /// Shows or updates the overlay window asynchronously on the event loop
  /// thread.
  pub(crate) fn show(
    &self,
    rect: &Rect,
    style: &OverlayStyle,
    above_window: Option<WindowId>,
  ) {
    let width = rect.width();
    let height = rect.height();
    if width <= 0 || height <= 0 {
      self.hide();
      return;
    }

    let state = Arc::clone(&self.state);
    let rect = rect.clone();
    let style = style.clone();

    let _ = self.dispatcher.dispatch_async(move || {
      let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

      if guard.hwnd == 0 {
        let Ok(hwnd) = create_overlay_hwnd(guard.topmost) else {
          return;
        };
        guard.hwnd = hwnd;
      }

      let hwnd = HWND(guard.hwnd);
      #[allow(clippy::cast_sign_loss)]
      let size = (rect.width() as u32, rect.height() as u32);
      let needs_redraw =
        guard.last_size != size || guard.last_style.as_ref() != Some(&style);

      if needs_redraw {
        update_layered_surface(hwnd, &rect, &style);
        guard.last_size = size;
        guard.last_style = Some(style);
      } else {
        // Fast path: move existing layered surface without re-rasterizing.
        let dst_pt = POINT {
          x: rect.x(),
          y: rect.y(),
        };
        let _ = unsafe {
          UpdateLayeredWindow(
            hwnd,
            None,
            Some(&raw const dst_pt),
            None,
            None,
            None,
            None,
            None,
            ULW_ALPHA,
          )
        };
      }

      // Position overlay in z-order: either topmost or directly above the
      // target window.
      let insert_after = if guard.topmost {
        HWND_TOPMOST
      } else if let Some(target_id) = above_window {
        let prev = unsafe { GetWindow(HWND(target_id.0), GW_HWNDPREV) };
        if prev.0 == 0 || prev == hwnd {
          HWND_TOP
        } else {
          prev
        }
      } else {
        HWND_TOP
      };

      let _ = unsafe {
        SetWindowPos(
          hwnd,
          insert_after,
          0,
          0,
          0,
          0,
          SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        )
      };

      if !guard.visible {
        unsafe {
          let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        guard.visible = true;
      }
    });
  }

  /// Hides the overlay window.
  pub(crate) fn hide(&self) {
    let state = Arc::clone(&self.state);
    let _ = self.dispatcher.dispatch_async(move || {
      let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      if guard.hwnd != 0 && guard.visible {
        unsafe {
          let _ = ShowWindow(HWND(guard.hwnd), SW_HIDE);
        }
        guard.visible = false;
      }
    });
  }
}

impl Drop for OverlayWindow {
  fn drop(&mut self) {
    let raw_hwnd = {
      let mut guard = self
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      let h = guard.hwnd;
      guard.hwnd = 0;
      guard.visible = false;
      h
    };

    if raw_hwnd != 0 {
      let _ = self.dispatcher.dispatch_async(move || {
        let _ = unsafe { DestroyWindow(HWND(raw_hwnd)) };
      });
    }
  }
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
  let class_name = w!("GlazeWMOverlayWindow");
  let wnd_class = WNDCLASSW {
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
      wnd_class.hInstance,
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

/// Rasterizes the overlay surface into a 32-bit top-down BGRA DIB and
/// commits it atomically with `UpdateLayeredWindow`.
fn update_layered_surface(hwnd: HWND, rect: &Rect, style: &OverlayStyle) {
  let width = rect.width();
  let height = rect.height();
  if width <= 0 || height <= 0 {
    return;
  }

  let screen_dc = unsafe { GetDC(None) };
  if screen_dc.is_invalid() {
    return;
  }

  let mem_dc = unsafe { CreateCompatibleDC(screen_dc) };
  if mem_dc.is_invalid() {
    unsafe { ReleaseDC(None, screen_dc) };
    return;
  }

  let bmi = BITMAPINFO {
    bmiHeader: BITMAPINFOHEADER {
      #[allow(clippy::cast_possible_truncation)]
      biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
      biWidth: width,
      // Negative height creates a top-down DIB so row 0 is at the top.
      biHeight: -height,
      biPlanes: 1,
      biBitCount: 32,
      biCompression: BI_RGB.0,
      ..Default::default()
    },
    ..Default::default()
  };

  let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
  let hbitmap = unsafe {
    CreateDIBSection(
      mem_dc,
      &raw const bmi,
      DIB_RGB_COLORS,
      &raw mut bits,
      None,
      0,
    )
  };

  if let Ok(hbitmap) = hbitmap {
    if !bits.is_null() {
      #[allow(clippy::cast_sign_loss)]
      let byte_len = (width as usize) * (height as usize) * 4;
      // SAFETY: `CreateDIBSection` allocated `width * height * 4` bytes of
      // writable 32-bit BGRA memory valid while `hbitmap` is alive.
      let pixels =
        unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), byte_len) };

      #[allow(clippy::cast_sign_loss)]
      rasterize_overlay_bgra(width as u32, height as u32, style, pixels);

      let prev_obj = unsafe { SelectObject(mem_dc, hbitmap) };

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

      let _ = unsafe {
        UpdateLayeredWindow(
          hwnd,
          screen_dc,
          Some(&raw const dst_pt),
          Some(&raw const size),
          mem_dc,
          Some(&raw const src_pt),
          None,
          Some(&raw const blend),
          ULW_ALPHA,
        )
      };

      unsafe {
        SelectObject(mem_dc, prev_obj);
      }
    }

    unsafe {
      let _ = DeleteObject(hbitmap);
    }
  }

  unsafe {
    let _ = DeleteDC(mem_dc);
    ReleaseDC(None, screen_dc);
  }
}

use std::{
  cell::RefCell,
  collections::HashMap,
  sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock, Weak,
  },
};

use tokio::sync::mpsc;
use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{
      COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    },
    Graphics::Gdi::{
      CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC,
      DeleteObject, DrawTextW, SelectObject, SetBkMode, SetTextColor,
      AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO,
      BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
      DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_END_ELLIPSIS,
      DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE,
      FW_NORMAL, FW_SEMIBOLD, HBITMAP, HDC, HGDIOBJ, OUT_TT_PRECIS,
      TRANSPARENT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
      Input::KeyboardAndMouse::{
        TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
      },
      WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetWindow,
        LoadCursorW, RegisterClassW, SetCursor, SetWindowPos, ShowWindow,
        UpdateLayeredWindow, GW_HWNDPREV, HWND_NOTOPMOST, HWND_TOP,
        HWND_TOPMOST, IDC_HAND, MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE, ULW_ALPHA,
        WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL,
        WM_SETCURSOR, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_POPUP,
      },
    },
  },
};

use super::overlay_window::{is_hwnd_topmost, post_on_overlay_thread};
use crate::{
  tab_bar_overlay::{
    blend_premul_bgra, compute_tab_slots, hit_test_tab_slot,
    rasterize_tab_bar_bgra, TabSlot,
  },
  Color, Rect, TabBarItem, TabBarStyle, WindowId,
};

/// Win32 `WM_MOUSELEAVE` message constant (`0x02A3`).
const WM_MOUSELEAVE: u32 = 0x02A3;

/// Global tab-bar click event sender installed by
/// `subscribe_tab_bar_clicks`.
fn tab_click_sender(
) -> &'static Mutex<Option<mpsc::UnboundedSender<WindowId>>> {
  static SENDER: OnceLock<Mutex<Option<mpsc::UnboundedSender<WindowId>>>> =
    OnceLock::new();
  SENDER.get_or_init(|| Mutex::new(None))
}

pub(crate) fn subscribe_tab_bar_clicks(
) -> mpsc::UnboundedReceiver<WindowId> {
  let (tx, rx) = mpsc::unbounded_channel();
  *tab_click_sender()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tx);
  rx
}

fn emit_tab_click(window_id: WindowId) {
  let guard = tab_click_sender()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  if let Some(tx) = guard.as_ref() {
    let _ = tx.send(window_id);
  }
}

/// Reusable 32-bit top-down BGRA DIB owned by the dedicated overlay
/// thread.
struct TabDib {
  mem_dc: isize,
  hbitmap: isize,
  prev_obj: isize,
  bits: usize,
  capacity: (u32, u32),
}

impl TabDib {
  const MAX_DIM: u32 = 8192;

  fn create(width: u32, height: u32) -> Option<Self> {
    if width == 0
      || height == 0
      || width > Self::MAX_DIM
      || height > Self::MAX_DIM
    {
      return None;
    }
    let cap_w =
      (width.saturating_add(127) & !127).clamp(128, Self::MAX_DIM);
    let cap_h = (height.saturating_add(31) & !31).clamp(32, Self::MAX_DIM);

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

impl Drop for TabDib {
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

#[derive(Clone, PartialEq)]
enum PendingTabOp {
  Show {
    rect: Rect,
    items: Vec<TabBarItem>,
    style: TabBarStyle,
    anchor: Option<WindowId>,
  },
  /// Lightweight z-order verification without re-rasterizing (recovers
  /// cleanly if clicking the active window or a floating window buried
  /// the tab bar).
  VerifyZOrder(Option<WindowId>),
  Hide,
}

/// Cached GDI `HFONT` pair (`normal`, `semibold`) owned by the dedicated
/// overlay thread so hover/title renders never invoke `CreateFontW` per
/// frame.
struct CachedTabFonts {
  family: String,
  size_px: u32,
  normal: isize,
  bold: isize,
}

impl CachedTabFonts {
  #[allow(clippy::cast_possible_wrap)]
  fn create(family: &str, size_px: u32) -> Self {
    let mut font_wide: Vec<u16> =
      family.encode_utf16().chain(std::iter::once(0)).collect();
    if font_wide.len() <= 1 {
      font_wide = "Segoe UI"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    }
    let font_h = -(size_px.clamp(9, 40) as i32);

    let normal = unsafe {
      CreateFontW(
        font_h,
        0,
        0,
        0,
        FW_NORMAL.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET.0.into(),
        OUT_TT_PRECIS.0.into(),
        CLIP_DEFAULT_PRECIS.0.into(),
        ANTIALIASED_QUALITY.0.into(),
        u32::from(DEFAULT_PITCH.0 | FF_DONTCARE.0),
        PCWSTR::from_raw(font_wide.as_ptr()),
      )
    };
    let bold = unsafe {
      CreateFontW(
        font_h,
        0,
        0,
        0,
        FW_SEMIBOLD.0 as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET.0.into(),
        OUT_TT_PRECIS.0.into(),
        CLIP_DEFAULT_PRECIS.0.into(),
        ANTIALIASED_QUALITY.0.into(),
        u32::from(DEFAULT_PITCH.0 | FF_DONTCARE.0),
        PCWSTR::from_raw(font_wide.as_ptr()),
      )
    };

    Self {
      family: family.to_string(),
      size_px,
      normal: normal.0,
      bold: bold.0,
    }
  }

  fn release(self) {
    drop(self);
  }
}

impl Drop for CachedTabFonts {
  fn drop(&mut self) {
    unsafe {
      if self.normal != 0 {
        let _ = DeleteObject(HGDIOBJ(self.normal));
        self.normal = 0;
      }
      if self.bold != 0 {
        let _ = DeleteObject(HGDIOBJ(self.bold));
        self.bold = 0;
      }
    }
  }
}

struct TabMailbox {
  destroyed: bool,
  last_requested: Option<PendingTabOp>,
  pending: Option<PendingTabOp>,
}

struct TabWorkerState {
  hwnd: isize,
  visible: bool,
  current_topmost: bool,
  rect: Rect,
  items: Vec<TabBarItem>,
  style: Option<TabBarStyle>,
  slots: Vec<TabSlot>,
  hovered_index: Option<usize>,
  tracking_mouse_leave: bool,
  dib: Option<TabDib>,
  text_dib: Option<TabDib>,
  fonts: Option<CachedTabFonts>,
}

struct TabBarInner {
  mailbox: Mutex<TabMailbox>,
  worker: Mutex<TabWorkerState>,
  dispatch_scheduled: AtomicBool,
}

thread_local! {
  static TAB_BAR_INSTANCES: RefCell<HashMap<isize, Weak<TabBarInner>>> =
    RefCell::new(HashMap::new());
}

impl Drop for TabBarInner {
  fn drop(&mut self) {
    {
      let mut mb = self
        .mailbox
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      mb.destroyed = true;
      mb.pending = None;
    }

    let (raw_hwnd, dib, text_dib, fonts) = {
      let mut wk = self
        .worker
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      wk.visible = false;
      let h = wk.hwnd;
      wk.hwnd = 0;
      (h, wk.dib.take(), wk.text_dib.take(), wk.fonts.take())
    };

    if raw_hwnd != 0
      || dib.is_some()
      || text_dib.is_some()
      || fonts.is_some()
    {
      let _ = post_on_overlay_thread(move || {
        if raw_hwnd != 0 {
          TAB_BAR_INSTANCES.with(|map| {
            map.borrow_mut().remove(&raw_hwnd);
          });
        }
        if let Some(f) = fonts {
          f.release();
        }
        if let Some(d) = text_dib {
          d.release();
        }
        if let Some(d) = dib {
          d.release();
        }
        if raw_hwnd != 0 {
          let _ = unsafe { DestroyWindow(HWND(raw_hwnd)) };
        }
      });
    }
  }
}

/// Windows layered clickable tab bar overlay backed by the dedicated
/// `glazewm-overlay` Win32 UI thread.
#[derive(Clone)]
pub(crate) struct TabBarOverlay {
  inner: Arc<TabBarInner>,
}

impl TabBarOverlay {
  pub(crate) fn new() -> Self {
    Self {
      inner: Arc::new(TabBarInner {
        mailbox: Mutex::new(TabMailbox {
          destroyed: false,
          last_requested: Some(PendingTabOp::Hide),
          pending: None,
        }),
        worker: Mutex::new(TabWorkerState {
          hwnd: 0,
          visible: false,
          current_topmost: false,
          rect: Rect::from_xy(0, 0, 0, 0),
          items: Vec::new(),
          style: None,
          slots: Vec::new(),
          hovered_index: None,
          tracking_mouse_leave: false,
          dib: None,
          text_dib: None,
          fonts: None,
        }),
        dispatch_scheduled: AtomicBool::new(false),
      }),
    }
  }

  pub(crate) fn show(
    &self,
    rect: &Rect,
    items: &[TabBarItem],
    style: &TabBarStyle,
    anchor_window: Option<WindowId>,
  ) {
    if rect.width() <= 0 || rect.height() <= 0 || items.is_empty() {
      self.hide();
      return;
    }

    self.enqueue(PendingTabOp::Show {
      rect: rect.clone(),
      items: items.to_vec(),
      style: style.clone(),
      anchor: anchor_window,
    });
  }

  pub(crate) fn hide(&self) {
    self.enqueue(PendingTabOp::Hide);
  }

  fn enqueue(&self, op: PendingTabOp) {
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
        // Even when geometry/items/style match, verify z-order so clicking
        // inside the active window or closing an overlapping floating
        // window cannot leave the tab bar buried permanently.
        if let PendingTabOp::Show { anchor, .. } = op {
          if mb.pending.is_none() {
            mb.pending = Some(PendingTabOp::VerifyZOrder(anchor));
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

    if !self.inner.dispatch_scheduled.swap(true, Ordering::AcqRel) {
      let inner = Arc::clone(&self.inner);
      if !post_on_overlay_thread(move || {
        drain_pending_tab_ops(&inner);
      }) {
        self
          .inner
          .dispatch_scheduled
          .store(false, Ordering::Release);
      }
    }
  }
}

fn drain_pending_tab_ops(inner: &Arc<TabBarInner>) {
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

    if !apply_tab_op(inner, op) {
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

fn apply_tab_op(inner: &Arc<TabBarInner>, op: PendingTabOp) -> bool {
  let mut wk = inner
    .worker
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);

  match op {
    PendingTabOp::Hide => {
      if wk.hwnd != 0 && wk.visible {
        unsafe {
          let _ = ShowWindow(HWND(wk.hwnd), SW_HIDE);
        }
        wk.visible = false;
      }
      wk.hovered_index = None;
      wk.tracking_mouse_leave = false;
      wk.slots.clear();
      if let Some(d) = wk.text_dib.take() {
        d.release();
      }
      if let Some(d) = wk.dib.take() {
        d.release();
      }
      if let Some(f) = wk.fonts.take() {
        f.release();
      }
      true
    }
    PendingTabOp::VerifyZOrder(anchor) => {
      if wk.hwnd == 0 || !wk.visible {
        return true;
      }
      apply_tab_bar_z_order(&mut wk, anchor, false)
    }
    PendingTabOp::Show {
      rect,
      items,
      style,
      anchor,
    } => {
      if wk.hwnd == 0 {
        let Ok(raw_hwnd) = create_tab_bar_hwnd() else {
          return false;
        };
        wk.hwnd = raw_hwnd;
        TAB_BAR_INSTANCES.with(|map| {
          map.borrow_mut().insert(raw_hwnd, Arc::downgrade(inner));
        });
      }

      wk.rect = rect;
      wk.items = items;
      wk.style = Some(style);
      if wk.hovered_index.is_some_and(|idx| idx >= wk.items.len()) {
        wk.hovered_index = None;
      }

      if !render_and_commit_tab_bar(&mut wk) {
        return false;
      }

      let show_window = !wk.visible;
      let positioned = apply_tab_bar_z_order(&mut wk, anchor, show_window);
      if positioned {
        wk.visible = true;
      }
      positioned
    }
  }
}

fn apply_tab_bar_z_order(
  wk: &mut TabWorkerState,
  anchor: Option<WindowId>,
  show_window: bool,
) -> bool {
  let hwnd = HWND(wk.hwnd);
  let target_topmost =
    anchor.is_some_and(|id| is_hwnd_topmost(HWND(id.0)));

  if wk.current_topmost != target_topmost {
    let band = if target_topmost {
      HWND_TOPMOST
    } else {
      HWND_NOTOPMOST
    };
    if unsafe {
      SetWindowPos(
        hwnd,
        band,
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

  let mut flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
  if show_window {
    flags |= SWP_SHOWWINDOW;
  }

  let insert_after = if let Some(anchor_id) = anchor {
    let prev = unsafe { GetWindow(HWND(anchor_id.0), GW_HWNDPREV) };
    // Accept either directly above `anchor` (`prev == hwnd`) OR one slot
    // above `border_overlay` (`prev_prev == hwnd`) so `tab_bar_overlay`
    // and `border_overlay` settle cleanly without z-order ping-pong.
    let prev_prev = if prev.0 != 0 && prev != hwnd {
      unsafe { GetWindow(prev, GW_HWNDPREV) }
    } else {
      HWND(0)
    };
    if prev == hwnd || prev_prev == hwnd {
      if !show_window {
        return true;
      }
      flags |= SWP_NOZORDER;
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
  } else {
    HWND_TOP
  };

  if unsafe { SetWindowPos(hwnd, insert_after, 0, 0, 0, 0, flags) }.is_ok()
  {
    return true;
  }

  let fallback = if target_topmost {
    HWND_TOPMOST
  } else {
    HWND_TOP
  };
  unsafe { SetWindowPos(hwnd, fallback, 0, 0, 0, 0, flags) }.is_ok()
}

/// Rasterizes the tab bar backdrop, pills, active accent, and GDI-rendered
/// anti-aliased titles into the backing DIB and commits via
/// `UpdateLayeredWindow`.
#[allow(
  clippy::cast_sign_loss,
  clippy::cast_possible_truncation,
  clippy::too_many_lines
)]
fn render_and_commit_tab_bar(wk: &mut TabWorkerState) -> bool {
  let Some(style) = wk.style.clone() else {
    return false;
  };
  let width = wk.rect.width();
  let height = wk.rect.height();
  if width <= 0 || height <= 0 {
    return false;
  }
  let (w, h) = (width as u32, height as u32);

  let needs_new_dib = wk
    .dib
    .as_ref()
    .is_none_or(|d| d.capacity.0 < w || d.capacity.1 < h);
  if needs_new_dib {
    if let Some(old) = wk.dib.take() {
      old.release();
    }
    wk.dib = TabDib::create(w, h);
  }

  let pad = (h / 10).clamp(2, 5);
  let slots =
    compute_tab_slots(w, h, pad, style.pill_gap.max(2), &wk.items);
  wk.slots.clone_from(&slots);

  let Some(dib) = wk.dib.as_ref() else {
    return false;
  };
  let stride = dib.capacity.0;
  let byte_len = (stride as usize)
    .saturating_mul(dib.capacity.1 as usize)
    .saturating_mul(4);

  // SAFETY: `dib.bits` points to `capacity.0 * capacity.1 * 4` writable
  // bytes.
  let pixels = unsafe {
    std::slice::from_raw_parts_mut(dib.bits as *mut u8, byte_len)
  };

  rasterize_tab_bar_bgra(
    w,
    h,
    stride,
    &slots,
    &wk.items,
    wk.hovered_index,
    &style,
    pixels,
  );

  // Render crisp per-pixel anti-aliased `Segoe UI` titles into a scratch
  // DIB (white text on black) and composite luminance as alpha onto the
  // main premultiplied BGRA DIB.
  let needs_new_text_dib = wk
    .text_dib
    .as_ref()
    .is_none_or(|d| d.capacity.0 < w || d.capacity.1 < h);
  if needs_new_text_dib {
    if let Some(old) = wk.text_dib.take() {
      old.release();
    }
    wk.text_dib = TabDib::create(w, h);
  }

  let fonts_stale = wk.fonts.as_ref().is_none_or(|f| {
    f.family != style.font_family || f.size_px != style.font_size_px
  });
  if fonts_stale {
    if let Some(old) = wk.fonts.take() {
      old.release();
    }
    wk.fonts = Some(CachedTabFonts::create(
      &style.font_family,
      style.font_size_px,
    ));
  }

  if let (Some(text_dib), Some(fonts)) =
    (wk.text_dib.as_ref(), wk.fonts.as_ref())
  {
    composite_tab_titles(
      text_dib, fonts, &slots, &wk.items, &style, stride, w, h, pixels,
    );
  }

  let dst_pt = POINT {
    x: wk.rect.x(),
    y: wk.rect.y(),
  };
  let src_pt = POINT { x: 0, y: 0 };
  let size = SIZE {
    cx: width,
    cy: height,
  };
  let blend = BLENDFUNCTION {
    BlendOp: AC_SRC_OVER as u8,
    BlendFlags: 0,
    SourceConstantAlpha: 255,
    AlphaFormat: AC_SRC_ALPHA as u8,
  };

  unsafe {
    UpdateLayeredWindow(
      HWND(wk.hwnd),
      None,
      Some(&raw const dst_pt),
      Some(&raw const size),
      HDC(dib.mem_dc),
      Some(&raw const src_pt),
      None,
      Some(&raw const blend),
      ULW_ALPHA,
    )
  }
  .is_ok()
}

#[allow(
  clippy::too_many_arguments,
  clippy::too_many_lines,
  clippy::cast_possible_wrap,
  clippy::cast_sign_loss
)]
fn composite_tab_titles(
  text_dib: &TabDib,
  fonts: &CachedTabFonts,
  slots: &[TabSlot],
  items: &[TabBarItem],
  style: &TabBarStyle,
  dst_stride: u32,
  width: u32,
  height: u32,
  dst_pixels: &mut [u8],
) {
  let text_stride = text_dib.capacity.0 as usize;
  let text_len = text_stride
    .saturating_mul(text_dib.capacity.1 as usize)
    .saturating_mul(4);
  let text_pixels = unsafe {
    std::slice::from_raw_parts_mut(text_dib.bits as *mut u8, text_len)
  };
  let dc = HDC(text_dib.mem_dc);

  let normal_font = HGDIOBJ(fonts.normal);
  let bold_font = HGDIOBJ(fonts.bold);

  unsafe {
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, COLORREF(0x00FF_FFFF));
  }

  // Reserve bottom accent clearance so glyph descenders (`g, j, p, q, y`)
  // never collide with the active accent indicator bar, and scale padding
  // proportionally to tab bar height / slot width.
  let accent_clearance = (height / 8).clamp(4, 8);

  for (slot, item) in slots.iter().zip(items.iter()) {
    let slot_w = slot.x1.saturating_sub(slot.x0);
    let text_pad_x = ((height / 3).clamp(6, 16)).min(slot_w / 6);
    let rx0 = slot.x0.saturating_add(text_pad_x).min(width);
    let rx1 = slot.x1.saturating_sub(text_pad_x).min(width);
    let ry0 = slot.y0.min(height);
    let ry1 = slot.y1.saturating_sub(accent_clearance).min(height);
    if rx1 <= rx0 + 4 || ry1 <= ry0 + 2 {
      continue;
    }

    // Clear only this tab's bounding box in the scratch DIB.
    for y in ry0 as usize..ry1 as usize {
      let row = y * text_stride * 4;
      text_pixels[row + (rx0 as usize) * 4..row + (rx1 as usize) * 4]
        .fill(0);
    }

    let font = if item.is_active && !bold_font.is_invalid() {
      bold_font
    } else {
      normal_font
    };
    let prev_font = unsafe { SelectObject(dc, font) };

    let mut title_wide: Vec<u16> = item.title.encode_utf16().collect();
    if title_wide.is_empty() {
      title_wide = "Window".encode_utf16().collect();
    }
    let mut rc = RECT {
      left: rx0 as i32,
      top: ry0 as i32,
      right: rx1 as i32,
      bottom: ry1 as i32,
    };
    unsafe {
      let _ = DrawTextW(
        dc,
        &mut title_wide,
        &raw mut rc,
        DT_LEFT
          | DT_VCENTER
          | DT_SINGLELINE
          | DT_END_ELLIPSIS
          | DT_NOPREFIX,
      );
      SelectObject(dc, prev_font);
    }

    let color: &Color = if item.is_active {
      &style.active_text_color
    } else {
      &style.inactive_text_color
    };
    let d_stride = dst_stride as usize;

    for y in ry0 as usize..ry1 as usize {
      let src_row = y * text_stride * 4;
      let dst_row = y * d_stride * 4;
      for x in rx0 as usize..rx1 as usize {
        let si = src_row + x * 4;
        let lum = text_pixels[si]
          .max(text_pixels[si + 1])
          .max(text_pixels[si + 2]);
        if lum == 0 {
          continue;
        }
        let cov = f32::from(lum) / 255.0;
        let di = dst_row + x * 4;
        blend_premul_bgra(&mut dst_pixels[di..di + 4], color, cov);
      }
    }
  }
}

#[allow(clippy::cast_possible_truncation)]
fn loword_i32(lp: LPARAM) -> i32 {
  i32::from((lp.0 & 0xFFFF) as i16)
}

#[allow(clippy::cast_possible_truncation)]
fn hiword_i32(lp: LPARAM) -> i32 {
  i32::from(((lp.0 >> 16) & 0xFFFF) as i16)
}

unsafe extern "system" fn tab_bar_wnd_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match msg {
    WM_MOUSEACTIVATE => {
      // Never steal focus from the active application when clicking a tab!
      #[allow(clippy::cast_possible_wrap)]
      LRESULT(MA_NOACTIVATE as isize)
    }
    WM_SETCURSOR => {
      if let Ok(cursor) = LoadCursorW(None, IDC_HAND) {
        SetCursor(cursor);
        return LRESULT(1);
      }
      DefWindowProcW(hwnd, msg, wparam, lparam)
    }
    WM_LBUTTONDOWN => {
      let x = loword_i32(lparam);
      let y = hiword_i32(lparam);
      let clicked = TAB_BAR_INSTANCES.with(|map| {
        let borrow = map.borrow();
        let inner = borrow.get(&hwnd.0).and_then(Weak::upgrade)?;
        // Use `try_lock` to avoid same-thread re-entrant deadlock if an
        // external hook synchronously dispatches `WM_LBUTTONDOWN` during
        // `apply_tab_op`'s `SetWindowPos` / `ShowWindow`.
        let wk = inner.worker.try_lock().ok()?;
        hit_test_tab_slot(&wk.slots, x, y).map(|(_, id)| id)
      });
      if let Some(window_id) = clicked {
        emit_tab_click(window_id);
      }
      LRESULT(0)
    }
    WM_MOUSEMOVE => {
      let x = loword_i32(lparam);
      let y = hiword_i32(lparam);
      TAB_BAR_INSTANCES.with(|map| {
        let borrow = map.borrow();
        let Some(inner) = borrow.get(&hwnd.0).and_then(Weak::upgrade)
        else {
          return;
        };
        let Ok(mut wk) = inner.worker.try_lock() else {
          return;
        };
        if !wk.tracking_mouse_leave {
          #[allow(clippy::cast_possible_truncation)]
          let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
          };
          if TrackMouseEvent(&raw mut tme).is_ok() {
            wk.tracking_mouse_leave = true;
          }
        }
        let next_hover =
          hit_test_tab_slot(&wk.slots, x, y).map(|(i, _)| i);
        if wk.hovered_index != next_hover {
          wk.hovered_index = next_hover;
          let _ = render_and_commit_tab_bar(&mut wk);
        }
      });
      LRESULT(0)
    }
    WM_MOUSELEAVE => {
      TAB_BAR_INSTANCES.with(|map| {
        let borrow = map.borrow();
        let Some(inner) = borrow.get(&hwnd.0).and_then(Weak::upgrade)
        else {
          return;
        };
        let Ok(mut wk) = inner.worker.try_lock() else {
          return;
        };
        wk.tracking_mouse_leave = false;
        if wk.hovered_index.take().is_some() {
          let _ = render_and_commit_tab_bar(&mut wk);
        }
      });
      LRESULT(0)
    }
    WM_MOUSEWHEEL => {
      #[allow(clippy::cast_possible_truncation)]
      let hi_word = ((wparam.0 >> 16) & 0xFFFF) as u16;
      let delta = i16::from_ne_bytes(hi_word.to_ne_bytes());
      handle_tab_bar_wheel(hwnd, delta);
      LRESULT(0)
    }
    _ => DefWindowProcW(hwnd, msg, wparam, lparam),
  }
}

fn handle_tab_bar_wheel(hwnd: HWND, delta: i16) {
  if delta == 0 {
    return;
  }
  let next_window_id = TAB_BAR_INSTANCES.with(|map| {
    let borrow = map.borrow();
    let inner = borrow.get(&hwnd.0).and_then(Weak::upgrade)?;
    let wk = inner.worker.try_lock().ok()?;
    if wk.items.len() <= 1 {
      return None;
    }
    let active_idx =
      wk.items.iter().position(|item| item.is_active).unwrap_or(0);
    let next_idx = if delta > 0 {
      (active_idx + wk.items.len() - 1) % wk.items.len()
    } else {
      (active_idx + 1) % wk.items.len()
    };
    wk.items.get(next_idx).map(|item| item.id)
  });
  if let Some(window_id) = next_window_id {
    emit_tab_click(window_id);
  }
}

fn create_tab_bar_hwnd() -> crate::Result<isize> {
  let hinstance =
    unsafe { GetModuleHandleW(None) }.map_or_default(Into::into);
  let class_name = w!("GlazeWMTabBarOverlay");
  let wnd_class = WNDCLASSW {
    hInstance: hinstance,
    lpszClassName: class_name,
    lpfnWndProc: Some(tab_bar_wnd_proc),
    ..Default::default()
  };

  unsafe { RegisterClassW(&raw const wnd_class) };

  let ex_style = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
  let hwnd = unsafe {
    CreateWindowExW(
      ex_style,
      class_name,
      w!("GlazeWM Tab Bar"),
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
      "Failed to create tab bar overlay window.".to_string(),
    ));
  }

  Ok(hwnd.0)
}

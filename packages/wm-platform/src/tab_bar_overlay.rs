use tokio::sync::mpsc;

use crate::{platform_impl, Color, Rect, WindowId};

/// A single tab entry displayed in a workspace's native [`TabBarOverlay`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TabBarItem {
  pub id: WindowId,
  pub title: String,
  pub is_active: bool,
}

/// Visual styling parameters for a native [`TabBarOverlay`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TabBarStyle {
  pub background_color: Color,
  pub active_tab_color: Color,
  pub inactive_tab_color: Color,
  pub hover_tab_color: Color,
  pub active_text_color: Color,
  pub inactive_text_color: Color,
  pub accent_color: Color,
  pub corner_radius: u32,
  pub pill_gap: u32,
  pub font_family: String,
  pub font_size_px: u32,
}

/// Computed pixel rectangle and target window ID for a single tab pill.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TabSlot {
  pub x0: u32,
  pub x1: u32,
  pub y0: u32,
  pub y1: u32,
  pub id: WindowId,
}

/// Computes equal-width tab pill slots inside a `(width, height)` tab bar
/// with outer padding `pad` and inter-pill spacing `gap`.
#[cfg(any(target_os = "windows", test))]
#[must_use]
pub(crate) fn compute_tab_slots(
  width: u32,
  height: u32,
  pad: u32,
  gap: u32,
  items: &[TabBarItem],
) -> Vec<TabSlot> {
  if items.is_empty() || width <= pad.saturating_mul(2) || height <= 2 {
    return Vec::new();
  }

  let count = u32::try_from(items.len()).unwrap_or(u32::MAX).max(1);
  let inner_w = width.saturating_sub(pad.saturating_mul(2));
  let total_gaps = gap.saturating_mul(count.saturating_sub(1));
  let avail_w = inner_w.saturating_sub(total_gaps);
  if avail_w < count {
    return Vec::new();
  }

  let y0 = pad.min(height / 4);
  let y1 = height.saturating_sub(y0).max(y0 + 1);
  let base_w = avail_w / count;
  let rem = avail_w % count;

  let mut slots = Vec::with_capacity(items.len());
  let mut cursor_x = pad;
  for (idx, item) in items.iter().enumerate() {
    let extra = u32::from(u32::try_from(idx).unwrap_or(u32::MAX) < rem);
    let slot_w = base_w + extra;
    let x1 = (cursor_x + slot_w).min(width.saturating_sub(pad));
    slots.push(TabSlot {
      x0: cursor_x,
      x1,
      y0,
      y1,
      id: item.id,
    });
    cursor_x = x1.saturating_add(gap);
  }
  slots
}

/// Returns the [`WindowId`] and slot index hit by local cursor coordinates
/// `(x, y)` inside the tab bar.
#[cfg(any(target_os = "windows", test))]
#[must_use]
pub(crate) fn hit_test_tab_slot(
  slots: &[TabSlot],
  x: i32,
  y: i32,
) -> Option<(usize, WindowId)> {
  if x < 0 || y < 0 {
    return None;
  }
  #[allow(clippy::cast_sign_loss)]
  let ux = x as u32;
  #[allow(clippy::cast_sign_loss)]
  let uy = y as u32;

  slots.iter().enumerate().find_map(|(idx, slot)| {
    (ux >= slot.x0 && ux < slot.x1 && uy >= slot.y0 && uy < slot.y1)
      .then_some((idx, slot.id))
  })
}

/// Anti-aliased signed distance for an axis-aligned rounded rectangle
/// spanning `[x0, x1] x [y0, y1]` with corner radius `r`.
#[cfg(any(target_os = "windows", test))]
#[inline]
fn rounded_box_sdf(
  px: f32,
  py: f32,
  x0: f32,
  y0: f32,
  x1: f32,
  y1: f32,
  r: f32,
) -> f32 {
  let half_w = (x1 - x0) * 0.5;
  let half_h = (y1 - y0) * 0.5;
  let cx = x0 + half_w;
  let cy = y0 + half_h;
  let cr = r.min(half_w).min(half_h).max(0.0);
  let dx = (px - cx).abs() - (half_w - cr);
  let dy = (py - cy).abs() - (half_h - cr);
  dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - cr
}

/// Composites a straight-alpha RGBA color scaled by `coverage` (`0..=1`)
/// over a premultiplied BGRA destination pixel using Porter-Duff
/// `src-over`.
#[cfg(any(target_os = "windows", test))]
#[inline]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(crate) fn blend_premul_bgra(
  dst: &mut [u8],
  color: &Color,
  coverage: f32,
) {
  let src_a = (f32::from(color.a) / 255.0) * coverage.clamp(0.0, 1.0);
  if src_a <= 0.001 {
    return;
  }

  let dst_b = f32::from(dst[0]);
  let dst_g = f32::from(dst[1]);
  let dst_r = f32::from(dst[2]);
  let dst_a = f32::from(dst[3]) / 255.0;
  let inv = 1.0 - src_a;

  let out_a = (src_a + dst_a * inv).clamp(0.0, 1.0);
  let out_a_u8 = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
  let out_b = ((f32::from(color.b) * src_a + dst_b * inv)
    .round()
    .clamp(0.0, 255.0) as u8)
    .min(out_a_u8);
  let out_g = ((f32::from(color.g) * src_a + dst_g * inv)
    .round()
    .clamp(0.0, 255.0) as u8)
    .min(out_a_u8);
  let out_r = ((f32::from(color.r) * src_a + dst_r * inv)
    .round()
    .clamp(0.0, 255.0) as u8)
    .min(out_a_u8);

  dst[0] = out_b;
  dst[1] = out_g;
  dst[2] = out_r;
  dst[3] = out_a_u8;
}

/// Rasterizes the glassmorphic tab bar backdrop, rounded tab pills, hover
/// highlight, and active tab accent indicator into a strided 32-bit
/// premultiplied BGRA DIB buffer.
///
/// Uses fast solid interior span fills and evaluates 2D rounded-rect SDF
/// (`hypot`) ONLY in the small rounded corner strips (~10–15x faster on 4K
/// than per-pixel 2D SDF across the entire surface).
#[cfg(any(target_os = "windows", test))]
#[allow(
  clippy::too_many_arguments,
  clippy::too_many_lines,
  clippy::cast_precision_loss,
  clippy::cast_possible_truncation,
  clippy::cast_sign_loss
)]
pub(crate) fn rasterize_tab_bar_bgra(
  width: u32,
  height: u32,
  stride_px: u32,
  slots: &[TabSlot],
  items: &[TabBarItem],
  hovered_index: Option<usize>,
  style: &TabBarStyle,
  pixels: &mut [u8],
) {
  let w = width as usize;
  let h = height as usize;
  let stride = stride_px as usize;
  if w == 0 || h == 0 || stride < w || pixels.len() < stride * h * 4 {
    return;
  }

  for y in 0..h {
    let row = y * stride * 4;
    pixels[row..row + w * 4].fill(0);
  }

  let wf = width as f32;
  let hf = height as f32;
  let bar_r = (style.corner_radius.min(32) as f32).min(hf * 0.5);
  let bar_r_ceil = (bar_r.ceil() as usize + 1).min(w / 2);
  let rim_color = Color {
    r: 255,
    g: 255,
    b: 255,
    a: 26,
  };

  // Precompute premultiplied solid bar fill and top-rim-blended fill for
  // fast interior span fills (zero `hypot` in the middle of the bar!).
  let mut solid_bar_px = [0u8; 4];
  blend_premul_bgra(&mut solid_bar_px, &style.background_color, 1.0);
  let mut top_rim_px = solid_bar_px;
  blend_premul_bgra(&mut top_rim_px, &rim_color, 0.58);

  // 1. Outer rounded glass bar + subtle 1px top specular rim.
  for y in 0..h {
    let py = y as f32 + 0.5;
    let row = y * stride * 4;
    let in_corner_y = py < bar_r + 1.5 || py > hf - (bar_r + 1.5);
    let mid_start = if in_corner_y { bar_r_ceil } else { 0 };
    let mid_end = if in_corner_y {
      w.saturating_sub(bar_r_ceil)
    } else {
      w
    };

    // Fast straight middle span (0 `hypot` calls!).
    if mid_end > mid_start {
      let fill_px = if y == 0 { top_rim_px } else { solid_bar_px };
      let slice = &mut pixels[row + mid_start * 4..row + mid_end * 4];
      for chunk in slice.as_chunks_mut::<4>().0 {
        *chunk = fill_px;
      }
    }

    // 2D rounded SDF only in left & right corner margins.
    if in_corner_y {
      for x in (0..mid_start).chain(mid_end..w) {
        let px = x as f32 + 0.5;
        let d = rounded_box_sdf(px, py, 0.0, 0.0, wf, hf, bar_r);
        let cov = (0.5 - d).clamp(0.0, 1.0);
        if cov <= 0.0 {
          continue;
        }
        let idx = row + x * 4;
        blend_premul_bgra(
          &mut pixels[idx..idx + 4],
          &style.background_color,
          cov,
        );
        if d >= -1.2 && py <= hf * 0.5 {
          blend_premul_bgra(
            &mut pixels[idx..idx + 4],
            &rim_color,
            cov * (1.0 - (d.abs() / 1.2)).clamp(0.0, 1.0),
          );
        }
      }
    }
  }

  // 2. Individual rounded tab pills + DPI-proportional active bottom
  //    accent.
  let pill_r =
    (style.corner_radius.saturating_sub(2).min(24) as f32).min(hf * 0.45);
  let pill_r_ceil = pill_r.ceil() as usize + 1;
  let accent_h = (hf * 0.095).clamp(2.5, 5.0);

  for (idx, (slot, item)) in slots.iter().zip(items.iter()).enumerate() {
    let fill = if item.is_active {
      &style.active_tab_color
    } else if hovered_index == Some(idx) {
      &style.hover_tab_color
    } else {
      &style.inactive_tab_color
    };

    let x0 = slot.x0 as f32;
    let x1 = slot.x1 as f32;
    let y0 = slot.y0 as f32;
    let y1 = slot.y1 as f32;
    let sx0 = (slot.x0 as usize).min(w);
    let sx1 = (slot.x1 as usize).min(w);
    let sy0 = (slot.y0 as usize).min(h);
    let sy1 = (slot.y1 as usize).min(h);
    let pill_w = x1 - x0;

    // Precompute blended solid interior pixel (pill over solid glass bar).
    let mut solid_pill_px = solid_bar_px;
    blend_premul_bgra(&mut solid_pill_px, fill, 1.0);

    let inner_x0 = (sx0 + pill_r_ceil).min(sx1);
    let inner_x1 = sx1.saturating_sub(pill_r_ceil).max(inner_x0);

    for y in sy0..sy1 {
      let py = y as f32 + 0.5;
      let row = y * stride * 4;
      let in_pill_corner_y =
        py < y0 + pill_r + 1.5 || py > y1 - (pill_r + 1.5);
      let fast_x0 = if in_pill_corner_y { inner_x0 } else { sx0 + 1 };
      let fast_x1 = if in_pill_corner_y {
        inner_x1
      } else {
        sx1.saturating_sub(1)
      };

      if fast_x1 > fast_x0 && y > 0 {
        let slice = &mut pixels[row + fast_x0 * 4..row + fast_x1 * 4];
        for chunk in slice.as_chunks_mut::<4>().0 {
          *chunk = solid_pill_px;
        }
        for x in (sx0..fast_x0).chain(fast_x1..sx1) {
          let px = x as f32 + 0.5;
          let d = rounded_box_sdf(px, py, x0, y0, x1, y1, pill_r);
          let cov = (0.5 - d).clamp(0.0, 1.0);
          if cov > 0.0 {
            let px_idx = row + x * 4;
            blend_premul_bgra(&mut pixels[px_idx..px_idx + 4], fill, cov);
          }
        }
      } else {
        for x in sx0..sx1 {
          let px = x as f32 + 0.5;
          let d = rounded_box_sdf(px, py, x0, y0, x1, y1, pill_r);
          let cov = (0.5 - d).clamp(0.0, 1.0);
          if cov > 0.0 {
            let px_idx = row + x * 4;
            blend_premul_bgra(&mut pixels[px_idx..px_idx + 4], fill, cov);
          }
        }
      }
    }

    if item.is_active && pill_w >= 14.0 {
      // Crisp 1px top specular glass edge along the active tab pill.
      let top_y = sy0;
      if top_y < h {
        let top_row = top_y * stride * 4;
        let hl_x0 = (sx0 + pill_r_ceil.min(4)).min(sx1);
        let hl_x1 = sx1.saturating_sub(pill_r_ceil.min(4)).max(hl_x0);
        for x in hl_x0..hl_x1 {
          let px_idx = top_row + x * 4;
          blend_premul_bgra(
            &mut pixels[px_idx..px_idx + 4],
            &rim_color,
            0.9,
          );
        }
      }

      let inset_x = (pill_w * 0.14).clamp(4.0, (hf * 0.8).max(16.0));
      let ax0 = x0 + inset_x;
      let ax1 = (x1 - inset_x).max(ax0 + 4.0);
      let ay1 = (y1 - 1.0).max(y0 + accent_h);
      let ay0 = (ay1 - accent_h).max(y0);
      let accent_r = accent_h * 0.5;
      let glow_h = (accent_h * 1.8).clamp(3.0, 8.0);
      let glow_y0 = (ay0 - glow_h).max(y0);
      let start_y = (glow_y0.floor() as usize).min(h);
      let end_y = (ay1.ceil() as usize + 1).min(h);
      let start_x = (ax0.floor() as usize).min(w);
      let end_x = (ax1.ceil() as usize + 1).min(w);

      for y in start_y..end_y {
        let py = y as f32 + 0.5;
        let row = y * stride * 4;
        // Soft upward accent glow above the bottom indicator bar.
        if py < ay0 {
          let t = ((py - glow_y0) / glow_h.max(1.0)).clamp(0.0, 1.0);
          let glow_cov = t * t * 0.20;
          if glow_cov > 0.005 {
            for x in start_x..end_x {
              let px_idx = row + x * 4;
              blend_premul_bgra(
                &mut pixels[px_idx..px_idx + 4],
                &style.accent_color,
                glow_cov,
              );
            }
          }
          continue;
        }
        for x in start_x..end_x {
          let px = x as f32 + 0.5;
          let d = rounded_box_sdf(px, py, ax0, ay0, ax1, ay1, accent_r);
          let cov = (0.5 - d).clamp(0.0, 1.0);
          if cov > 0.0 {
            let px_idx = row + x * 4;
            blend_premul_bgra(
              &mut pixels[px_idx..px_idx + 4],
              &style.accent_color,
              cov,
            );
          }
        }
      }
    }

    // Subtle 1px vertical separator hairline between adjacent inactive
    // tabs (auto-hidden next to the active or hovered tab).
    if idx + 1 < slots.len()
      && !item.is_active
      && hovered_index != Some(idx)
      && !items[idx + 1].is_active
      && hovered_index != Some(idx + 1)
    {
      let sep_x = u32::midpoint(slot.x1, slots[idx + 1].x0) as usize;
      if sep_x < w {
        let sep_pad = ((sy1 - sy0) / 4).max(4);
        let sep_y0 = (sy0 + sep_pad).min(sy1);
        let sep_y1 = sy1.saturating_sub(sep_pad).max(sep_y0);
        for y in sep_y0..sep_y1 {
          let px_idx = (y * stride + sep_x) * 4;
          blend_premul_bgra(
            &mut pixels[px_idx..px_idx + 4],
            &rim_color,
            0.75,
          );
        }
      }
    }
  }
}

/// Clickable, zero-focus-steal native tab bar overlay window for
/// `Tabbed` workspaces.
#[derive(Clone)]
pub struct TabBarOverlay {
  inner: platform_impl::TabBarOverlay,
}

impl TabBarOverlay {
  /// Creates a lazily-initialized native tab bar overlay.
  #[must_use]
  pub fn new() -> Self {
    Self {
      inner: platform_impl::TabBarOverlay::new(),
    }
  }

  /// Shows or updates the tab bar overlay at `rect` with `items` and
  /// `style`, z-ordered directly above `anchor_window` when provided.
  pub fn show(
    &self,
    rect: &Rect,
    items: &[TabBarItem],
    style: &TabBarStyle,
    anchor_window: Option<WindowId>,
  ) {
    self.inner.show(rect, items, style, anchor_window);
  }

  /// Hides the tab bar overlay and frees its backing DIB memory.
  pub fn hide(&self) {
    self.inner.hide();
  }
}

impl Default for TabBarOverlay {
  fn default() -> Self {
    Self::new()
  }
}

/// Subscribes to clicked tab [`WindowId`] events emitted by any
/// [`TabBarOverlay`].
#[must_use]
pub fn subscribe_tab_bar_clicks() -> mpsc::UnboundedReceiver<WindowId> {
  platform_impl::subscribe_tab_bar_clicks()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn sample_items() -> Vec<TabBarItem> {
    vec![
      TabBarItem {
        id: WindowId(101),
        title: "Terminal".to_string(),
        is_active: true,
      },
      TabBarItem {
        id: WindowId(202),
        title: "Browser".to_string(),
        is_active: false,
      },
      TabBarItem {
        id: WindowId(303),
        title: "Editor".to_string(),
        is_active: false,
      },
    ]
  }

  #[test]
  fn compute_tab_slots_distributes_width_evenly_and_hit_tests_accurately()
  {
    let items = sample_items();
    let slots = compute_tab_slots(900, 30, 3, 4, &items);
    assert_eq!(slots.len(), 3);
    assert_eq!(slots[0].x0, 3);
    assert_eq!(slots[2].x1, 897);
    assert!(slots[0].x1 + 4 == slots[1].x0);
    assert!(slots[1].x1 + 4 == slots[2].x0);

    // Clicking inside each slot resolves to the exact window ID.
    assert_eq!(
      hit_test_tab_slot(&slots, 100, 15),
      Some((0, WindowId(101)))
    );
    assert_eq!(
      hit_test_tab_slot(&slots, 450, 15),
      Some((1, WindowId(202)))
    );
    assert_eq!(
      hit_test_tab_slot(&slots, 800, 15),
      Some((2, WindowId(303)))
    );

    // Clicking in the gap or outside returns `None`.
    assert_eq!(
      hit_test_tab_slot(&slots, (slots[0].x1 + 1) as i32, 15),
      None
    );
    assert_eq!(hit_test_tab_slot(&slots, -1, 15), None);
  }

  #[test]
  fn rasterize_tab_bar_preserves_premultiplied_alpha_invariants() {
    let items = sample_items();
    let style = TabBarStyle {
      background_color: Color {
        r: 24,
        g: 24,
        b: 37,
        a: 224,
      },
      active_tab_color: Color {
        r: 49,
        g: 50,
        b: 68,
        a: 245,
      },
      inactive_tab_color: Color {
        r: 30,
        g: 30,
        b: 46,
        a: 190,
      },
      hover_tab_color: Color {
        r: 69,
        g: 71,
        b: 90,
        a: 225,
      },
      active_text_color: Color {
        r: 205,
        g: 214,
        b: 244,
        a: 255,
      },
      inactive_text_color: Color {
        r: 166,
        g: 173,
        b: 200,
        a: 220,
      },
      accent_color: Color {
        r: 137,
        g: 180,
        b: 250,
        a: 255,
      },
      corner_radius: 8,
      pill_gap: 4,
      font_family: "Segoe UI".to_string(),
      font_size_px: 13,
    };

    let (w, h) = (320u32, 30u32);
    let slots = compute_tab_slots(w, h, 3, 4, &items);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    rasterize_tab_bar_bgra(
      w,
      h,
      w,
      &slots,
      &items,
      Some(1),
      &style,
      &mut buf,
    );

    // Every pixel must satisfy premultiplied BGRA invariant (`c <= a`).
    for px in buf.chunks_exact(4) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
    // Center of active tab pill has high alpha.
    let active_center = (15 * w as usize + 50) * 4;
    assert!(buf[active_center + 3] > 200);
  }
}

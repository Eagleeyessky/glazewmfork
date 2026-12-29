use crate::{platform_impl, Color, Dispatcher, Rect, WindowId};

/// Z-order placement policy for a click-through layered overlay window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayZOrder {
  /// Always above all normal and topmost windows.
  TopMost,
  /// Directly above the specified window, matching its topmost band.
  Above(WindowId),
  /// Directly beneath the specified window, matching its topmost band
  /// (ideal for drag drop-zone previews underneath the dragged window).
  Below(WindowId),
}

/// Visual styling specification for a click-through layered overlay window.
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayStyle {
  /// Optional translucent interior fill color. `None` renders a hollow
  /// border ring.
  pub fill_color: Option<Color>,

  /// Primary border stroke color.
  pub border_color: Color,

  /// Optional secondary border color for a smooth 2-stop linear gradient.
  pub gradient_color: Option<Color>,

  /// Linear gradient angle in degrees when `gradient_color` is set.
  pub gradient_angle_deg: f32,

  /// Border stroke thickness in pixels.
  pub border_width: u32,

  /// Rounded corner radius in pixels.
  pub corner_radius: u32,

  /// Optional soft outer glow/halo radius in pixels (`0` disables glow).
  ///
  /// When non-zero, the caller should expand the overlay `Rect` outward
  /// by `glow_radius` on all four sides so the crisp border ring sits
  /// flush with the target window while the halo radiates cleanly outside.
  pub glow_radius: u32,

  /// Peak opacity multiplier (`0.0..=1.0`) for the soft outer glow halo.
  pub glow_intensity: f32,
}

/// Click-through, non-activating layered overlay window used for custom
/// focus borders and interactive drag drop-zone previews.
///
/// Cloning shares the same underlying native overlay handle so background
/// animation workers can update the overlay position in lockstep with
/// animating windows.
///
/// # Platform-specific
///
/// - **Windows**: Runs on a dedicated overlay Win32 UI thread (completely
///   isolated from the `WH_KEYBOARD_LL` hook thread) using a reusable
///   high-water-mark 32-bit BGRA DIB surface and `UpdateLayeredWindow`.
/// - **macOS**: Currently a no-op stub.
#[derive(Clone)]
pub struct OverlayWindow {
  inner: platform_impl::OverlayWindow,
}

impl OverlayWindow {
  /// Creates a new click-through overlay window.
  #[must_use]
  pub fn new(topmost: bool, dispatcher: Dispatcher) -> Self {
    Self {
      inner: platform_impl::OverlayWindow::new(topmost, dispatcher),
    }
  }

  /// Shows or updates the overlay at `rect` with `style` and `z_order`.
  pub fn show(
    &self,
    rect: &Rect,
    style: &OverlayStyle,
    z_order: OverlayZOrder,
  ) {
    self.inner.show(rect, style, z_order);
  }

  /// Hides the overlay and releases its backing surface memory.
  pub fn hide(&self) {
    self.inner.hide();
  }
}

/// Blocks until the next DWM composition frame (`VSync`) on Windows, or
/// sleeps ~8 ms on other platforms.
pub fn dwm_flush() {
  platform_impl::dwm_flush();
}

/// Strategy for clearing stale pixels in a reused overlay DIB buffer.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClearRegion {
  /// Buffer is freshly allocated and already zeroed by the OS.
  AlreadyZeroed,
  /// Clear the entire active `(width, height)` rectangle before painting.
  FullActiveRect,
  /// Clear only an outer ring of `prev_margin` pixels (for hollow-to-hollow
  /// style updates at unchanged size, avoiding multi-megabyte interior
  /// `memset`s).
  HollowMargin(usize),
}

/// Computes the outer corner/border/glow SDF margin for `style`.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn overlay_corner_margin(style: &OverlayStyle) -> usize {
  style
    .glow_radius
    .min(64)
    .saturating_add(style.border_width.min(32))
    .saturating_add(style.corner_radius.min(64))
    .saturating_add(2) as usize
}

/// Rasterizes an anti-aliased rounded rectangle (solid or 2-stop linear
/// gradient border, optional soft outer glow halo, and optional
/// translucent fill) into a strided 32-bit premultiplied BGRA buffer of
/// row stride `stride_px` pixels (`stride_px >= width`).
///
/// Performance optimizations:
/// - Straight top/bottom/left/right spans only evaluate SDF over
///   `straight_margin = glow + border_width + 2`, while the full
///   `corner_margin` (including `corner_radius`) is evaluated ONLY in the
///   4 corner quadrants — cutting SDF pixel count by ~3x on large windows.
/// - In hollow mode (`fill_color.is_none()`), the interior is never
///   touched.
/// - In filled mode (`fill_color.is_some()`), the uniform interior is
///   bulk-filled via `as_chunks_mut::<4>()`.
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::too_many_lines)]
pub(crate) fn rasterize_overlay_bgra(
  width: u32,
  height: u32,
  stride_px: u32,
  style: &OverlayStyle,
  pixels: &mut [u8],
  clear_region: ClearRegion,
) {
  let w = width as usize;
  let h = height as usize;
  let stride = stride_px as usize;
  if w == 0 || h == 0 || stride < w {
    return;
  }

  let required_bytes = match stride.checked_mul(h).and_then(|v| v.checked_mul(4)) {
    Some(n) if n <= pixels.len() => n,
    _ => return,
  };
  let _ = required_bytes;

  // Clear only the region that could contain stale pixels.
  match clear_region {
    ClearRegion::AlreadyZeroed => {}
    ClearRegion::FullActiveRect => {
      if stride == w {
        pixels[..w * h * 4].fill(0);
      } else {
        for y in 0..h {
          let row = y * stride * 4;
          pixels[row..row + w * 4].fill(0);
        }
      }
    }
    ClearRegion::HollowMargin(prev_m) => {
      let m = prev_m.min(w / 2).min(h / 2);
      if m * 2 >= w || m * 2 >= h {
        for y in 0..h {
          let row = y * stride * 4;
          pixels[row..row + w * 4].fill(0);
        }
      } else {
        for y in 0..m {
          let row = y * stride * 4;
          pixels[row..row + w * 4].fill(0);
        }
        for y in (h - m)..h {
          let row = y * stride * 4;
          pixels[row..row + w * 4].fill(0);
        }
        for y in m..(h - m) {
          let row = y * stride * 4;
          pixels[row..row + m * 4].fill(0);
          pixels[row + (w - m) * 4..row + w * 4].fill(0);
        }
      }
    }
  }

  #[allow(clippy::cast_precision_loss)]
  let wf = width as f32;
  #[allow(clippy::cast_precision_loss)]
  let hf = height as f32;
  let cx = wf * 0.5;
  let cy = hf * 0.5;

  let clamped_glow = style.glow_radius.min(64);
  let clamped_bw = style.border_width.min(32);
  let clamped_radius = style.corner_radius.min(64);

  #[allow(clippy::cast_precision_loss)]
  let glow_pad =
    (clamped_glow as f32).min((cx - 1.0).min(cy - 1.0).max(0.0));
  let glow_intensity = if style.glow_intensity.is_finite() {
    style.glow_intensity.clamp(0.0, 1.0)
  } else {
    0.0
  };

  // Half-extents of the crisp rounded rectangle (inset by `glow_pad`).
  let hx = (cx - glow_pad).max(1.0);
  let hy = (cy - glow_pad).max(1.0);

  #[allow(clippy::cast_precision_loss)]
  let radius = (clamped_radius as f32).min(hx.min(hy));
  #[allow(clippy::cast_precision_loss)]
  let bw = clamped_bw as f32;

  let angle = if style.gradient_angle_deg.is_finite() {
    style.gradient_angle_deg
  } else {
    45.0
  };
  let rad = angle.to_radians();
  let dir_x = rad.cos();
  let dir_y = rad.sin();
  let proj_extent = (hx * dir_x.abs() + hy * dir_y.abs()).max(1.0);

  let straight_margin =
    clamped_glow.saturating_add(clamped_bw).saturating_add(2) as usize;
  let corner_margin = overlay_corner_margin(style);

  let write_pixel = |buf: &mut [u8], x: usize, y: usize| {
    #[allow(clippy::cast_precision_loss)]
    let dx = (x as f32 + 0.5) - cx;
    #[allow(clippy::cast_precision_loss)]
    let dy = (y as f32 + 0.5) - cy;

    let qx = dx.abs() - (hx - radius);
    let qy = dy.abs() - (hy - radius);
    let sd = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;

    // 1px smooth anti-aliased edge coverage for the crisp rounded rect.
    let outer_cov = (0.5 - sd).clamp(0.0, 1.0);

    // Smooth Gaussian-like outer glow falloff radiating outward from
    // `sd > -0.5` across `glow_pad + 0.5` so even `glow_radius == 1`
    // renders a clean soft halo and larger radii fade smoothly.
    let glow_cov = if glow_pad > 0.0 && glow_intensity > 0.0 && sd > -0.5 {
      let norm = ((sd + 0.5) / (glow_pad + 0.5)).clamp(0.0, 1.0);
      let falloff = (1.0 - norm).powi(2) * (-1.35 * norm).exp();
      (falloff * glow_intensity * (1.0 - outer_cov)).clamp(0.0, 1.0)
    } else {
      0.0
    };

    if outer_cov <= 0.0 && glow_cov <= 0.0 {
      return;
    }

    let inner_cov = if bw > 0.0 {
      (0.5 - (sd + bw)).clamp(0.0, 1.0)
    } else {
      outer_cov
    };
    let border_cov = (outer_cov - inner_cov).clamp(0.0, 1.0);
    let stroke_cov = (border_cov + glow_cov).clamp(0.0, 1.0);

    let (br, bg, bb, ba) = if let Some(grad) = &style.gradient_color {
      let t = (((dx * dir_x + dy * dir_y) / proj_extent) * 0.5 + 0.5)
        .clamp(0.0, 1.0);
      (
        lerp_u8(style.border_color.r, grad.r, t),
        lerp_u8(style.border_color.g, grad.g, t),
        lerp_u8(style.border_color.b, grad.b, t),
        lerp_u8(style.border_color.a, grad.a, t),
      )
    } else {
      (
        f32::from(style.border_color.r),
        f32::from(style.border_color.g),
        f32::from(style.border_color.b),
        f32::from(style.border_color.a),
      )
    };

    let border_alpha = (ba / 255.0) * stroke_cov;

    let (mut out_r, mut out_g, mut out_b, mut out_a) = (
      br * border_alpha,
      bg * border_alpha,
      bb * border_alpha,
      border_alpha,
    );

    if let Some(fill) = &style.fill_color {
      if inner_cov > 0.0 {
        let fill_alpha = (f32::from(fill.a) / 255.0) * inner_cov;
        let inv = 1.0 - out_a;
        out_r += f32::from(fill.r) * fill_alpha * inv;
        out_g += f32::from(fill.g) * fill_alpha * inv;
        out_b += f32::from(fill.b) * fill_alpha * inv;
        out_a += fill_alpha * inv;
      }
    }

    let idx = (y * stride + x) * 4;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    {
      // Enforce Win32 `AC_SRC_ALPHA` premultiplied invariant: R, G, B <= A.
      let a = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
      buf[idx] = (out_b.round().clamp(0.0, 255.0) as u8).min(a);
      buf[idx + 1] = (out_g.round().clamp(0.0, 255.0) as u8).min(a);
      buf[idx + 2] = (out_r.round().clamp(0.0, 255.0) as u8).min(a);
      buf[idx + 3] = a;
    }
  };

  let interior_fill_bgra = style.fill_color.as_ref().map(|fill| {
    let alpha = fill.a;
    let af = f32::from(alpha) / 255.0;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let blue = ((f32::from(fill.b) * af).round().clamp(0.0, 255.0) as u8)
      .min(alpha);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let green = ((f32::from(fill.g) * af).round().clamp(0.0, 255.0) as u8)
      .min(alpha);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let red = ((f32::from(fill.r) * af).round().clamp(0.0, 255.0) as u8)
      .min(alpha);
    [blue, green, red, alpha]
  });

  if corner_margin.saturating_mul(2) < w
    && corner_margin.saturating_mul(2) < h
  {
    let fill_span = |buf: &mut [u8], y: usize, x0: usize, x1: usize| {
      if let Some(fill_px) = interior_fill_bgra {
        let start = (y * stride + x0) * 4;
        let end = (y * stride + x1) * 4;
        let (chunks, _) = buf[start..end].as_chunks_mut::<4>();
        chunks.fill(fill_px);
      }
    };

    // Top thin straight strip (full width).
    for y in 0..straight_margin {
      for x in 0..w {
        write_pixel(pixels, x, y);
      }
    }
    // Top corner shoulder rows: SDF only in left/right corner boxes; fast
    // bulk-fill (or skip) in the center.
    for y in straight_margin..corner_margin {
      for x in 0..corner_margin {
        write_pixel(pixels, x, y);
      }
      fill_span(pixels, y, corner_margin, w - corner_margin);
      for x in (w - corner_margin)..w {
        write_pixel(pixels, x, y);
      }
    }
    // Middle rows: SDF only on thin `straight_margin` left/right edges!
    for y in corner_margin..(h - corner_margin) {
      for x in 0..straight_margin {
        write_pixel(pixels, x, y);
      }
      fill_span(pixels, y, straight_margin, w - straight_margin);
      for x in (w - straight_margin)..w {
        write_pixel(pixels, x, y);
      }
    }
    // Bottom corner shoulder rows.
    for y in (h - corner_margin)..(h - straight_margin) {
      for x in 0..corner_margin {
        write_pixel(pixels, x, y);
      }
      fill_span(pixels, y, corner_margin, w - corner_margin);
      for x in (w - corner_margin)..w {
        write_pixel(pixels, x, y);
      }
    }
    // Bottom thin straight strip (full width).
    for y in (h - straight_margin)..h {
      for x in 0..w {
        write_pixel(pixels, x, y);
      }
    }
  } else {
    for y in 0..h {
      for x in 0..w {
        write_pixel(pixels, x, y);
      }
    }
  }
}

/// Linearly interpolates between two `u8` channels.
#[cfg(any(target_os = "windows", test))]
fn lerp_u8(a: u8, b: u8, t: f32) -> f32 {
  f32::from(a) + (f32::from(b) - f32::from(a)) * t
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn hollow_border_leaves_center_transparent_and_paints_edges() {
    let style = OverlayStyle {
      fill_color: None,
      border_color: Color {
        r: 100,
        g: 150,
        b: 255,
        a: 255,
      },
      gradient_color: Some(Color {
        r: 255,
        g: 100,
        b: 150,
        a: 255,
      }),
      gradient_angle_deg: 0.0,
      border_width: 4,
      corner_radius: 6,
      glow_radius: 0,
      glow_intensity: 0.0,
    };

    let (w, h) = (64u32, 64u32);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    rasterize_overlay_bgra(
      w,
      h,
      w,
      &style,
      &mut buf,
      ClearRegion::AlreadyZeroed,
    );

    let center = ((32 * 64 + 32) * 4) as usize;
    assert_eq!(buf[center + 3], 0);

    let top_edge = ((1 * 64 + 32) * 4) as usize;
    assert_eq!(buf[top_edge + 3], 255);

    let left_edge = ((32 * 64 + 1) * 4) as usize;
    let right_edge = ((32 * 64 + 62) * 4) as usize;
    assert!(buf[right_edge + 2] > buf[left_edge + 2]);

    for px in buf.chunks_exact(4) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
  }

  #[test]
  fn filled_drag_preview_supports_strided_high_water_mark_buffer() {
    let style = OverlayStyle {
      fill_color: Some(Color {
        r: 141,
        g: 188,
        b: 255,
        a: 64,
      }),
      border_color: Color {
        r: 141,
        g: 188,
        b: 255,
        a: 255,
      },
      gradient_color: None,
      gradient_angle_deg: 0.0,
      border_width: 2,
      corner_radius: 4,
      glow_radius: 0,
      glow_intensity: 0.0,
    };

    // Simulate a 128px-wide reusable DIB painting a 64x64 active overlay.
    let stride = 128usize;
    let mut buf = vec![0u8; stride * 64 * 4];
    rasterize_overlay_bgra(
      64,
      64,
      128,
      &style,
      &mut buf,
      ClearRegion::AlreadyZeroed,
    );

    let center = (32 * stride + 32) * 4;
    assert_eq!(buf[center + 3], 64);
    // Pixels beyond `width` in the strided buffer stay untouched (0).
    let out_of_bounds = (32 * stride + 96) * 4;
    assert_eq!(buf[out_of_bounds + 3], 0);

    for px in buf.chunks_exact(4) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
  }

  #[test]
  fn glow_border_renders_soft_outer_halo_even_at_radius_one() {
    let make_style = |glow_radius| OverlayStyle {
      fill_color: None,
      border_color: Color {
        r: 137,
        g: 180,
        b: 250,
        a: 255,
      },
      gradient_color: Some(Color {
        r: 203,
        g: 166,
        b: 247,
        a: 255,
      }),
      gradient_angle_deg: 45.0,
      border_width: 3,
      corner_radius: 8,
      glow_radius,
      glow_intensity: 0.55,
    };

    // Verify 1px glow actually paints a subtle exterior halo (not 0).
    let mut buf1 = vec![0u8; 64 * 64 * 4];
    rasterize_overlay_bgra(
      64,
      64,
      64,
      &make_style(1),
      &mut buf1,
      ClearRegion::AlreadyZeroed,
    );
    let halo1 = (32) * 4; // y=0, x=32 (1px outside inset border)
    assert!(buf1[halo1 + 3] > 0 && buf1[halo1 + 3] < 200);

    // Verify 10px glow renders smooth gradient halo with valid alpha.
    let mut buf10 = vec![0u8; 96 * 96 * 4];
    rasterize_overlay_bgra(
      96,
      96,
      96,
      &make_style(10),
      &mut buf10,
      ClearRegion::AlreadyZeroed,
    );
    let center = (48 * 96 + 48) * 4;
    assert_eq!(buf10[center + 3], 0);
    let halo = (6 * 96 + 48) * 4;
    let ring = (11 * 96 + 48) * 4;
    assert!(buf10[halo + 3] > 0 && buf10[halo + 3] < 200);
    assert_eq!(buf10[ring + 3], 255);

    for px in buf10.chunks_exact(4) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
  }
}

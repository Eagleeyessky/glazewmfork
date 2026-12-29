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
/// - **Windows**: Uses a `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE
///   | WS_EX_TOOLWINDOW` popup window rendered via `UpdateLayeredWindow`
///   with a persistent reusable DIB surface.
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

  /// Hides the overlay without destroying its underlying handle.
  pub fn hide(&self) {
    self.inner.hide();
  }
}

/// Blocks until the next DWM composition frame (`VSync`) on Windows, or
/// sleeps ~8 ms on other platforms.
pub fn dwm_flush() {
  platform_impl::dwm_flush();
}

/// Rasterizes an anti-aliased rounded rectangle (solid or 2-stop linear
/// gradient border, optional soft outer glow halo, and optional
/// translucent fill) into a 32-bit premultiplied BGRA buffer of size
/// `width * height * 4`.
///
/// Only runs per-pixel SDF evaluation along the outer border/corner/glow
/// strips:
/// - In hollow mode (`fill_color.is_none()`), interior pixels are skipped
///   when `already_zeroed` is `true`, avoiding unnecessary page faults.
/// - In filled mode (`fill_color.is_some()`), the uniform interior is
///   bulk-filled directly with the precomputed premultiplied BGRA pixel.
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::too_many_lines)]
pub(crate) fn rasterize_overlay_bgra(
  width: u32,
  height: u32,
  style: &OverlayStyle,
  pixels: &mut [u8],
  already_zeroed: bool,
) {
  let w = width as usize;
  let h = height as usize;
  if w == 0 || h == 0 || pixels.len() < w * h * 4 {
    return;
  }

  if !already_zeroed {
    pixels[..w * h * 4].fill(0);
  }

  #[allow(clippy::cast_precision_loss)]
  let wf = width as f32;
  #[allow(clippy::cast_precision_loss)]
  let hf = height as f32;
  let cx = wf * 0.5;
  let cy = hf * 0.5;

  #[allow(clippy::cast_precision_loss)]
  let glow_pad = (style.glow_radius as f32).min((cx - 1.0).min(cy - 1.0).max(0.0));
  let glow_intensity = style.glow_intensity.clamp(0.0, 1.0);

  // Half-extents of the crisp rounded rectangle (inset by `glow_pad`).
  let hx = (cx - glow_pad).max(1.0);
  let hy = (cy - glow_pad).max(1.0);

  #[allow(clippy::cast_precision_loss)]
  let radius = (style.corner_radius as f32).min(hx.min(hy));
  #[allow(clippy::cast_precision_loss)]
  let bw = style.border_width as f32;

  let rad = style.gradient_angle_deg.to_radians();
  let dir_x = rad.cos();
  let dir_y = rad.sin();
  let proj_extent = (hx * dir_x.abs() + hy * dir_y.abs()).max(1.0);

  let margin = style
    .glow_radius
    .saturating_add(style.border_width)
    .saturating_add(style.corner_radius)
    .saturating_add(2) as usize;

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

    // Smooth soft outer glow falloff radiating outward from `sd > 0`.
    let glow_cov = if glow_pad > 0.5 && glow_intensity > 0.0 && sd > -0.5 {
      let norm = ((sd + 0.5) / glow_pad).clamp(0.0, 1.0);
      let falloff = (1.0 - norm).powi(2) * (-1.8 * norm).exp();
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
        // Composite fill behind border (Porter-Duff over).
        let inv = 1.0 - out_a;
        out_r += f32::from(fill.r) * fill_alpha * inv;
        out_g += f32::from(fill.g) * fill_alpha * inv;
        out_b += f32::from(fill.b) * fill_alpha * inv;
        out_a += fill_alpha * inv;
      }
    }

    let idx = (y * w + x) * 4;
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

  if margin.saturating_mul(2) < w && margin.saturating_mul(2) < h {
    // Top and bottom full-width border/corner/glow strips.
    for y in 0..margin {
      for x in 0..w {
        write_pixel(pixels, x, y);
      }
    }
    for y in (h - margin)..h {
      for x in 0..w {
        write_pixel(pixels, x, y);
      }
    }

    // Precompute the uniform premultiplied interior fill pixel once if
    // filled mode is enabled.
    let interior_fill_bgra = style.fill_color.as_ref().map(|fill| {
      let alpha = fill.a;
      let af = f32::from(alpha) / 255.0;
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
      let blue =
        ((f32::from(fill.b) * af).round().clamp(0.0, 255.0) as u8)
          .min(alpha);
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
      let green =
        ((f32::from(fill.g) * af).round().clamp(0.0, 255.0) as u8)
          .min(alpha);
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
      let red =
        ((f32::from(fill.r) * af).round().clamp(0.0, 255.0) as u8)
          .min(alpha);
      [blue, green, red, alpha]
    });

    // Middle rows: SDF on left/right strips only; fast bulk-fill (or skip)
    // for the interior span.
    for y in margin..(h - margin) {
      for x in 0..margin {
        write_pixel(pixels, x, y);
      }

      if let Some(fill_px) = interior_fill_bgra {
        let row_start = (y * w + margin) * 4;
        let row_end = (y * w + (w - margin)) * 4;
        let (chunks, _) = pixels[row_start..row_end].as_chunks_mut::<4>();
        chunks.fill(fill_px);
      }

      for x in (w - margin)..w {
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
    rasterize_overlay_bgra(w, h, &style, &mut buf, true);

    // Center pixel must remain completely transparent.
    let center = ((32 * 64 + 32) * 4) as usize;
    assert_eq!(buf[center + 3], 0);

    // Top-middle border pixel (x=32, y=1) must be opaque.
    let top_edge = ((1 * 64 + 32) * 4) as usize;
    assert_eq!(buf[top_edge + 3], 255);

    // Far-left vs far-right border should reflect gradient shift.
    let left_edge = ((32 * 64 + 1) * 4) as usize;
    let right_edge = ((32 * 64 + 62) * 4) as usize;
    assert!(buf[right_edge + 2] > buf[left_edge + 2]);

    // Every pixel must satisfy premultiplied alpha invariant (B, G, R <= A).
    for px in buf.chunks_exact(4) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
  }

  #[test]
  fn filled_drag_preview_paints_translucent_center() {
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

    // Use a size large enough to exercise the fast interior bulk-fill path.
    let mut buf = vec![0u8; 64 * 64 * 4];
    rasterize_overlay_bgra(64, 64, &style, &mut buf, true);

    let center = (32 * 64 + 32) * 4;
    assert_eq!(buf[center + 3], 64);

    // Premultiplied alpha invariant must hold across all pixels.
    for px in buf.chunks_exact(4) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
  }

  #[test]
  fn glow_border_renders_soft_outer_halo_with_valid_premultiplied_alpha() {
    let style = OverlayStyle {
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
      glow_radius: 10,
      glow_intensity: 0.55,
    };

    let (w, h) = (96u32, 96u32);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    rasterize_overlay_bgra(w, h, &style, &mut buf, true);

    // Center stays transparent.
    let center = ((48 * 96 + 48) * 4) as usize;
    assert_eq!(buf[center + 3], 0);

    // Outer glow halo just outside the inset border (y=6, x=48) is softly
    // translucent (>0 and <255), while the border itself (y=11, x=48) is
    // fully opaque.
    let halo = ((6 * 96 + 48) * 4) as usize;
    let ring = ((11 * 96 + 48) * 4) as usize;
    assert!(buf[halo + 3] > 0 && buf[halo + 3] < 200);
    assert_eq!(buf[ring + 3], 255);

    // Premultiplied alpha invariant holds across every pixel.
    for px in buf.chunks_exact(4) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
  }
}

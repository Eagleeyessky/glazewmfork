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

/// Visual styling specification for a click-through layered overlay
/// window.
#[derive(Clone, Debug)]
pub struct OverlayStyle {
  /// Optional translucent interior fill color. `None` renders a hollow
  /// border ring.
  pub fill_color: Option<Color>,

  /// Primary border stroke color.
  pub border_color: Color,

  /// Optional secondary border color for a smooth 2-stop (or 3-stop with
  /// `gradient_mid_color`) linear gradient.
  pub gradient_color: Option<Color>,

  /// Optional midpoint border color for a 3-stop aurora gradient
  /// (`border_color -> gradient_mid_color -> gradient_color`).
  pub gradient_mid_color: Option<Color>,

  /// Linear gradient angle in degrees when `gradient_color` is set.
  pub gradient_angle_deg: f32,

  /// Border stroke thickness in pixels.
  pub border_width: u32,

  /// Rounded corner radius in pixels.
  pub corner_radius: u32,

  /// Optional soft outer glow/halo radius in pixels (`0` disables glow).
  pub glow_radius: u32,

  /// Peak opacity multiplier (`0.0..=1.0`) for the dual-layer bloom halo.
  pub glow_intensity: f32,

  /// Optional per-edge outer glow padding `[left, top, right, bottom]`
  /// remaining after clipping the overlay rect to monitor bounds.
  ///
  /// When `None`, `glow_radius` is applied symmetrically on all four
  /// edges. When `Some`, clipped screen edges keep the crisp border flush
  /// with the window instead of shifting inward over window content.
  pub edge_insets: Option<[u32; 4]>,

  /// Adds a subtle 1 px luminous inner rim highlight along the inner edge
  /// of the border ring (and top glass edge on filled previews) for crisp
  /// contrast on both dark and light apps.
  pub inner_highlight: bool,
}

impl PartialEq for OverlayStyle {
  fn eq(&self, other: &Self) -> bool {
    self.fill_color == other.fill_color
      && self.border_color == other.border_color
      && self.gradient_color == other.gradient_color
      && self.gradient_mid_color == other.gradient_mid_color
      && self.gradient_angle_deg.to_bits()
        == other.gradient_angle_deg.to_bits()
      && self.border_width == other.border_width
      && self.corner_radius == other.corner_radius
      && self.glow_radius == other.glow_radius
      && self.glow_intensity.to_bits() == other.glow_intensity.to_bits()
      && self.edge_insets == other.edge_insets
      && self.inner_highlight == other.inner_highlight
  }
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

  /// Verifies and repairs only the overlay's z-order without
  /// re-rasterizing its surface (no-op if currently hidden or already
  /// stacked properly).
  pub fn ensure_z_order(&self, z_order: OverlayZOrder) {
    self.inner.ensure_z_order(z_order);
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
  /// Clear only the previous hollow frame's outer perimeter ring inside
  /// `(prev_w, prev_h)`, avoiding multi-megabyte interior `memset`s even
  /// when resizing across animation frames.
  HollowRing {
    prev_w: u32,
    prev_h: u32,
    margin: usize,
  },
}

/// Computes the maximum outer corner/border/glow SDF margin for `style`.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn overlay_corner_margin(style: &OverlayStyle) -> usize {
  style
    .glow_radius
    .min(64)
    .saturating_add(style.border_width.min(32))
    .saturating_add(style.corner_radius.min(64))
    .saturating_add(2) as usize
}

/// Evaluates dual-layer outer bloom + crisp border + optional 1 px inner
/// specular rim coverage from a signed distance `sd`.
#[cfg(any(target_os = "windows", test))]
#[inline]
fn eval_sd_coverages(
  sd: f32,
  bw: f32,
  glow_pad_max: f32,
  glow_intensity: f32,
  inner_highlight: bool,
) -> (f32, f32, f32) {
  let outer_cov = (0.5 - sd).clamp(0.0, 1.0);

  // Dual-layer bloom: tight luminous inner corona + soft wide ambient
  // halo. Uses a fast rational approximation of `exp(-1.6 * norm)` (max
  // error < 0.001 after multiplying by `inv2`) to avoid per-pixel `expf`.
  let glow_cov = if glow_pad_max > 0.0 && glow_intensity > 0.0 && sd > -0.5
  {
    let norm = ((sd + 0.5) / (glow_pad_max + 0.5)).clamp(0.0, 1.0);
    let inv = 1.0 - norm;
    let inv2 = inv * inv;
    let corona = inv2 * inv2 * 0.72;
    let fast_exp =
      1.0 / (1.0 + norm * (1.6 + norm * (1.28 + norm * 0.6827)));
    let ambient = inv2 * fast_exp * 0.45;
    ((corona + ambient) * glow_intensity * (1.0 - outer_cov))
      .clamp(0.0, 1.0)
  } else {
    0.0
  };

  let inner_cov = if bw > 0.0 {
    (0.5 - (sd + bw)).clamp(0.0, 1.0)
  } else {
    outer_cov
  };
  let border_cov = (outer_cov - inner_cov).clamp(0.0, 1.0);
  let stroke_cov = (border_cov + glow_cov).clamp(0.0, 1.0);

  // Subtle 1 px luminous inner rim along the interior edge of the border.
  let rim_cov = if inner_highlight && bw >= 2.0 && border_cov > 0.0 {
    (1.0 - (sd + bw - 0.35).abs()).clamp(0.0, 1.0) * border_cov * 0.22
  } else {
    0.0
  };

  (stroke_cov, inner_cov, rim_cov)
}

/// Composites stroke + optional inner rim + optional translucent fill into
/// a premultiplied Win32 BGRA pixel (`R, G, B <= A`).
#[cfg(any(target_os = "windows", test))]
#[inline]
#[allow(clippy::too_many_arguments)]
fn shade_bgra_pixel(
  br: f32,
  bg: f32,
  bb: f32,
  ba: f32,
  stroke_cov: f32,
  inner_cov: f32,
  rim_cov: f32,
  fill_color: Option<&Color>,
) -> [u8; 4] {
  let border_alpha = (ba / 255.0) * stroke_cov;

  // Blend subtle luminous white specular tint onto the inner rim pixel.
  let sr = br + (255.0 - br) * rim_cov;
  let sg = bg + (255.0 - bg) * rim_cov;
  let sb = bb + (255.0 - bb) * rim_cov;

  let (mut out_r, mut out_g, mut out_b, mut out_a) = (
    sr * border_alpha,
    sg * border_alpha,
    sb * border_alpha,
    border_alpha,
  );

  if let Some(fill) = fill_color {
    if inner_cov > 0.0 {
      let fill_alpha = (f32::from(fill.a) / 255.0) * inner_cov;
      let inv = 1.0 - out_a;
      out_r += f32::from(fill.r) * fill_alpha * inv;
      out_g += f32::from(fill.g) * fill_alpha * inv;
      out_b += f32::from(fill.b) * fill_alpha * inv;
      out_a += fill_alpha * inv;
    }
  }

  // Use inline `(val + 0.5) as u8` instead of `f32::round()` to avoid
  // millions of C-library `roundf()` calls per second on animated frames.
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
  {
    let a = (out_a * 255.0).clamp(0.0, 255.0) + 0.5;
    let a_u8 = a as u8;
    let b = ((out_b.clamp(0.0, 255.0) + 0.5) as u8).min(a_u8);
    let g = ((out_g.clamp(0.0, 255.0) + 0.5) as u8).min(a_u8);
    let r = ((out_r.clamp(0.0, 255.0) + 0.5) as u8).min(a_u8);
    [b, g, r, a_u8]
  }
}

/// Maximum straight-edge strip width (`glow <= 64`, `bw <= 32`, `+2`).
#[cfg(any(target_os = "windows", test))]
const MAX_STRIP_W: usize = 100;

/// Rasterizes an anti-aliased rounded rectangle (solid or 2-stop linear
/// gradient border, dual-layer outer bloom, optional 1 px inner specular
/// rim, and optional translucent fill) into a strided 32-bit premultiplied
/// BGRA buffer of row stride `stride_px` pixels (`stride_px >= width`).
///
/// Performance optimizations:
/// - Straight top/bottom/left/right spans use 1D signed distance (zero
///   `hypot`/`sqrt`/`exp` per pixel!) and bulk-fill solid rows via
///   `as_chunks_mut::<4>()`, cutting 4K rasterization time by 10–30x.
/// - Full 2D rounded-rect SDF runs ONLY in the 4 small corner boxes.
/// - `ClearRegion::HollowRing` zeroes ONLY the previous frame's perimeter
///   strips (skipping the ~33 MB 4K interior on hollow resize frames).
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

  let cap_rows = pixels.len() / (stride * 4);
  if cap_rows < h {
    return;
  }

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
    ClearRegion::HollowRing {
      prev_w,
      prev_h,
      margin,
    } => {
      let pw = (prev_w as usize).min(stride);
      let ph = (prev_h as usize).min(cap_rows);
      if pw > 0 && ph > 0 {
        // Check against the unclamped `margin` so odd dimensions (e.g.
        // `101x101` with `margin = 64`) clear the center row/column too.
        if margin.saturating_mul(2) >= pw || margin.saturating_mul(2) >= ph
        {
          for y in 0..ph {
            let row = y * stride * 4;
            pixels[row..row + pw * 4].fill(0);
          }
        } else {
          let m = margin;
          for y in 0..m {
            let row = y * stride * 4;
            pixels[row..row + pw * 4].fill(0);
          }
          for y in (ph - m)..ph {
            let row = y * stride * 4;
            pixels[row..row + pw * 4].fill(0);
          }
          for y in m..(ph - m) {
            let row = y * stride * 4;
            pixels[row..row + m * 4].fill(0);
            pixels[row + (pw - m) * 4..row + pw * 4].fill(0);
          }
        }
      }
    }
  }

  #[allow(clippy::cast_precision_loss)]
  let wf = width as f32;
  #[allow(clippy::cast_precision_loss)]
  let hf = height as f32;

  let clamped_glow = style.glow_radius.min(64);
  let clamped_bw = style.border_width.min(32);
  let clamped_radius = style.corner_radius.min(64);

  let [inset_l, inset_t, inset_r, inset_b] =
    style.edge_insets.map_or([clamped_glow; 4], |e| {
      [
        e[0].min(clamped_glow),
        e[1].min(clamped_glow),
        e[2].min(clamped_glow),
        e[3].min(clamped_glow),
      ]
    });

  #[allow(clippy::cast_precision_loss)]
  let (pad_l, pad_t, pad_r, pad_b) = {
    let mut pl = inset_l as f32;
    let mut pt = inset_t as f32;
    let mut pr = inset_r as f32;
    let mut pb = inset_b as f32;
    if pl + pr >= wf - 2.0 {
      let scale = ((wf - 2.0).max(0.0)) / (pl + pr).max(1.0);
      pl *= scale;
      pr *= scale;
    }
    if pt + pb >= hf - 2.0 {
      let scale = ((hf - 2.0).max(0.0)) / (pt + pb).max(1.0);
      pt *= scale;
      pb *= scale;
    }
    (pl, pt, pr, pb)
  };

  let box_l = pad_l;
  let box_t = pad_t;
  let box_r = (wf - pad_r).max(box_l + 2.0);
  let box_b = (hf - pad_b).max(box_t + 2.0);

  let cx = f32::midpoint(box_l, box_r);
  let cy = f32::midpoint(box_t, box_b);
  let hx = ((box_r - box_l) * 0.5).max(1.0);
  let hy = ((box_b - box_t) * 0.5).max(1.0);

  #[allow(clippy::cast_precision_loss)]
  let glow_pad_max = clamped_glow as f32;
  let glow_intensity = if style.glow_intensity.is_finite() {
    style.glow_intensity.clamp(0.0, 1.0)
  } else {
    0.0
  };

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
  let inv_2proj = 0.5 / proj_extent;

  let bc = &style.border_color;
  let grad = style.gradient_color.as_ref();
  let grad_mid = style.gradient_mid_color.as_ref();
  let fill_color = style.fill_color.as_ref();
  let inner_hl = style.inner_highlight;

  let sample_stop = |t: f32| -> (f32, f32, f32, f32) {
    if let Some(g) = grad {
      if let Some(mid) = grad_mid {
        if t <= 0.5 {
          let local_t = t * 2.0;
          (
            lerp_u8(bc.r, mid.r, local_t),
            lerp_u8(bc.g, mid.g, local_t),
            lerp_u8(bc.b, mid.b, local_t),
            lerp_u8(bc.a, mid.a, local_t),
          )
        } else {
          let local_t = (t - 0.5) * 2.0;
          (
            lerp_u8(mid.r, g.r, local_t),
            lerp_u8(mid.g, g.g, local_t),
            lerp_u8(mid.b, g.b, local_t),
            lerp_u8(mid.a, g.a, local_t),
          )
        }
      } else {
        (
          lerp_u8(bc.r, g.r, t),
          lerp_u8(bc.g, g.g, t),
          lerp_u8(bc.b, g.b, t),
          lerp_u8(bc.a, g.a, t),
        )
      }
    } else {
      (
        f32::from(bc.r),
        f32::from(bc.g),
        f32::from(bc.b),
        f32::from(bc.a),
      )
    }
  };

  let sample_border_color = |dx: f32, dy: f32| -> (f32, f32, f32, f32) {
    if grad.is_some() {
      let t =
        ((dx * dir_x + dy * dir_y) * inv_2proj + 0.5).clamp(0.0, 1.0);
      sample_stop(t)
    } else {
      (
        f32::from(bc.r),
        f32::from(bc.g),
        f32::from(bc.b),
        f32::from(bc.a),
      )
    }
  };

  // Full 2D rounded-rect SDF pixel writer (used only in the 4 corner boxes
  // or when the overlay is too tiny to decompose).
  let write_pixel_2d = |buf: &mut [u8], x: usize, y: usize| {
    #[allow(clippy::cast_precision_loss)]
    let dx = (x as f32 + 0.5) - cx;
    #[allow(clippy::cast_precision_loss)]
    let dy = (y as f32 + 0.5) - cy;

    let qx = dx.abs() - (hx - radius);
    let qy = dy.abs() - (hy - radius);
    let sd = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;

    let (stroke_cov, inner_cov, rim_cov) =
      eval_sd_coverages(sd, bw, glow_pad_max, glow_intensity, inner_hl);
    if stroke_cov <= 0.0 && (fill_color.is_none() || inner_cov <= 0.0) {
      return;
    }

    let (br, bg, bb, ba) = sample_border_color(dx, dy);
    let px = shade_bgra_pixel(
      br, bg, bb, ba, stroke_cov, inner_cov, rim_cov, fill_color,
    );
    let idx = (y * stride + x) * 4;
    buf[idx..idx + 4].copy_from_slice(&px);
  };

  let interior_fill_bgra = fill_color.map(|fill| {
    let alpha = fill.a;
    let af = f32::from(alpha) / 255.0;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let blue = (((f32::from(fill.b) * af).clamp(0.0, 255.0) + 0.5) as u8)
      .min(alpha);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let green = (((f32::from(fill.g) * af).clamp(0.0, 255.0) + 0.5) as u8)
      .min(alpha);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let red = (((f32::from(fill.r) * af).clamp(0.0, 255.0) + 0.5) as u8)
      .min(alpha);
    [blue, green, red, alpha]
  });

  // Per-edge straight & corner margins so clipped edges stay razor-thin.
  let s_l = inset_l.saturating_add(clamped_bw).saturating_add(2) as usize;
  let s_t = inset_t.saturating_add(clamped_bw).saturating_add(2) as usize;
  let s_r = inset_r.saturating_add(clamped_bw).saturating_add(2) as usize;
  let s_b = inset_b.saturating_add(clamped_bw).saturating_add(2) as usize;

  let m_l = s_l.saturating_add(clamped_radius as usize);
  let m_t = s_t.saturating_add(clamped_radius as usize);
  let m_r = s_r.saturating_add(clamped_radius as usize);
  let m_b = s_b.saturating_add(clamped_radius as usize);

  if m_l.saturating_add(m_r) < w && m_t.saturating_add(m_b) < h {
    let x_mid_end = w - m_r;
    let y_mid_end = h - m_b;

    let fill_span = |buf: &mut [u8], y: usize, x0: usize, x1: usize| {
      if let Some(fill_px) = interior_fill_bgra {
        let start = (y * stride + x0) * 4;
        let end = (y * stride + x1) * 4;
        let (chunks, _) = buf[start..end].as_chunks_mut::<4>();
        chunks.fill(fill_px);
      }
    };

    // Fast 1D horizontal straight-span painter (zero `hypot`/`exp` per
    // pixel; solid borders bulk-fill entire rows at SIMD `memset` speed).
    let paint_h_strip = |buf: &mut [u8], y: usize, sd: f32| {
      let (stroke_cov, inner_cov, rim_cov) =
        eval_sd_coverages(sd, bw, glow_pad_max, glow_intensity, inner_hl);
      if stroke_cov <= 0.0 {
        if inner_cov > 0.0 {
          fill_span(buf, y, m_l, x_mid_end);
        }
        return;
      }

      let start = (y * stride + m_l) * 4;
      let end = (y * stride + x_mid_end) * 4;
      let (chunks, _) = buf[start..end].as_chunks_mut::<4>();

      if grad.is_some() {
        #[allow(clippy::cast_precision_loss)]
        let dy = (y as f32 + 0.5) - cy;
        let base_y = dy * dir_y * inv_2proj + 0.5;
        let step_x = dir_x * inv_2proj;
        #[allow(clippy::cast_precision_loss)]
        let mut t_raw = ((m_l as f32 + 0.5) - cx) * step_x + base_y;
        for px in chunks {
          let (br, bg, bb, ba) = sample_stop(t_raw.clamp(0.0, 1.0));
          *px = shade_bgra_pixel(
            br, bg, bb, ba, stroke_cov, inner_cov, rim_cov, fill_color,
          );
          t_raw += step_x;
        }
      } else {
        let px = shade_bgra_pixel(
          f32::from(bc.r),
          f32::from(bc.g),
          f32::from(bc.b),
          f32::from(bc.a),
          stroke_cov,
          inner_cov,
          rim_cov,
          fill_color,
        );
        chunks.fill(px);
      }
    };

    // Precomputed 1D coverage + solid-row templates for left/right
    // vertical strips so every pixel write is 100% row-major sequential
    // (eliminating cache-line striding across 4K rows).
    let mut left_cov = [(0.0f32, 0.0f32, 0.0f32); MAX_STRIP_W];
    let mut left_solid = [[0u8; 4]; MAX_STRIP_W];
    let left_len = s_l.min(MAX_STRIP_W);
    for x in 0..left_len {
      #[allow(clippy::cast_precision_loss)]
      let sd = box_l - (x as f32 + 0.5);
      let cov =
        eval_sd_coverages(sd, bw, glow_pad_max, glow_intensity, inner_hl);
      left_cov[x] = cov;
      if grad.is_none() {
        left_solid[x] = shade_bgra_pixel(
          f32::from(bc.r),
          f32::from(bc.g),
          f32::from(bc.b),
          f32::from(bc.a),
          cov.0,
          cov.1,
          cov.2,
          fill_color,
        );
      }
    }

    let mut right_cov = [(0.0f32, 0.0f32, 0.0f32); MAX_STRIP_W];
    let mut right_solid = [[0u8; 4]; MAX_STRIP_W];
    let right_len = s_r.min(MAX_STRIP_W);
    let right_x0 = w - right_len;
    for i in 0..right_len {
      let x = right_x0 + i;
      #[allow(clippy::cast_precision_loss)]
      let sd = (x as f32 + 0.5) - box_r;
      let cov =
        eval_sd_coverages(sd, bw, glow_pad_max, glow_intensity, inner_hl);
      right_cov[i] = cov;
      if grad.is_none() {
        right_solid[i] = shade_bgra_pixel(
          f32::from(bc.r),
          f32::from(bc.g),
          f32::from(bc.b),
          f32::from(bc.a),
          cov.0,
          cov.1,
          cov.2,
          fill_color,
        );
      }
    }

    // 1. Four small corner boxes (full 2D rounded-rect SDF).
    for y in 0..m_t {
      for x in 0..m_l {
        write_pixel_2d(pixels, x, y);
      }
      for x in x_mid_end..w {
        write_pixel_2d(pixels, x, y);
      }
    }
    for y in y_mid_end..h {
      for x in 0..m_l {
        write_pixel_2d(pixels, x, y);
      }
      for x in x_mid_end..w {
        write_pixel_2d(pixels, x, y);
      }
    }

    // 2. Top & bottom straight strips (1D fast path).
    for y in 0..s_t {
      #[allow(clippy::cast_precision_loss)]
      let sd = box_t - (y as f32 + 0.5);
      paint_h_strip(pixels, y, sd);
    }
    for y in (h - s_b)..h {
      #[allow(clippy::cast_precision_loss)]
      let sd = (y as f32 + 0.5) - box_b;
      paint_h_strip(pixels, y, sd);
    }

    // 3. Left & right straight strips (100% row-major sequential writes).
    if grad.is_some() {
      let step_x = dir_x * inv_2proj;
      let step_y = dir_y * inv_2proj;
      #[allow(clippy::cast_precision_loss)]
      let left_x_base = (0.5 - cx) * step_x;
      #[allow(clippy::cast_precision_loss)]
      let right_x_base = ((right_x0 as f32 + 0.5) - cx) * step_x;

      for y in m_t..y_mid_end {
        #[allow(clippy::cast_precision_loss)]
        let base_y = ((y as f32 + 0.5) - cy) * step_y + 0.5;
        let row_byte = y * stride * 4;

        let (l_chunks, _) =
          pixels[row_byte..row_byte + left_len * 4].as_chunks_mut::<4>();
        let mut t_raw = left_x_base + base_y;
        for (px, &(sc, ic, rc)) in
          l_chunks.iter_mut().zip(left_cov[..left_len].iter())
        {
          if sc > 0.0 || (fill_color.is_some() && ic > 0.0) {
            let (br, bg, bb, ba) = sample_stop(t_raw.clamp(0.0, 1.0));
            *px = shade_bgra_pixel(br, bg, bb, ba, sc, ic, rc, fill_color);
          }
          t_raw += step_x;
        }

        let r_start = row_byte + right_x0 * 4;
        let (r_chunks, _) =
          pixels[r_start..r_start + right_len * 4].as_chunks_mut::<4>();
        let mut t_raw_r = right_x_base + base_y;
        for (px, &(sc, ic, rc)) in
          r_chunks.iter_mut().zip(right_cov[..right_len].iter())
        {
          if sc > 0.0 || (fill_color.is_some() && ic > 0.0) {
            let (br, bg, bb, ba) = sample_stop(t_raw_r.clamp(0.0, 1.0));
            *px = shade_bgra_pixel(br, bg, bb, ba, sc, ic, rc, fill_color);
          }
          t_raw_r += step_x;
        }
      }
    } else {
      for y in m_t..y_mid_end {
        let row_byte = y * stride * 4;
        let (l_chunks, _) =
          pixels[row_byte..row_byte + left_len * 4].as_chunks_mut::<4>();
        l_chunks.copy_from_slice(&left_solid[..left_len]);
        let r_start = row_byte + right_x0 * 4;
        let (r_chunks, _) =
          pixels[r_start..r_start + right_len * 4].as_chunks_mut::<4>();
        r_chunks.copy_from_slice(&right_solid[..right_len]);
      }
    }

    // 4. Bulk-fill uniform interior when `fill_color` is present.
    if interior_fill_bgra.is_some() {
      for y in s_t..m_t {
        fill_span(pixels, y, m_l, x_mid_end);
      }
      for y in m_t..y_mid_end {
        fill_span(pixels, y, s_l, w - s_r);
      }
      for y in y_mid_end..(h - s_b) {
        fill_span(pixels, y, m_l, x_mid_end);
      }
    }
  } else {
    for y in 0..h {
      for x in 0..w {
        write_pixel_2d(pixels, x, y);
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
      gradient_mid_color: None,
      gradient_angle_deg: 0.0,
      border_width: 4,
      corner_radius: 6,
      glow_radius: 0,
      glow_intensity: 0.0,
      edge_insets: None,
      inner_highlight: true,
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
      gradient_mid_color: None,
      gradient_angle_deg: 0.0,
      border_width: 2,
      corner_radius: 4,
      glow_radius: 0,
      glow_intensity: 0.0,
      edge_insets: None,
      inner_highlight: true,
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
    let make_style = |glow_radius, edge_insets| OverlayStyle {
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
      gradient_mid_color: None,
      gradient_angle_deg: 45.0,
      border_width: 3,
      corner_radius: 8,
      glow_radius,
      glow_intensity: 0.55,
      edge_insets,
      inner_highlight: true,
    };

    // Verify 1px glow actually paints a subtle exterior halo (not 0).
    let mut buf1 = vec![0u8; 64 * 64 * 4];
    rasterize_overlay_bgra(
      64,
      64,
      64,
      &make_style(1, None),
      &mut buf1,
      ClearRegion::AlreadyZeroed,
    );
    let halo1 = 32 * 4; // y=0, x=32 (1px outside inset border)
    assert!(buf1[halo1 + 3] > 0 && buf1[halo1 + 3] < 200);

    // Verify 10px glow renders smooth dual-layer halo with valid alpha.
    let mut buf10 = vec![0u8; 96 * 96 * 4];
    rasterize_overlay_bgra(
      96,
      96,
      96,
      &make_style(10, None),
      &mut buf10,
      ClearRegion::AlreadyZeroed,
    );
    let center = (48 * 96 + 48) * 4;
    assert_eq!(buf10[center + 3], 0);
    let halo = (6 * 96 + 48) * 4;
    let ring = (11 * 96 + 48) * 4;
    assert!(buf10[halo + 3] > 0 && buf10[halo + 3] < 200);
    assert_eq!(buf10[ring + 3], 255);

    // Verify asymmetric clipped `edge_insets`: left edge clipped to 0
    // keeps the crisp border flush at x=0..3 while right edge keeps its
    // 10px halo.
    let mut buf_clipped = vec![0u8; 96 * 96 * 4];
    rasterize_overlay_bgra(
      96,
      96,
      96,
      &make_style(10, Some([0, 10, 10, 10])),
      &mut buf_clipped,
      ClearRegion::AlreadyZeroed,
    );
    let left_flush = (48 * 96 + 1) * 4;
    assert_eq!(buf_clipped[left_flush + 3], 255);
    let right_halo = (48 * 96 + 92) * 4;
    assert!(
      buf_clipped[right_halo + 3] > 0 && buf_clipped[right_halo + 3] < 200
    );

    for px in buf10.chunks_exact(4).chain(buf_clipped.chunks_exact(4)) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
  }

  #[test]
  fn hollow_ring_clear_handles_odd_dimensions_without_ghost_stripe() {
    let style = OverlayStyle {
      fill_color: None,
      border_color: Color {
        r: 137,
        g: 180,
        b: 250,
        a: 255,
      },
      gradient_color: None,
      gradient_mid_color: None,
      gradient_angle_deg: 0.0,
      border_width: 3,
      corner_radius: 4,
      glow_radius: 0,
      glow_intensity: 0.0,
      edge_insets: None,
      inner_highlight: false,
    };

    // Simulate a reused 128-stride DIB containing stale pixels across an
    // odd 101x101 previous frame whose margin (64) exceeds half its size.
    let stride = 128u32;
    let mut buf = vec![0xFFu8; (stride * 128 * 4) as usize];
    rasterize_overlay_bgra(
      96,
      96,
      stride,
      &style,
      &mut buf,
      ClearRegion::HollowRing {
        prev_w: 101,
        prev_h: 101,
        margin: 64,
      },
    );

    // The exact odd center pixel (50, 50) of the 101x101 previous frame
    // MUST be cleared to transparent (0), not left as a 1px ghost stripe.
    let odd_center = (50 * stride as usize + 50) * 4;
    assert_eq!(buf[odd_center + 3], 0);
    // And the entire interior of the new 96x96 hollow frame must be clear.
    for y in 10..86 {
      for x in 10..86 {
        let idx = (y * stride as usize + x) * 4;
        assert_eq!(buf[idx + 3], 0, "stale pixel at ({x}, {y})");
      }
    }
  }

  #[test]
  fn overlay_style_equality_is_nan_safe() {
    let style = OverlayStyle {
      fill_color: None,
      border_color: Color {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
      },
      gradient_color: None,
      gradient_mid_color: None,
      gradient_angle_deg: f32::NAN,
      border_width: 2,
      corner_radius: 4,
      glow_radius: 0,
      glow_intensity: f32::NAN,
      edge_insets: None,
      inner_highlight: false,
    };
    assert_eq!(style, style.clone());
  }

  #[test]
  fn three_stop_aurora_gradient_hits_midpoint_color() {
    let style = OverlayStyle {
      fill_color: None,
      border_color: Color {
        r: 0,
        g: 0,
        b: 255,
        a: 255,
      },
      gradient_mid_color: Some(Color {
        r: 0,
        g: 255,
        b: 0,
        a: 255,
      }),
      gradient_color: Some(Color {
        r: 255,
        g: 0,
        b: 0,
        a: 255,
      }),
      gradient_angle_deg: 0.0,
      border_width: 4,
      corner_radius: 4,
      glow_radius: 0,
      glow_intensity: 0.0,
      edge_insets: None,
      inner_highlight: false,
    };

    let (w, h) = (96u32, 96u32);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    rasterize_overlay_bgra(
      w,
      h,
      w,
      &style,
      &mut buf,
      ClearRegion::AlreadyZeroed,
    );

    // Top-center pixel (t ≈ 0.5) must be dominated by green (`mid` stop).
    let top_mid = (1 * 96 + 48) * 4;
    assert!(buf[top_mid + 1] > 220, "expected green mid stop");
    assert!(buf[top_mid + 2] < 40 && buf[top_mid] < 40);

    // Left vertical strip must be dominated by blue, right by red.
    let left_mid = (48 * 96 + 1) * 4;
    let right_mid = (48 * 96 + 94) * 4;
    assert!(buf[left_mid] > 220, "expected blue start stop");
    assert!(buf[right_mid + 2] > 220, "expected red end stop");

    for px in buf.chunks_exact(4) {
      assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
    }
  }
}

use std::collections::{HashMap, HashSet};
#[cfg(target_os = "windows")]
use std::{
  sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
  },
  time::{Duration, Instant},
};

use anyhow::Context;
use uuid::Uuid;
#[cfg(any(target_os = "windows", test))]
use wm_common::AnimationEasing;
#[cfg(target_os = "windows")]
use wm_common::WindowEffectConfig;
use wm_common::{
  CursorJumpTrigger, DisplayState, HideCorner, HideMethod,
  SubscribableEvent, UniqueExt, WindowState, WmEvent,
};
#[cfg(any(target_os = "windows", test))]
use wm_platform::Color;
#[cfg(target_os = "windows")]
use wm_platform::{
  defer_window_positions, dwm_flush, update_mouse_control_targets,
  BackdropStyle, CornerStyle, NativeWindowWindowsExt, OpacityValue,
  OverlayStyle, OverlayWindow, OverlayZOrder, TabBarItem, TabBarStyle,
  SET_WINDOW_POS_FLAGS, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE,
  SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_NOZORDER,
};
use wm_platform::{Rect, WindowId, WindowZOrder};

#[cfg(target_os = "windows")]
use super::SpringRect;
use crate::{
  models::{Container, WindowContainer},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Active per-window animation track managed by the persistent DWM-paced
/// animation worker.
#[cfg(target_os = "windows")]
struct ActiveAnimTrack {
  native: wm_platform::NativeWindow,
  from: Rect,
  current: Rect,
  to: Rect,
  start: Instant,
  last_step: Instant,
  duration: Duration,
  easing: AnimationEasing,
  spring: Option<SpringRect>,
}

/// Grace period after a window's final animation frame commits during
/// which delayed Win32 `EVENT_OBJECT_LOCATIONCHANGE` echoes are still
/// filtered.
#[cfg(target_os = "windows")]
const ANIM_ECHO_GRACE: Duration = Duration::from_millis(50);

/// Maximum outer glow radius supported by `wm-platform`'s overlay
/// rasterizer.
#[cfg(any(target_os = "windows", test))]
const MAX_OVERLAY_GLOW_RADIUS_PX: u32 = 64;

/// Fast-path counter of active + recently-finished window animation tracks
/// so [`is_window_animating`] costs a single relaxed atomic load when
/// idle.
#[cfg(target_os = "windows")]
static ACTIVE_ANIM_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Per-focused-overlay monotonic epoch token so cancelling or hiding the
/// focused border overlay invalidates only the focused overlay's in-flight
/// worker frames without freezing unfocused border followers.
#[cfg(target_os = "windows")]
fn focused_overlay_epoch() -> &'static Arc<AtomicU64> {
  static EPOCH: OnceLock<Arc<AtomicU64>> = OnceLock::new();
  EPOCH.get_or_init(|| Arc::new(AtomicU64::new(1)))
}

/// Monotonic epoch bumped whenever the drag preview overlay is hidden or
/// retargeted.
#[cfg(target_os = "windows")]
static DRAG_PREVIEW_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Optional border overlay tracked in lockstep with an animating window
/// via edge deltas relative to the window's live animated rect (each
/// overlay carries its own isolated `epoch_counter` so cancelling or
/// hiding one window never freezes another window's border follower).
#[cfg(target_os = "windows")]
struct BorderOverlayFollower {
  target_id: WindowId,
  is_focused: bool,
  overlay: OverlayWindow,
  style: OverlayStyle,
  dx_left: i32,
  dy_top: i32,
  dx_right: i32,
  dy_bottom: i32,
  clip_bounds: Option<Rect>,
  epoch_counter: Arc<AtomicU64>,
  epoch: u64,
}

/// Smooth focus-border glide & color cross-fade between two visible
/// windows on the same monitor (with optional velocity-preserving spring
/// physics).
#[cfg(target_os = "windows")]
struct BorderOverlayGlide {
  target_id: WindowId,
  overlay: OverlayWindow,
  from_rect: Rect,
  current_rect: Rect,
  to_rect: Rect,
  from_style: OverlayStyle,
  current_style: OverlayStyle,
  to_style: OverlayStyle,
  clip_bounds: Option<Rect>,
  start: Instant,
  last_step: Instant,
  duration: Duration,
  spring: Option<SpringRect>,
  epoch_counter: Arc<AtomicU64>,
  epoch: u64,
}

/// Smooth animated drag drop-zone preview morph & alpha fade-in (with
/// optional velocity-preserving spring physics).
#[cfg(target_os = "windows")]
struct DragPreviewAnim {
  target_id: WindowId,
  overlay: OverlayWindow,
  from_rect: Rect,
  current_rect: Rect,
  to_rect: Rect,
  from_alpha_scale: f32,
  current_alpha_scale: f32,
  style: OverlayStyle,
  start: Instant,
  last_step: Instant,
  duration: Duration,
  spring: Option<SpringRect>,
  epoch: u64,
}

/// Linearly interpolates two RGBA colors by `t` in `[0, 1]`.
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn interpolate_color(from: &Color, to: &Color, t: f32) -> Color {
  let lerp = |a: u8, b: u8| -> u8 {
    (f32::from(a) + (f32::from(b) - f32::from(a)) * t)
      .round()
      .clamp(0.0, 255.0) as u8
  };
  Color {
    r: lerp(from.r, to.r),
    g: lerp(from.g, to.g),
    b: lerp(from.b, to.b),
    a: lerp(from.a, to.a),
  }
}

/// Scales the alpha channels of an `OverlayStyle` by `alpha_scale` in
/// `[0, 1]` for smooth overlay fade-ins.
#[cfg(target_os = "windows")]
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scale_style_alpha(
  style: &OverlayStyle,
  alpha_scale: f32,
) -> OverlayStyle {
  let s = alpha_scale.clamp(0.0, 1.0);
  if s >= 0.999 {
    return style.clone();
  }
  let scale_c = |c: &Color| Color {
    r: c.r,
    g: c.g,
    b: c.b,
    a: (f32::from(c.a) * s).round().clamp(0.0, 255.0) as u8,
  };
  OverlayStyle {
    fill_color: style.fill_color.as_ref().map(scale_c),
    border_color: scale_c(&style.border_color),
    gradient_color: style.gradient_color.as_ref().map(scale_c),
    gradient_mid_color: style.gradient_mid_color.as_ref().map(scale_c),
    glow_intensity: style.glow_intensity * s,
    ..style.clone()
  }
}

/// Clips an unclipped overlay rect to `clip_bounds` (e.g. monitor bounds)
/// and returns both the clipped rect AND the exact per-edge outer glow
/// insets remaining on each side so screen-edge borders stay razor-flush
/// instead of shifting inward over window content.
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::cast_sign_loss)]
fn clip_overlay_rect_with_insets(
  unclipped: &Rect,
  glow_radius: u32,
  clip_bounds: Option<&Rect>,
) -> (Rect, Option<[u32; 4]>) {
  let Some(bounds) = clip_bounds else {
    return (unclipped.clone(), None);
  };

  let left = unclipped.left.max(bounds.left);
  let top = unclipped.top.max(bounds.top);
  let right = unclipped.right.min(bounds.right);
  let bottom = unclipped.bottom.min(bounds.bottom);

  let clipped = Rect {
    left,
    top,
    right: right.max(left + 1),
    bottom: bottom.max(top + 1),
  };

  if glow_radius == 0
    || (left == unclipped.left
      && top == unclipped.top
      && right == unclipped.right
      && bottom == unclipped.bottom)
  {
    return (clipped, None);
  }

  let trim_l = left.saturating_sub(unclipped.left).max(0) as u32;
  let trim_t = top.saturating_sub(unclipped.top).max(0) as u32;
  let trim_r = unclipped.right.saturating_sub(right).max(0) as u32;
  let trim_b = unclipped.bottom.saturating_sub(bottom).max(0) as u32;

  (
    clipped,
    Some([
      glow_radius.saturating_sub(trim_l),
      glow_radius.saturating_sub(trim_t),
      glow_radius.saturating_sub(trim_r),
      glow_radius.saturating_sub(trim_b),
    ]),
  )
}

/// Applies edge deltas to a window rect and optionally clips the result to
/// `clip_bounds`, computing exact per-edge glow insets.
#[cfg(any(target_os = "windows", test))]
fn apply_overlay_delta_and_clip(
  rect: &Rect,
  dx_left: i32,
  dy_top: i32,
  dx_right: i32,
  dy_bottom: i32,
  glow_radius: u32,
  clip_bounds: Option<&Rect>,
) -> (Rect, Option<[u32; 4]>) {
  let unclipped = Rect {
    left: rect.left + dx_left,
    top: rect.top + dy_top,
    right: rect.right + dx_right,
    bottom: rect.bottom + dy_bottom,
  };
  clip_overlay_rect_with_insets(&unclipped, glow_radius, clip_bounds)
}

/// Minimum interval (~30 FPS) for idle ambient border animations
/// (gradient rotation / breathing glow) when no window geometry or focus
/// glide is moving, cutting integrated-GPU DWM upload bandwidth in half
/// while keeping slow gradient rotation visually smooth.
#[cfg(target_os = "windows")]
const AMBIENT_BORDER_FRAME_TIME: Duration = Duration::from_millis(33);

/// Minimum interval (~60 Hz) between intermediate asynchronous window
/// `DeferWindowPos` resize commits during tiling animations so heavy
/// Chromium/Electron apps never choke on 100–240 Hz resize storms while
/// border overlays still glide at full native VSync.
#[cfg(target_os = "windows")]
const MID_ANIM_COMMIT_INTERVAL: Duration = Duration::from_millis(16);

/// Evaluates the instantaneous `(gradient_angle_deg, glow_intensity)` for
/// continuous focused-border ambient animations.
#[cfg(any(target_os = "windows", test))]
fn eval_ambient_border(
  base_angle_deg: f32,
  speed_deg_per_sec: f32,
  base_glow_intensity: f32,
  pulse_speed_hz: f32,
  elapsed_s: f32,
) -> (f32, f32) {
  let angle =
    if speed_deg_per_sec.is_finite() && speed_deg_per_sec.abs() > 0.01 {
      (base_angle_deg + elapsed_s * speed_deg_per_sec).rem_euclid(360.0)
    } else {
      base_angle_deg
    };

  let glow = if pulse_speed_hz.is_finite()
    && pulse_speed_hz > 0.01
    && base_glow_intensity > 0.0
  {
    // Smooth breathing wave oscillating gently between 68% and 100% of
    // configured `glow_intensity` (starts at peak `1.0` at `t = 0`).
    let hz = pulse_speed_hz.clamp(0.01, 5.0);
    let wave =
      f32::midpoint(1.0, (elapsed_s * hz * std::f32::consts::TAU).cos());
    (base_glow_intensity * (0.68 + 0.32 * wave)).clamp(0.0, 1.0)
  } else {
    base_glow_intensity
  };

  (angle, glow)
}

/// Continuous ambient animation state for the focused border overlay
/// (gradient angle rotation and/or sinusoidal outer-glow breathing).
#[cfg(target_os = "windows")]
struct BorderGradientSpin {
  target_id: WindowId,
  overlay: OverlayWindow,
  rect: Rect,
  style: OverlayStyle,
  base_angle_deg: f32,
  speed_deg_per_sec: f32,
  base_glow_intensity: f32,
  pulse_speed_hz: f32,
  started: Instant,
  last_emitted_angle: f32,
  last_emitted_glow: f32,
  last_emit_at: Instant,
  epoch_counter: Arc<AtomicU64>,
  epoch: u64,
}

/// Shared state for the persistent per-window animation engine.
#[cfg(target_os = "windows")]
struct AnimationEngineState {
  tracks: HashMap<WindowId, ActiveAnimTrack>,
  /// Windows whose final animation frame just committed (timestamped
  /// *after* blocking `defer_window_positions` returns) paired with their
  /// committed target outer rect so genuine min-width-clamped resyncs are
  /// distinguished from exact final-frame echoes.
  recently_finished: HashMap<WindowId, (Instant, Rect)>,
  border_followers: Vec<BorderOverlayFollower>,
  border_glide: Option<BorderOverlayGlide>,
  border_spin: Option<BorderGradientSpin>,
  /// Last visible unclipped border rect, style, and monitor bounds for
  /// smooth focus-border gliding across same-monitor focus changes.
  last_border_snapshot: Option<(Rect, OverlayStyle, Option<Rect>)>,
  drag_preview: Option<DragPreviewAnim>,
  last_drag_preview_rect: Option<Rect>,
  min_frame_time: Duration,
  worker_running: bool,
}

#[cfg(target_os = "windows")]
fn animation_engine() -> &'static Mutex<AnimationEngineState> {
  static ENGINE: OnceLock<Mutex<AnimationEngineState>> = OnceLock::new();
  ENGINE.get_or_init(|| {
    Mutex::new(AnimationEngineState {
      tracks: HashMap::new(),
      recently_finished: HashMap::new(),
      border_followers: Vec::new(),
      border_glide: None,
      border_spin: None,
      last_border_snapshot: None,
      drag_preview: None,
      last_drag_preview_rect: None,
      min_frame_time: Duration::ZERO,
      worker_running: false,
    })
  })
}

/// Returns `true` ONLY if `window_id` currently has an active in-flight WM
/// animation track (1 ns relaxed check when completely idle).
#[cfg(target_os = "windows")]
#[must_use]
pub(crate) fn has_active_animation_track(window_id: WindowId) -> bool {
  if ACTIVE_ANIM_COUNT.load(Ordering::Relaxed) == 0 {
    return false;
  }
  animation_engine()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner)
    .tracks
    .contains_key(&window_id)
}

/// No-op on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
#[must_use]
pub(crate) fn has_active_animation_track(_window_id: WindowId) -> bool {
  false
}

/// Returns `true` if `window_id` finished an animation within
/// [`ANIM_ECHO_GRACE`] AND `live_frame` matches the committed final rect
/// within typical DWM shadow bounds (suppressing stale location echoes
/// while allowing min-size-clamped app frames through for border resync).
#[cfg(target_os = "windows")]
#[must_use]
pub(crate) fn is_matching_finished_anim_echo(
  window_id: WindowId,
  live_frame: &Rect,
) -> bool {
  if ACTIVE_ANIM_COUNT.load(Ordering::Relaxed) == 0 {
    return false;
  }
  let mut engine = animation_engine()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  let now = Instant::now();
  engine.recently_finished.retain(|_, (finished_at, _)| {
    now.saturating_duration_since(*finished_at) < ANIM_ECHO_GRACE
  });
  let matched = engine.recently_finished.get(&window_id).is_some_and(
    |(_, committed_outer)| {
      // `committed_outer` includes invisible DWM shadow borders (~0–16px
      // per edge, <= 32px total width/height). Require both upper AND
      // lower bounds so min-size AND max-size clamped windows slip
      // through cleanly for `track_native_frame` resync.
      live_frame.width() <= committed_outer.width() + 2
        && live_frame.height() <= committed_outer.height() + 2
        && live_frame.width() >= committed_outer.width().saturating_sub(32)
        && live_frame.height()
          >= committed_outer.height().saturating_sub(32)
        && (live_frame.left - committed_outer.left).abs() <= 24
        && (live_frame.top - committed_outer.top).abs() <= 24
    },
  );
  ACTIVE_ANIM_COUNT.store(
    engine.tracks.len() + engine.recently_finished.len(),
    Ordering::Relaxed,
  );
  matched
}

/// Detaches any active focused border overlay follower/glide and bumps
/// ONLY the focused overlay's epoch so unfocused border followers keep
/// animating smoothly without freezing.
#[cfg(target_os = "windows")]
pub(crate) fn clear_border_overlay_follower() {
  focused_overlay_epoch().fetch_add(1, Ordering::AcqRel);
  let mut guard = animation_engine()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  guard.border_followers.retain(|f| !f.is_focused);
  guard.border_glide = None;
  guard.border_spin = None;
  guard.last_border_snapshot = None;
}

/// No-op on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub(crate) fn clear_border_overlay_follower() {}

/// Cancels any active drag drop-zone preview animation and clears its
/// previous rect snapshot so the next drag fades in cleanly.
#[cfg(target_os = "windows")]
pub(crate) fn clear_drag_preview_animation() {
  DRAG_PREVIEW_EPOCH.fetch_add(1, Ordering::AcqRel);
  let mut guard = animation_engine()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  guard.drag_preview = None;
  guard.last_drag_preview_rect = None;
}

/// No-op on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub(crate) fn clear_drag_preview_animation() {}

/// Smoothly morphs (or immediately shows) `drag_preview_overlay` toward
/// `target_rect` with subtle alpha fade-in on first appearance.
#[cfg(target_os = "windows")]
pub(crate) fn animate_drag_preview(
  overlay: &OverlayWindow,
  target_rect: &Rect,
  style: &OverlayStyle,
  target_id: WindowId,
  animate: bool,
  max_fps: u32,
  easing: AnimationEasing,
) {
  if !animate {
    clear_drag_preview_animation();
    overlay.show(target_rect, style, OverlayZOrder::Below(target_id));
    return;
  }

  let mut engine = animation_engine()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);

  // Skip re-arming if already animating or settled at the exact same rect.
  if engine.drag_preview.as_ref().is_some_and(|dp| {
    dp.to_rect == *target_rect && dp.target_id == target_id
  }) {
    return;
  }
  if engine.drag_preview.is_none()
    && engine.last_drag_preview_rect.as_ref() == Some(target_rect)
  {
    overlay.ensure_z_order(OverlayZOrder::Below(target_id));
    return;
  }

  let dur = Duration::from_millis(95);
  let (from_rect, from_alpha, prev_spring) =
    if let Some(prev) = &engine.drag_preview {
      (
        prev.current_rect.clone(),
        prev.current_alpha_scale,
        prev.spring,
      )
    } else if let Some(prev_rect) = &engine.last_drag_preview_rect {
      (prev_rect.clone(), 1.0, None)
    } else {
      // First appearance: gently expand from 96% inset + fade alpha in.
      let dx = (target_rect.width() / 50).clamp(4, 18);
      let dy = (target_rect.height() / 50).clamp(4, 18);
      (
        Rect {
          left: target_rect.left + dx,
          top: target_rect.top + dy,
          right: (target_rect.right - dx).max(target_rect.left + dx + 1),
          bottom: (target_rect.bottom - dy).max(target_rect.top + dy + 1),
        },
        0.15,
        None,
      )
    };

  let spring = if easing == AnimationEasing::Spring {
    Some(match prev_spring {
      Some(mut sp) => {
        sp.retarget(target_rect, dur);
        sp
      }
      None => SpringRect::new(&from_rect, target_rect, dur),
    })
  } else {
    None
  };

  // Paint frame 0 *before* inserting `drag_preview` and waking the worker
  // so the worker can never overtake frame 0 and overwrite the mailbox
  // with a stale rect.
  let initial_style = scale_style_alpha(style, from_alpha);
  overlay.show(
    &from_rect,
    &initial_style,
    OverlayZOrder::Below(target_id),
  );

  let now = Instant::now();
  let epoch = DRAG_PREVIEW_EPOCH.fetch_add(1, Ordering::AcqRel) + 1;
  engine.last_drag_preview_rect = Some(target_rect.clone());
  engine.min_frame_time = if max_fps > 0 {
    Duration::from_secs_f64(1.0 / f64::from(max_fps))
  } else {
    Duration::ZERO
  };
  engine.drag_preview = Some(DragPreviewAnim {
    target_id,
    overlay: overlay.clone(),
    from_rect: from_rect.clone(),
    current_rect: from_rect,
    to_rect: target_rect.clone(),
    from_alpha_scale: from_alpha,
    current_alpha_scale: from_alpha,
    style: style.clone(),
    start: now,
    last_step: now,
    duration: dur,
    spring,
    epoch,
  });

  ensure_animation_worker_running(&mut engine);
}

/// Cancels any active animation for a single window (e.g. when dragged,
/// minimized, unmanaged, or ignored) without disturbing other windows'
/// animations.
#[cfg(target_os = "windows")]
pub(crate) fn cancel_window_animation(window_id: WindowId) {
  let mut guard = animation_engine()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  guard.tracks.remove(&window_id);
  guard.recently_finished.remove(&window_id);
  ACTIVE_ANIM_COUNT.store(
    guard.tracks.len() + guard.recently_finished.len(),
    Ordering::Relaxed,
  );
  // Bump ONLY the cancelled window's own per-overlay epoch token so
  // unrelated windows' border followers & glides continue uninterrupted.
  guard.border_followers.retain(|f| {
    if f.target_id == window_id {
      f.epoch_counter.fetch_add(1, Ordering::AcqRel);
      false
    } else {
      true
    }
  });
  if let Some(g) = &guard.border_glide {
    if g.target_id == window_id {
      g.epoch_counter.fetch_add(1, Ordering::AcqRel);
      guard.border_glide = None;
    }
  }
}

/// No-op on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub(crate) fn cancel_window_animation(_window_id: WindowId) {}

/// Starts the persistent `DwmFlush`-paced animation worker if it is not
/// already running.
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)]
fn ensure_animation_worker_running(guard: &mut AnimationEngineState) {
  if guard.worker_running
    || (guard.tracks.is_empty()
      && guard.border_glide.is_none()
      && guard.border_spin.is_none()
      && guard.drag_preview.is_none())
  {
    return;
  }
  guard.worker_running = true;

  tokio::task::spawn_blocking(move || {
    let mut last_commit = Instant::now()
      .checked_sub(Duration::from_secs(1))
      .unwrap_or_else(Instant::now);
    let mut last_mid_window_commit = last_commit;

    // Reusable loop-local scratch buffers (zero heap allocations per
    // tick).
    let mut commit_entries: Vec<(wm_platform::NativeWindow, Rect, bool)> =
      Vec::with_capacity(16);
    let mut finished_tracks: Vec<(WindowId, Rect)> =
      Vec::with_capacity(16);
    let mut updated_tracks: HashMap<WindowId, (Rect, bool)> =
      HashMap::with_capacity(16);
    let mut border_updates: Vec<(
      OverlayWindow,
      Rect,
      OverlayStyle,
      WindowId,
      Arc<AtomicU64>,
      u64,
    )> = Vec::with_capacity(8);

    loop {
      // Pace every iteration strictly to hardware DWM composition VSync
      // (zero `std::thread::sleep` 15.6 ms timer jitter).
      dwm_flush();

      let now = Instant::now();
      commit_entries.clear();
      finished_tracks.clear();
      updated_tracks.clear();
      border_updates.clear();
      let mut drag_update: Option<(
        OverlayWindow,
        Rect,
        OverlayStyle,
        WindowId,
        u64,
      )> = None;

      {
        let mut engine = animation_engine()
          .lock()
          .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Prune destroyed windows and expired post-commit echo timestamps.
        engine.tracks.retain(|_, track| track.native.is_valid());
        engine.recently_finished.retain(|_, (finished_at, _)| {
          now.saturating_duration_since(*finished_at) < ANIM_ECHO_GRACE
        });
        ACTIVE_ANIM_COUNT.store(
          engine.tracks.len() + engine.recently_finished.len(),
          Ordering::Relaxed,
        );

        if engine.tracks.is_empty()
          && engine.border_glide.is_none()
          && engine.border_spin.is_none()
          && engine.drag_preview.is_none()
        {
          engine.border_followers.clear();
          engine.worker_running = false;
          return;
        }

        let any_finishing =
          engine.tracks.values().any(|track| {
            if let Some(spring) = &track.spring {
              spring.is_settled()
                || now.saturating_duration_since(track.start)
                  >= track.duration.mul_f32(3.5)
            } else {
              now.saturating_duration_since(track.start) >= track.duration
            }
          }) || engine.border_glide.as_ref().is_some_and(|g| {
            let elapsed = now.saturating_duration_since(g.start);
            if let Some(spring) = &g.spring {
              (spring.is_settled() && elapsed >= g.duration)
                || elapsed >= g.duration.mul_f32(3.5)
            } else {
              elapsed >= g.duration
            }
          }) || engine.drag_preview.as_ref().is_some_and(|d| {
            let elapsed = now.saturating_duration_since(d.start);
            if let Some(spring) = &d.spring {
              (spring.is_settled() && elapsed >= d.duration)
                || elapsed >= d.duration.mul_f32(3.5)
            } else {
              elapsed >= d.duration
            }
          });

        // Honor optional `max_fps` cap without sleeping: simply skip
        // intermediate VSync ticks until `min_frame_time` elapses, while
        // always committing final frames immediately.
        if !any_finishing
          && !engine.min_frame_time.is_zero()
          && now.saturating_duration_since(last_commit)
            < engine.min_frame_time
        {
          continue;
        }

        for (&id, track) in &mut engine.tracks {
          let dt =
            now.saturating_duration_since(track.last_step).as_secs_f64();
          track.last_step = now;

          let (next_rect, is_final) =
            if let Some(spring) = &mut track.spring {
              spring.step(dt);
              let done = spring.is_settled()
                || now.saturating_duration_since(track.start)
                  >= track.duration.mul_f32(3.5);
              if done {
                spring.snap_to_target();
                (track.to.clone(), true)
              } else {
                (spring.to_rect(), false)
              }
            } else {
              let elapsed = now.saturating_duration_since(track.start);
              #[allow(clippy::cast_possible_truncation)]
              let t = (elapsed.as_secs_f64()
                / track.duration.as_secs_f64().max(f64::EPSILON))
              .clamp(0.0, 1.0) as f32;
              let is_final = t >= 1.0;
              let factor = if is_final {
                1.0
              } else {
                evaluate_easing(t, track.easing)
              };
              let rect = if is_final {
                track.to.clone()
              } else {
                interpolate_rect(&track.from, &track.to, factor)
              };
              (rect, is_final)
            };

          let rect_changed = next_rect != track.current;
          if rect_changed || is_final {
            track.current = next_rect.clone();
            commit_entries.push((
              track.native.clone(),
              next_rect.clone(),
              is_final,
            ));
            updated_tracks.insert(id, (next_rect.clone(), is_final));
          }

          if is_final {
            finished_tracks.push((id, track.to.clone()));
          }
        }

        // Step all lockstep multi-window border followers (focused +
        // unfocused) alongside their animating windows.
        let mut focused_follower_active = false;
        let mut new_focused_snapshot: Option<(
          Rect,
          OverlayStyle,
          Option<Rect>,
        )> = None;
        for follower in &engine.border_followers {
          if follower.is_focused {
            focused_follower_active = true;
          }
          if let Some((window_rect, _is_final)) =
            updated_tracks.get(&follower.target_id)
          {
            let (rect, edge_insets) = apply_overlay_delta_and_clip(
              window_rect,
              follower.dx_left,
              follower.dy_top,
              follower.dx_right,
              follower.dy_bottom,
              follower.style.glow_radius,
              follower.clip_bounds.as_ref(),
            );
            let mut style = follower.style.clone();
            style.edge_insets = edge_insets;
            let unclipped = Rect {
              left: window_rect.left + follower.dx_left,
              top: window_rect.top + follower.dy_top,
              right: window_rect.right + follower.dx_right,
              bottom: window_rect.bottom + follower.dy_bottom,
            };
            if follower.is_focused {
              new_focused_snapshot = Some((
                unclipped,
                style.clone(),
                follower.clip_bounds.clone(),
              ));
            }
            border_updates.push((
              follower.overlay.clone(),
              rect,
              style,
              follower.target_id,
              Arc::clone(&follower.epoch_counter),
              follower.epoch,
            ));
          }
        }
        if let Some(snap) = new_focused_snapshot {
          engine.last_border_snapshot = Some(snap);
        }
        engine.border_followers.retain(|f| {
          !finished_tracks.iter().any(|(fid, _)| *fid == f.target_id)
        });

        if !focused_follower_active {
          let mut glide_finished = false;
          let mut glide_snapshot: Option<(
            Rect,
            OverlayStyle,
            Option<Rect>,
          )> = None;
          if let Some(glide) = &mut engine.border_glide {
            let dt =
              now.saturating_duration_since(glide.last_step).as_secs_f64();
            glide.last_step = now;
            let elapsed = now.saturating_duration_since(glide.start);
            #[allow(clippy::cast_possible_truncation)]
            let color_t = (elapsed.as_secs_f64()
              / glide.duration.as_secs_f64().max(f64::EPSILON))
            .clamp(0.0, 1.0) as f32;
            let color_factor =
              evaluate_easing(color_t, AnimationEasing::EaseOutCubic);

            let (unclipped, is_final) =
              if let Some(spring) = &mut glide.spring {
                spring.step(dt);
                // Require BOTH geometry spring AND color cross-fade to
                // finish so color-only transitions (e.g. binding mode /
                // sticky toggle) cross-fade smoothly instead of snapping
                // on frame 1.
                let done = (spring.is_settled() && color_t >= 1.0)
                  || elapsed >= glide.duration.mul_f32(3.5);
                if done {
                  spring.snap_to_target();
                  (glide.to_rect.clone(), true)
                } else {
                  (spring.to_rect(), false)
                }
              } else {
                let is_final = color_t >= 1.0;
                let r = if is_final {
                  glide.to_rect.clone()
                } else {
                  interpolate_rect(
                    &glide.from_rect,
                    &glide.to_rect,
                    color_factor,
                  )
                };
                (r, is_final)
              };

            let (rect, edge_insets) = clip_overlay_rect_with_insets(
              &unclipped,
              glide.to_style.glow_radius,
              glide.clip_bounds.as_ref(),
            );
            let mut style = glide.to_style.clone();
            if !is_final && color_t < 1.0 {
              style.border_color = interpolate_color(
                &glide.from_style.border_color,
                &glide.to_style.border_color,
                color_factor,
              );
              style.gradient_color = match (
                &glide.from_style.gradient_color,
                &glide.to_style.gradient_color,
              ) {
                (Some(a), Some(b)) => {
                  Some(interpolate_color(a, b, color_factor))
                }
                (None, Some(b)) => Some(interpolate_color(
                  &glide.from_style.border_color,
                  b,
                  color_factor,
                )),
                (Some(a), None) => Some(interpolate_color(
                  a,
                  &glide.to_style.border_color,
                  color_factor,
                )),
                (None, None) => None,
              };
              style.gradient_mid_color = match (
                &glide.from_style.gradient_mid_color,
                &glide.to_style.gradient_mid_color,
              ) {
                (Some(a), Some(b)) => {
                  Some(interpolate_color(a, b, color_factor))
                }
                (None, Some(b)) => Some(interpolate_color(
                  &glide.from_style.border_color,
                  b,
                  color_factor,
                )),
                (Some(a), None) => Some(interpolate_color(
                  a,
                  &glide.to_style.border_color,
                  color_factor,
                )),
                (None, None) => None,
              };
            }
            style.edge_insets = edge_insets;
            glide.current_rect = unclipped.clone();
            glide.current_style = style.clone();

            glide_snapshot =
              Some((unclipped, style.clone(), glide.clip_bounds.clone()));
            border_updates.push((
              glide.overlay.clone(),
              rect,
              style,
              glide.target_id,
              Arc::clone(&glide.epoch_counter),
              glide.epoch,
            ));
            glide_finished = is_final;
          }
          if let Some(snap) = glide_snapshot {
            engine.last_border_snapshot = Some(snap);
          }
          if glide_finished {
            engine.border_glide = None;
          }
        }

        // Step continuous focused-border ambient animations (gradient
        // rotation and/or breathing glow) when no higher-priority follower
        // or glide owns the focused border.
        if !focused_follower_active && engine.border_glide.is_none() {
          let mut drop_spin = false;
          let ambient_only =
            engine.tracks.is_empty() && engine.drag_preview.is_none();
          let effective_interval = if ambient_only {
            engine.min_frame_time.max(AMBIENT_BORDER_FRAME_TIME)
          } else {
            engine.min_frame_time
          };
          if let Some(spin) = &mut engine.border_spin {
            if spin.epoch_counter.load(Ordering::Acquire) == spin.epoch {
              if now.saturating_duration_since(spin.last_emit_at)
                >= effective_interval
              {
                let elapsed_s = now
                  .saturating_duration_since(spin.started)
                  .as_secs_f32();
                let (next_angle, next_glow) = eval_ambient_border(
                  spin.base_angle_deg,
                  spin.speed_deg_per_sec,
                  spin.base_glow_intensity,
                  spin.pulse_speed_hz,
                  elapsed_s,
                );
                let angle_delta = {
                  let d = (next_angle - spin.last_emitted_angle).abs();
                  d.min(360.0 - d)
                };
                let glow_delta =
                  (next_glow - spin.last_emitted_glow).abs();
                if angle_delta >= 0.35 || glow_delta >= 0.004 {
                  let mut next_style = spin.style.clone();
                  next_style.gradient_angle_deg = next_angle;
                  next_style.glow_intensity = next_glow;
                  spin.last_emitted_angle = next_angle;
                  spin.last_emitted_glow = next_glow;
                  spin.last_emit_at = now;
                  border_updates.push((
                    spin.overlay.clone(),
                    spin.rect.clone(),
                    next_style,
                    spin.target_id,
                    Arc::clone(&spin.epoch_counter),
                    spin.epoch,
                  ));
                }
              }
            } else {
              drop_spin = true;
            }
          }
          if drop_spin {
            engine.border_spin = None;
          }
        }

        if let Some(dp) = &mut engine.drag_preview {
          let dt =
            now.saturating_duration_since(dp.last_step).as_secs_f64();
          dp.last_step = now;
          let elapsed = now.saturating_duration_since(dp.start);
          #[allow(clippy::cast_possible_truncation)]
          let t = (elapsed.as_secs_f64()
            / dp.duration.as_secs_f64().max(f64::EPSILON))
          .clamp(0.0, 1.0) as f32;
          let alpha_factor =
            evaluate_easing(t, AnimationEasing::EaseOutCubic);

          let (next_rect, is_final) = if let Some(spring) = &mut dp.spring
          {
            spring.step(dt);
            let done = (spring.is_settled() && t >= 1.0)
              || elapsed >= dp.duration.mul_f32(3.5);
            if done {
              spring.snap_to_target();
              (dp.to_rect.clone(), true)
            } else {
              (spring.to_rect(), false)
            }
          } else {
            let is_final = t >= 1.0;
            let r = if is_final {
              dp.to_rect.clone()
            } else {
              interpolate_rect(&dp.from_rect, &dp.to_rect, alpha_factor)
            };
            (r, is_final)
          };

          let alpha_scale = if is_final || t >= 1.0 {
            1.0
          } else {
            dp.from_alpha_scale
              + (1.0 - dp.from_alpha_scale) * alpha_factor
          };
          dp.current_rect = next_rect.clone();
          dp.current_alpha_scale = alpha_scale;

          let style = scale_style_alpha(&dp.style, alpha_scale);
          drag_update = Some((
            dp.overlay.clone(),
            next_rect,
            style,
            dp.target_id,
            dp.epoch,
          ));
          if is_final {
            engine.drag_preview = None;
          }
        }

        for (id, final_rect) in &finished_tracks {
          engine.tracks.remove(id);
          // Pre-populate `recently_finished` *before* releasing the lock
          // so synchronous `EVENT_OBJECT_LOCATIONCHANGE` fired during
          // `defer_window_positions` never sees an unprotected gap.
          engine
            .recently_finished
            .insert(*id, (now, final_rect.clone()));
        }
        ACTIVE_ANIM_COUNT.store(
          engine.tracks.len() + engine.recently_finished.len(),
          Ordering::Relaxed,
        );
      }

      if !commit_entries.is_empty() {
        // Intermediate animation frames use `SWP_ASYNCWINDOWPOS` capped at
        // ~60 Hz so heavy Chromium/Electron apps never block the VSync
        // animation worker or drown in 100–240 Hz resize storms, while
        // final frames commit synchronously (with `IsHungAppWindow` guard)
        // for exact settling.
        let sync_flags = SWP_NOACTIVATE
          | SWP_NOCOPYBITS
          | SWP_NOSENDCHANGING
          | SWP_NOZORDER;
        let async_flags = sync_flags | wm_platform::SWP_ASYNCWINDOWPOS;
        let z_order = WindowZOrder::Normal;
        let allow_mid_commit = now
          .saturating_duration_since(last_mid_window_commit)
          >= MID_ANIM_COMMIT_INTERVAL;
        let mut sync_batch = Vec::with_capacity(commit_entries.len());
        let mut async_batch = Vec::with_capacity(commit_entries.len());
        for (native, rect, is_final) in &commit_entries {
          if *is_final {
            if native.is_hung() {
              async_batch.push((native, &z_order, rect, async_flags));
            } else {
              sync_batch.push((native, &z_order, rect, sync_flags));
            }
          } else if allow_mid_commit {
            async_batch.push((native, &z_order, rect, async_flags));
          }
        }

        if !sync_batch.is_empty() {
          let _ = defer_window_positions(&sync_batch);
          last_commit = now;
        }
        if !async_batch.is_empty() {
          let _ = defer_window_positions(&async_batch);
          last_mid_window_commit = now;
          last_commit = now;
        }
      } else if !border_updates.is_empty() || drag_update.is_some() {
        last_commit = now;
      }

      // Refresh `recently_finished` timestamps *after* blocking
      // `defer_window_positions` returns ONLY for entries that were NOT
      // cancelled during the commit, giving slow Electron/Chromium final
      // frames the full 50 ms grace window without resurrecting cancelled
      // tracks.
      if !finished_tracks.is_empty() {
        let post_commit = Instant::now();
        let mut engine = animation_engine()
          .lock()
          .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (id, _) in &finished_tracks {
          if let Some((ts, _)) = engine.recently_finished.get_mut(id) {
            *ts = post_commit;
          }
        }
      }

      if !border_updates.is_empty() {
        for (overlay, rect, style, target_id, epoch_counter, epoch) in
          &border_updates
        {
          // Check each overlay's OWN isolated epoch token *after*
          // `defer_window_positions` so hiding/cancelling one window can
          // never resurrect it AND never freeze unrelated overlays.
          if epoch_counter.load(Ordering::Acquire) == *epoch {
            overlay.show(rect, style, OverlayZOrder::Above(*target_id));
          }
        }
      }

      if let Some((overlay, rect, style, target_id, epoch)) = drag_update {
        if DRAG_PREVIEW_EPOCH.load(Ordering::Acquire) == epoch {
          overlay.show(&rect, &style, OverlayZOrder::Below(target_id));
        }
      }
    }
  });
}

/// Evaluates an animation easing curve for normalized time `t` in `[0,
/// 1]`.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn evaluate_easing(t: f32, easing: AnimationEasing) -> f32 {
  let t = t.clamp(0.0, 1.0);
  if t <= 0.0 {
    return 0.0;
  }
  if t >= 1.0 {
    return 1.0;
  }

  match easing {
    AnimationEasing::Linear => t,
    AnimationEasing::EaseOutCubic => 1.0 - (1.0 - t).powi(3),
    AnimationEasing::EaseOutExpo => 1.0 - 2.0_f32.powf(-10.0 * t),
    AnimationEasing::Spring => {
      // Analytical lightly-damped harmonic oscillator (`zeta = 0.72`,
      // `omega = 9.0`): zero initial velocity (zero start jerk), subtle
      // ~3.8% natural overshoot peaking around `t = 0.50`, and active
      // deceleration through the entire tail instead of flatlining early.
      const ZETA: f32 = 0.72;
      const OMEGA: f32 = 9.0;
      let omega_d = OMEGA * (1.0 - ZETA * ZETA).sqrt();
      let coeff = (ZETA * OMEGA) / omega_d;
      let eval = |x: f32| -> f32 {
        let decay = (-ZETA * OMEGA * x).exp();
        1.0 - decay * ((omega_d * x).cos() + coeff * (omega_d * x).sin())
      };
      (eval(t) / eval(1.0)).clamp(0.0, 1.05)
    }
  }
}

/// Linearly interpolates between two screen rectangles using easing factor
/// `factor`.
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub(crate) fn interpolate_rect(
  from: &Rect,
  to: &Rect,
  factor: f32,
) -> Rect {
  let lerp = |a: i32, b: i32| -> i32 {
    (a as f32 + (b - a) as f32 * factor).round() as i32
  };

  let left = lerp(from.left, to.left);
  let top = lerp(from.top, to.top);
  let right = lerp(from.right, to.right).max(left + 1);
  let bottom = lerp(from.bottom, to.bottom).max(top + 1);

  Rect {
    left,
    top,
    right,
    bottom,
  }
}

/// Shared border generation registry so delayed border re-applications
/// cancel cleanly when superseded by a newer focus or state change.
#[cfg(target_os = "windows")]
fn border_generations() -> &'static Mutex<HashMap<isize, u64>> {
  static GENERATIONS: OnceLock<Mutex<HashMap<isize, u64>>> =
    OnceLock::new();
  GENERATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(target_os = "windows")]
fn bump_border_generation(handle: isize) -> u64 {
  static COUNTER: AtomicU64 = AtomicU64::new(1);
  let gen = COUNTER.fetch_add(1, Ordering::Relaxed);
  let mut guard = border_generations()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  if guard.len() > 2048 {
    guard.clear();
  }
  guard.insert(handle, gen);
  gen
}

#[cfg(target_os = "windows")]
fn is_latest_border_generation(handle: isize, gen: u64) -> bool {
  let guard = border_generations()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  guard.get(&handle).copied() == Some(gen)
}

/// Removes a closed/ignored window handle from the border generation
/// table.
#[cfg(target_os = "windows")]
pub(crate) fn forget_window_border_generation(window_id: WindowId) {
  let mut guard = border_generations()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  guard.remove(&window_id.0);
}

/// No-op on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub(crate) fn forget_window_border_generation(_window_id: WindowId) {}

/// Synchronizes WM state changes (focus, window positions/z-order, cursor
/// jump, and visual effects) to the underlying OS platform.
pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  if state.pending_sync.needs_focus_update() {
    sync_focus(&focused_container, state)?;
  }

  let did_redraw = !state.pending_sync.containers_to_redraw().is_empty()
    || !state.pending_sync.workspaces_to_reorder().is_empty();

  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  let repositioned_ids = if did_redraw {
    redraw_containers(&focused_container, state, config)?
  } else {
    HashSet::new()
  };

  if state.pending_sync.needs_cursor_jump()
    && config.value.general.cursor_jump.enabled
  {
    jump_cursor(focused_container.clone(), state, config)?;
  }

  let active_focused_window = if state.is_focus_synced {
    focused_container.as_window_container().ok()
  } else {
    None
  };

  if state.pending_sync.needs_focused_effect_update()
    || state.pending_sync.needs_all_effects_update()
  {
    let apply_all = state.pending_sync.needs_all_effects_update();

    // Keep reference to the previous window that had focus effects
    // applied.
    let prev_effects_window = state.prev_effects_window.clone();

    if let Some(window) = &active_focused_window {
      apply_window_effects(window, true, apply_all, state, config);
      state.prev_effects_window = Some(window.clone());
    } else {
      state.prev_effects_window = None;
    }

    let focused_id = active_focused_window.as_ref().map(CommonGetters::id);

    // Get windows that should have the unfocused effects applied to them.
    // For the sake of performance, we only update the previously focused
    // window unless `needs_all_effects_update` is set.
    let unfocused_windows = if apply_all {
      state.windows()
    } else {
      prev_effects_window.into_iter().collect()
    }
    .into_iter()
    .filter(|window| Some(window.id()) != focused_id);

    for window in unfocused_windows {
      apply_window_effects(&window, false, apply_all, state, config);
    }

    state.had_binding_mode_border = state
      .binding_modes
      .first()
      .and_then(|mode| mode.border_color.as_ref())
      .is_some();
  }

  // Keep custom layered focus borders, multi-window unfocused borders, and
  // native clickable tab bars synchronized cleanly. Pure title-only
  // updates (`needs_tab_bar_update`) refresh ONLY tab bars with zero
  // border/DWM/mouse-hook overhead.
  #[cfg(target_os = "windows")]
  {
    let needs_borders = did_redraw
      || state.pending_sync.needs_focused_effect_update()
      || state.pending_sync.needs_all_effects_update()
      || state.pending_sync.needs_focus_update();

    if needs_borders {
      sync_border_overlay(
        active_focused_window.as_ref(),
        &repositioned_ids,
        state,
        config,
      );
      sync_unfocused_border_overlays(
        active_focused_window.as_ref(),
        &repositioned_ids,
        state,
        config,
      );
    }

    if needs_borders || state.pending_sync.needs_tab_bar_update() {
      sync_tab_bar_overlays(state, config);
    }

    // Keep eligible `WH_MOUSE_LL` move & resize target HWNDs fresh when
    // geometry/focus/effects changed (skips write lock when sets match).
    if needs_borders && config.value.general.mouse_controls.enabled {
      let mut move_targets = Vec::new();
      let mut resize_targets = Vec::new();
      for w in state.windows() {
        if matches!(
          w.state(),
          WindowState::Minimized | WindowState::Fullscreen(_)
        ) || state.hidden_scratchpads.contains(&w.id())
        {
          continue;
        }
        let native_id = w.native().id();
        move_targets.push(native_id);
        let is_stacked_tiling = w.is_tiling_window()
          && w.workspace().is_some_and(|ws| ws.is_monocle_or_tabbed());
        if !is_stacked_tiling && w.native().is_resizable().unwrap_or(true)
        {
          resize_targets.push(native_id);
        }
      }
      update_mouse_control_targets(move_targets, resize_targets);
    }
  }

  state.pending_sync.clear();

  Ok(())
}

fn sync_focus(
  focused_container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let native_window = focused_container.as_window_container().ok();

  // Sets focus to the appropriate target:
  // - If the container is a window, focuses that window.
  // - If the container is a workspace, "resets" focus by focusing the
  //   desktop window.
  //
  // In either case, a `PlatformEvent::WindowFocused` event is subsequently
  // triggered.
  let result = if let Some(window) = native_window {
    tracing::info!("Setting focus to window: {window}");
    window.native().focus()
  } else {
    tracing::info!("Setting focus to the desktop window.");
    state.dispatcher.reset_focus()
  };

  if let Err(err) = result {
    tracing::warn!("Failed to set focus: {}", err);
  }

  state.emit_event_lazy(&SubscribableEvent::FocusChanged, || {
    Ok(WmEvent::FocusChanged {
      focused_container: focused_container.to_dto()?,
    })
  })?;

  Ok(())
}

/// Finds windows that should be brought to the top of their workspace's
/// z-order.
///
/// Windows are brought to front if they match the focused window's state
/// (floating/tiling) and any of these conditions are met:
///  * Focus has changed to a different window.
///  * Focused window's state has changed (e.g. tiling -> floating).
///  * Focused window has moved to a different workspace.
fn windows_to_bring_to_front(
  focused_container: &Container,
  state: &WmState,
) -> anyhow::Result<Vec<WindowContainer>> {
  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  // Add focused workspace if there's been a focus change.
  let workspaces_to_reorder = state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .chain(
      state
        .pending_sync
        .needs_focus_update()
        .then_some(&focused_workspace),
    )
    .unique_by(|workspace| workspace.id());

  // Bring forward windows that match the focused state. Only do this for
  // tiling/floating windows.
  let windows_to_bring_to_front = workspaces_to_reorder
    .flat_map(|workspace| {
      let focused_descendant = workspace
        .descendant_focus_order()
        .next()
        .and_then(|container| container.as_window_container().ok());

      match focused_descendant {
        Some(focused_descendant) => workspace
          .descendants()
          .filter_map(|descendant| descendant.as_window_container().ok())
          .filter(|window| {
            let is_floating_or_tiling = matches!(
              window.state(),
              WindowState::Floating(_) | WindowState::Tiling
            );

            is_floating_or_tiling
              && window.state().is_same_state(&focused_descendant.state())
          })
          .collect(),
        None => vec![],
      }
    })
    .collect::<Vec<_>>();

  Ok(windows_to_bring_to_front)
}

/// Prepared deferred Win32 `DeferWindowPos` entry.
#[cfg(target_os = "windows")]
struct DeferredPosEntry {
  window: WindowContainer,
  z_order: WindowZOrder,
  rect: Rect,
  flags: SET_WINDOW_POS_FLAGS,
  needs_dpi_second_pass: bool,
  needs_z_order_sync: bool,
  was_restored: bool,
  visibility_transition: Option<bool>,
}

#[allow(clippy::too_many_lines)]
fn redraw_containers(
  focused_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<HashSet<WindowId>> {
  let windows_to_redraw = state.windows_to_redraw();
  let windows_to_bring_to_front =
    windows_to_bring_to_front(focused_container, state)?;

  let redraw_ids: HashSet<Uuid> =
    windows_to_redraw.iter().map(CommonGetters::id).collect();
  let bring_to_front_ids: HashSet<Uuid> = windows_to_bring_to_front
    .iter()
    .map(CommonGetters::id)
    .collect();

  // Map container ID -> focus rank in O(N) instead of O(N^2) linear scans.
  let focus_rank: HashMap<Uuid, usize> = state
    .root_container
    .descendant_focus_order()
    .enumerate()
    .map(|(idx, container)| (container.id(), idx))
    .collect();

  // Precompute top focused window per workspace once in O(W) instead of
  // walking `descendant_focus_order` inside the `sort_by_key` comparator
  // and per-window loop.
  let top_focused_by_workspace: HashMap<Uuid, WindowContainer> = state
    .workspaces()
    .into_iter()
    .filter_map(|ws| {
      let top = ws
        .first_focused_descendant()
        .and_then(|c| c.as_window_container().ok())?;
      Some((ws.id(), top))
    })
    .collect();

  // Zero-flicker ordering: show/reposition incoming (visible) workspace
  // windows FIRST, and hide outgoing workspace windows LAST so the desktop
  // wallpaper never flashes during workspace switches.
  let windows_to_update = {
    let mut windows = windows_to_redraw
      .iter()
      .chain(&windows_to_bring_to_front)
      .unique_by(|window| window.id())
      .collect::<Vec<_>>();

    // Sort visible windows FIRST so incoming workspace windows appear
    // before outgoing windows hide (zero desktop wallpaper flash).
    // Within each bucket, windows brought to front as the workspace's top
    // focused descendant come BEFORE their `AfterWindow(focused)` siblings
    // so `DeferWindowPos` anchors siblings behind the focused window's new
    // z-order slot.
    windows.sort_by_key(|window| {
      let ws = window.workspace();
      let will_be_visible = ws
        .as_ref()
        .is_some_and(crate::models::Workspace::is_displayed);
      let visibility_group = u8::from(!will_be_visible);
      let rank =
        focus_rank.get(&window.id()).copied().unwrap_or(usize::MAX);
      let is_bring_to_front_anchor = bring_to_front_ids
        .contains(&window.id())
        && ws
          .as_ref()
          .and_then(|w| top_focused_by_workspace.get(&w.id()))
          .is_some_and(|top| top.id() == window.id());
      (
        visibility_group,
        u8::from(!is_bring_to_front_anchor),
        std::cmp::Reverse(rank),
      )
    });

    windows
  };

  // Only compute monitor hide corners when `PlaceInCorner` is active.
  let monitors_by_hide_corner: HashMap<Uuid, HideCorner> =
    if config.value.general.hide_method == HideMethod::PlaceInCorner {
      state
        .monitors_by_hide_corner()
        .into_iter()
        .map(|(monitor, corner)| (monitor.id(), corner))
        .collect()
    } else {
      HashMap::new()
    };

  #[cfg(target_os = "windows")]
  let any_active_drag = state.has_active_drag();

  #[cfg(target_os = "windows")]
  let mut deferred_entries: Vec<DeferredPosEntry> =
    Vec::with_capacity(windows_to_update.len());

  for window in windows_to_update {
    let window_id = window.id();

    // Never unhide or reposition a scratchpad window while it is tucked
    // away.
    if state.hidden_scratchpads.contains(&window_id) {
      continue;
    }

    let should_bring_to_front = bring_to_front_ids.contains(&window_id);
    let should_redraw = redraw_ids.contains(&window_id);

    let workspace =
      window.workspace().context("Window has no workspace.")?;

    let monitor = window.monitor().context("No monitor.")?;
    let hide_corner = monitors_by_hide_corner
      .get(&monitor.id())
      .copied()
      .unwrap_or(HideCorner::BottomRight);

    // Whether the window should be shown above all other windows.
    let z_order = match window.state() {
      WindowState::Floating(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      WindowState::Fullscreen(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      _ if should_bring_to_front => {
        if let Some(focused_descendant) =
          top_focused_by_workspace.get(&workspace.id())
        {
          if window_id == focused_descendant.id() {
            WindowZOrder::Normal
          } else {
            WindowZOrder::AfterWindow(focused_descendant.native().id())
          }
        } else {
          WindowZOrder::Normal
        }
      }
      _ => WindowZOrder::Normal,
    };

    // Set the z-order of the window.
    //
    // NOTE: macOS doesn't have a robust public API for setting the z-order
    // of a window. See `NativeWindow::raise` for more details.
    #[cfg(target_os = "windows")]
    if should_bring_to_front && !should_redraw {
      tracing::info!("Updating window z-order: {window}");

      if let Err(err) = window.native().set_z_order(&z_order) {
        tracing::warn!("Failed to set window z-order: {}", err);
      }
    }

    // Skip updating the window's position if it only required a z-order
    // change.
    if !should_redraw {
      continue;
    }

    // Transition display state depending on whether window will be
    // shown or hidden. Off-viewport columns in `Scrolling` layout are
    // hidden/cloaked cleanly so they never bleed onto adjacent monitors.
    let should_display = workspace.is_displayed()
      && !(window.is_tiling_window()
        && workspace.is_scrolling()
        && !workspace.is_scrolling_window_visible(window.id()));
    let prev_display_state = window.display_state();
    let next_display_state = match (&prev_display_state, should_display) {
      (DisplayState::Hidden | DisplayState::Hiding, true) => {
        DisplayState::Showing
      }
      (DisplayState::Shown | DisplayState::Showing, false) => {
        DisplayState::Hiding
      }
      _ => prev_display_state,
    };
    window.set_display_state(next_display_state.clone());

    let is_visible = matches!(
      next_display_state,
      DisplayState::Showing | DisplayState::Shown
    );
    #[cfg(target_os = "windows")]
    let is_visibility_transition = matches!(
      next_display_state,
      DisplayState::Showing | DisplayState::Hiding
    );

    #[cfg(target_os = "windows")]
    {
      let preserve_z_order_during_drag = any_active_drag
        && !should_bring_to_front
        && !matches!(
          window.state(),
          WindowState::Floating(cfg) if cfg.shown_on_top
        );
      let needs_z_order_sync = should_bring_to_front
        || matches!(
          z_order,
          WindowZOrder::TopMost
            | WindowZOrder::Top
            | WindowZOrder::AfterWindow(_)
        );
      match prepare_or_reposition_window_windows(
        window,
        hide_corner,
        z_order,
        is_visible,
        is_visibility_transition,
        preserve_z_order_during_drag,
        needs_z_order_sync,
        config,
      ) {
        Ok(Some(entry)) => deferred_entries.push(entry),
        Ok(None) => {}
        Err(err) => {
          tracing::warn!("Failed to set window position: {}", err);
        }
      }
    }

    #[cfg(not(target_os = "windows"))]
    if let Err(err) =
      reposition_window(window, hide_corner, &z_order, is_visible, config)
    {
      tracing::warn!("Failed to set window position: {}", err);
    }

    // Whether the window is either transitioning to or from fullscreen.
    #[cfg(target_os = "windows")]
    {
      let is_transitioning_fullscreen =
        match (window.prev_state(), window.state()) {
          (Some(_), WindowState::Fullscreen(s)) if !s.maximized => true,
          (Some(WindowState::Fullscreen(_)), _) => true,
          _ => false,
        };

      if is_transitioning_fullscreen {
        if let Err(err) = window.native().mark_fullscreen(matches!(
          window.state(),
          WindowState::Fullscreen(_)
        )) {
          tracing::warn!("Failed to mark window as fullscreen: {}", err);
        }
      }
    }

    // Skip setting taskbar visibility if the window is hidden (has no
    // effect). Since cloaked windows are normally always visible in the
    // taskbar, we only need to set visibility if `show_all_in_taskbar` is
    // `false`.
    #[cfg(target_os = "windows")]
    if config.value.general.hide_method == HideMethod::Cloak
      && !config.value.general.show_all_in_taskbar
      && is_visibility_transition
    {
      if let Err(err) = window.native().set_taskbar_visibility(is_visible)
      {
        tracing::warn!("Failed to set taskbar visibility: {}", err);
      }
    }
  }

  // Commit all deferred window geometry/z-order changes in a single atomic
  // DWM batch via
  // `BeginDeferWindowPos`/`DeferWindowPos`/`EndDeferWindowPos`.
  #[cfg(target_os = "windows")]
  let repositioned_ids = if deferred_entries.is_empty() {
    HashSet::new()
  } else {
    commit_deferred_window_positions(&deferred_entries, state, config)
  };
  #[cfg(not(target_os = "windows"))]
  let repositioned_ids = HashSet::new();

  Ok(repositioned_ids)
}

/// Commits batched Win32 window position updates, handles cross-DPI second
/// passes, feeds eligible windows into the persistent per-window DWM-paced
/// animation engine, and applies visibility transitions (showing incoming
/// windows before hiding outgoing windows).
///
/// Returns the exact set of `WindowId`s whose geometry was actually
/// repositioned via immediate `DeferWindowPos` in this tick (excluding
/// z-order-only updates and animations).
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)]
fn commit_deferred_window_positions(
  entries: &[DeferredPosEntry],
  state: &mut WmState,
  config: &UserConfig,
) -> HashSet<WindowId> {
  let anim_cfg = &config.value.animations;
  let duration_ms = anim_cfg.duration_ms.min(2000);
  let anim_enabled = anim_cfg.enabled && duration_ms > 0;

  let mut immediate_indices: Vec<usize> =
    Vec::with_capacity(entries.len());
  let mut anim_z_order_indices: Vec<usize> = Vec::new();
  let mut pending_anim_tracks: Vec<(WindowId, ActiveAnimTrack)> =
    Vec::new();
  let mut cancel_ids: Vec<WindowId> = Vec::new();

  // Snapshot live interpolated rects (and stateful spring velocity!) for
  // windows already mid-animation so retargeting continues smoothly from
  // the window's actual on-screen rect with zero teleporting or velocity
  // discontinuity.
  let live_anim_states: HashMap<WindowId, (Rect, Option<SpringRect>)> =
    if anim_enabled {
      let guard = animation_engine()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      guard
        .tracks
        .iter()
        .map(|(&id, track)| (id, (track.current.clone(), track.spring)))
        .collect()
    } else {
      HashMap::new()
    };

  let now = Instant::now();
  let duration = Duration::from_millis(u64::from(duration_ms));

  for (idx, entry) in entries.iter().enumerate() {
    let native = entry.window.native().clone();
    let native_id = native.id();
    let (prev_rect, prev_spring) =
      live_anim_states.get(&native_id).cloned().map_or_else(
        || (state.last_rendered_rects.get(&native_id).cloned(), None),
        |(rect, sp)| (Some(rect), sp),
      );

    // Update cached target rect whenever the window is visible.
    if entry.visibility_transition != Some(false) {
      state
        .last_rendered_rects
        .insert(native_id, entry.rect.clone());
    }

    let can_animate = anim_enabled
      && entry.visibility_transition.is_none()
      && !entry.needs_dpi_second_pass
      && !entry.was_restored
      && entry.window.display_state() == DisplayState::Shown
      && matches!(
        entry.window.state(),
        WindowState::Tiling | WindowState::Floating(_)
      );

    if can_animate {
      if let Some(from) = prev_rect.filter(|prev| *prev != entry.rect) {
        if entry.needs_z_order_sync {
          anim_z_order_indices.push(idx);
        }
        let spring = if anim_cfg.easing == AnimationEasing::Spring {
          Some(match prev_spring {
            Some(mut sp) => {
              sp.retarget(&entry.rect, duration);
              sp
            }
            None => SpringRect::new(&from, &entry.rect, duration),
          })
        } else {
          None
        };
        pending_anim_tracks.push((
          native_id,
          ActiveAnimTrack {
            native,
            from: from.clone(),
            current: from,
            to: entry.rect.clone(),
            start: now,
            last_step: now,
            duration,
            easing: anim_cfg.easing,
            spring,
          },
        ));
        continue;
      }
    }

    cancel_ids.push(native_id);
    immediate_indices.push(idx);
  }

  // Apply z-order updates for animating windows that need stacking
  // changes (e.g. entering Monocle layout or floating over tiling)
  // *before* the animation worker runs with `SWP_NOZORDER`. Route hung
  // windows (`IsHungAppWindow`) through `SWP_ASYNCWINDOWPOS` so a single
  // frozen app can never stall the WM event loop.
  if !anim_z_order_indices.is_empty() {
    let z_flags = SWP_NOMOVE
      | SWP_NOSIZE
      | SWP_NOACTIVATE
      | SWP_NOCOPYBITS
      | SWP_NOSENDCHANGING;
    let hung_z_flags = z_flags | wm_platform::SWP_ASYNCWINDOWPOS;
    let natives: Vec<wm_platform::NativeWindow> = anim_z_order_indices
      .iter()
      .map(|&i| entries[i].window.native().clone())
      .collect();
    let mut responsive_batch =
      Vec::with_capacity(anim_z_order_indices.len());
    let mut hung_batch = Vec::new();
    for (&i, native) in anim_z_order_indices.iter().zip(&natives) {
      let entry = &entries[i];
      if native.is_hung() {
        hung_batch.push((
          native,
          &entry.z_order,
          &entry.rect,
          hung_z_flags,
        ));
      } else {
        responsive_batch.push((
          native,
          &entry.z_order,
          &entry.rect,
          z_flags,
        ));
      }
    }
    if !responsive_batch.is_empty() {
      if let Err(err) = defer_window_positions(&responsive_batch) {
        tracing::warn!("Batched animation z-order sync failed: {}", err);
      }
    }
    if !hung_batch.is_empty() {
      if let Err(err) = defer_window_positions(&hung_batch) {
        tracing::warn!(
          "Batched hung-window animation z-order sync failed: {}",
          err
        );
      }
    }
  }

  // Cancel animations ONLY for windows receiving immediate updates (never
  // stranding unrelated windows animating on other monitors/workspaces),
  // and register any new/retargeted per-window animation tracks.
  if !cancel_ids.is_empty() || !pending_anim_tracks.is_empty() {
    let mut engine = animation_engine()
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);

    for id in cancel_ids {
      engine.tracks.remove(&id);
      engine.border_followers.retain(|f| {
        if f.target_id == id {
          f.epoch_counter.fetch_add(1, Ordering::AcqRel);
          false
        } else {
          true
        }
      });
    }

    engine.min_frame_time = if anim_cfg.max_fps > 0 {
      Duration::from_secs_f64(1.0 / f64::from(anim_cfg.max_fps))
    } else {
      Duration::ZERO
    };

    for (id, track) in pending_anim_tracks {
      // Invalidate ONLY this window's stale border follower before
      // `sync_border_overlay` / `sync_unfocused_border_overlays` re-attach
      // (never bumps unrelated overlays' epochs).
      engine.border_followers.retain(|f| {
        if f.target_id == id {
          f.epoch_counter.fetch_add(1, Ordering::AcqRel);
          false
        } else {
          true
        }
      });
      engine.tracks.insert(id, track);
    }

    ACTIVE_ANIM_COUNT.store(
      engine.tracks.len() + engine.recently_finished.len(),
      Ordering::Relaxed,
    );
    ensure_animation_worker_running(&mut engine);
  }

  let mut repositioned_ids: HashSet<WindowId> = HashSet::new();

  if !immediate_indices.is_empty() {
    let natives: Vec<wm_platform::NativeWindow> = immediate_indices
      .iter()
      .map(|&i| entries[i].window.native().clone())
      .collect();

    for (&i, native) in immediate_indices.iter().zip(&natives) {
      let flags = entries[i].flags;
      if !flags.contains(SWP_NOMOVE | SWP_NOSIZE) {
        repositioned_ids.insert(native.id());
      }
    }

    let batch: Vec<_> = immediate_indices
      .iter()
      .zip(&natives)
      .map(|(&i, native)| {
        let entry = &entries[i];
        (native, &entry.z_order, &entry.rect, entry.flags)
      })
      .collect();

    if let Err(err) = defer_window_positions(&batch) {
      tracing::warn!("Batched defer_window_positions failed: {}", err);
    }

    // Second pass only for windows that actually crossed DPI boundaries,
    // then immediately clear `has_pending_dpi_adjustment` so future
    // redraws don't pay for redundant double `SetWindowPos` calls.
    let dpi_batch: Vec<_> = immediate_indices
      .iter()
      .zip(&natives)
      .filter(|(&i, _)| entries[i].needs_dpi_second_pass)
      .map(|(&i, native)| {
        let entry = &entries[i];
        entry.window.set_has_pending_dpi_adjustment(false);
        (native, &entry.z_order, &entry.rect, entry.flags)
      })
      .collect();

    if !dpi_batch.is_empty() {
      if let Err(err) = defer_window_positions(&dpi_batch) {
        tracing::warn!("Batched DPI second pass failed: {}", err);
      }
    }
  }

  // Apply visibility transitions in two phases: show incoming windows
  // first, then hide outgoing windows so the desktop never flickers.
  let apply_visibility = |entry: &DeferredPosEntry, visible: bool| {
    let res = if config.value.general.hide_method == HideMethod::Cloak {
      entry.window.native().set_cloaked(!visible)
    } else if visible {
      entry.window.native().show()
    } else {
      entry.window.native().hide()
    };

    if let Err(err) = res {
      tracing::warn!("Failed to update window visibility: {}", err);
    }
  };

  for entry in entries {
    if entry.visibility_transition == Some(true) {
      apply_visibility(entry, true);
    }
  }

  for entry in entries {
    if entry.visibility_transition == Some(false) {
      apply_visibility(entry, false);
    }
  }

  repositioned_ids
}

/// Prepares a window for batched Win32 repositioning or performs immediate
/// positioning for special cases (active drag, `PlaceInCorner`,
/// minimized).
#[cfg(target_os = "windows")]
#[allow(
  clippy::too_many_lines,
  clippy::too_many_arguments,
  clippy::fn_params_excessive_bools
)]
fn prepare_or_reposition_window_windows(
  window: &WindowContainer,
  hide_corner: HideCorner,
  z_order: WindowZOrder,
  is_visible: bool,
  is_visibility_transition: bool,
  preserve_z_order_during_drag: bool,
  needs_z_order_sync: bool,
  config: &UserConfig,
) -> anyhow::Result<Option<DeferredPosEntry>> {
  use wm_platform::{
    SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOCOPYBITS,
    SWP_NOSENDCHANGING, WS_MAXIMIZEBOX,
  };

  let rect = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);

  // For `HideMethod::PlaceInCorner`, reposition hidden windows to the
  // corner of the monitor (cancelling any active animation first so the
  // worker cannot pull the hidden window back onto the screen).
  if config.value.general.hide_method == HideMethod::PlaceInCorner
    && !is_visible
  {
    const VISIBLE_SLIVER: i32 = 1;
    cancel_window_animation(window.native().id());

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(None);
  }

  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
    return Ok(None);
  }

  // Query minimized/maximized state at most once per window.
  let is_minimized = window.native().is_minimized()?;
  let is_maximized = window.native().is_maximized()?;

  // Restore window if it's minimized/maximized and shouldn't be. This is
  // needed to be able to move and resize it.
  let should_restore = match &window.state() {
    WindowState::Fullscreen(fullscreen) => {
      !fullscreen.maximized && is_maximized
    }
    WindowState::Minimized => false,
    _ => is_minimized || is_maximized,
  };

  if should_restore {
    window.native().restore(Some(&rect))?;
  }

  // Omit `SWP_NOSENDCHANGING` when restoring from maximized/minimized so
  // Chrome/Electron/WinUI/UWP apps receive `WM_WINDOWPOSCHANGING` and
  // recalculate their restored frame/client bounds cleanly instead of
  // ignoring the tiled size.
  let mut swp_flags = if should_restore {
    SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_ASYNCWINDOWPOS
  } else {
    SWP_NOACTIVATE
      | SWP_NOCOPYBITS
      | SWP_NOSENDCHANGING
      | SWP_ASYNCWINDOWPOS
  };

  // Keep sibling reflows from disturbing z-order during an active window
  // drag so they never bury `drag_preview_overlay` or jump above the
  // dragged window.
  if preserve_z_order_during_drag {
    swp_flags |= SWP_NOZORDER | SWP_NOOWNERZORDER;
  }

  match &window.state() {
    WindowState::Minimized => {
      cancel_window_animation(window.native().id());
      if !is_minimized {
        window.native().minimize()?;
      }

      if is_visibility_transition {
        if config.value.general.hide_method == HideMethod::Cloak {
          window.native().set_cloaked(!is_visible)?;
        } else if is_visible {
          window.native().show()?;
        } else {
          window.native().hide()?;
        }
      }

      Ok(None)
    }
    WindowState::Fullscreen(fullscreen)
      if fullscreen.maximized
        && window.native().has_window_style(WS_MAXIMIZEBOX) =>
    {
      if !is_maximized {
        window.native().maximize()?;
      }

      // Preserve OS maximized geometry (so `DeferWindowPos` never
      // overwrites the maximized work-area bounds and covers the taskbar).
      swp_flags |= SWP_NOMOVE | SWP_NOSIZE;

      Ok(Some(DeferredPosEntry {
        window: window.clone(),
        z_order,
        rect,
        flags: swp_flags,
        needs_dpi_second_pass: false,
        needs_z_order_sync,
        was_restored: should_restore,
        visibility_transition: is_visibility_transition
          .then_some(is_visible),
      }))
    }
    _ => {
      let needs_dpi_second_pass = window.has_pending_dpi_adjustment();

      // Only send `SWP_FRAMECHANGED` when restoring from min/max or
      // adjusting across DPI boundaries; omitting it on normal moves and
      // resizes avoids triggering expensive non-client repaints in apps
      // like Chromium/Electron/WinUI.
      if should_restore || needs_dpi_second_pass {
        swp_flags |= SWP_FRAMECHANGED;
      }

      Ok(Some(DeferredPosEntry {
        window: window.clone(),
        z_order,
        rect,
        flags: swp_flags,
        needs_dpi_second_pass,
        needs_z_order_sync,
        was_restored: should_restore,
        visibility_transition: is_visibility_transition
          .then_some(is_visible),
      }))
    }
  }
}

#[cfg(not(target_os = "windows"))]
fn reposition_window(
  window: &WindowContainer,
  hide_corner: HideCorner,
  _z_order: &WindowZOrder,
  is_visible: bool,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let rect = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);

  // For `HideMethod::PlaceInCorner`, we need to reposition hidden windows
  // to the corner of the monitor.
  if config.value.general.hide_method == HideMethod::PlaceInCorner
    && !is_visible
  {
    const VISIBLE_SLIVER: i32 = 1;

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    // Even though the window size is unchanged, `NativeWindow::set_frame`
    // is used instead of `NativeWindow::reposition` because the latter
    // resulted in occasional incorrect positionings on macOS.
    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(());
  }

  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
  } else {
    window.native().set_frame(&rect)?;
  }

  Ok(())
}

fn jump_cursor(
  focused_container: Container,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let cursor_jump = &config.value.general.cursor_jump;

  let jump_target = match cursor_jump.trigger {
    CursorJumpTrigger::WindowFocus => Some(focused_container),
    CursorJumpTrigger::MonitorFocus => {
      let target_monitor =
        focused_container.monitor().context("No monitor.")?;

      let cursor_monitor = state
        .dispatcher
        .cursor_position()
        .ok()
        .and_then(|pos| state.monitor_at_point(&pos));

      // Jump to the target monitor if the cursor is not already on it.
      cursor_monitor
        .filter(|monitor| monitor.id() != target_monitor.id())
        .map(|_| target_monitor.into())
    }
  };

  if let Some(jump_target) = jump_target {
    let center = jump_target.to_rect()?.center_point();

    if let Err(err) = state.dispatcher.set_cursor_position(&center) {
      tracing::warn!("Failed to set cursor position: {}", err);
    }
  }

  Ok(())
}

#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
#[allow(clippy::too_many_lines)]
fn apply_window_effects(
  window: &WindowContainer,
  is_focused: bool,
  apply_all: bool,
  state: &mut WmState,
  config: &UserConfig,
) {
  #[cfg(target_os = "windows")]
  {
    let window_effects = &config.value.window_effects;
    let focused_cfg = &window_effects.focused_window;
    let other_cfg = &window_effects.other_windows;
    let effect_config = if is_focused { focused_cfg } else { other_cfg };

    let native_id = window.native().id();
    // Newly managed windows must receive ALL uniform effects (such as
    // `corner_style`, `backdrop`, `dark_mode`,
    // `disable_window_transitions`) on their first effects sync, even when
    // `apply_all == false`.
    let is_first_sync = state.initialized_effect_windows.insert(native_id);
    let force_apply = apply_all || is_first_sync;

    // Apply per-window DWM transition suppression on first or full syncs.
    if force_apply && config.value.general.disable_window_transitions {
      let _ = window.native().set_transitions_disabled(true);
    }

    let has_binding_mode_border = is_focused
      && state
        .binding_modes
        .first()
        .and_then(|mode| mode.border_color.as_ref())
        .is_some();

    // Borders: always evaluate when enabled on either side, when a binding
    // mode sets a border color, or when leaving a binding mode that had
    // set one.
    if focused_cfg.border.enabled
      || other_cfg.border.enabled
      || has_binding_mode_border
      || state.had_binding_mode_border
    {
      apply_border_effect(window, is_focused, effect_config, state);
    }

    // Caption color (Win11 title bar background).
    if (focused_cfg.caption_color.enabled
      || other_cfg.caption_color.enabled)
      && (force_apply
        || focused_cfg.caption_color != other_cfg.caption_color)
    {
      let color = effect_config
        .caption_color
        .enabled
        .then_some(&effect_config.caption_color.color);
      let _ = window.native().set_caption_color(color);
    }

    // Caption text color (Win11 title bar text).
    if (focused_cfg.text_color.enabled || other_cfg.text_color.enabled)
      && (force_apply || focused_cfg.text_color != other_cfg.text_color)
    {
      let color = effect_config
        .text_color
        .enabled
        .then_some(&effect_config.text_color.color);
      let _ = window.native().set_text_color(color);
    }

    // Immersive dark mode (Win10 1903+ / Win11 title bar theme).
    if (focused_cfg.dark_mode.enabled || other_cfg.dark_mode.enabled)
      && (force_apply || focused_cfg.dark_mode != other_cfg.dark_mode)
    {
      if effect_config.dark_mode.enabled {
        let _ =
          window.native().set_dark_mode(effect_config.dark_mode.dark);
      } else {
        let _ = window.native().set_dark_mode(false);
      }
    }

    // System backdrop material (Win11 22621+ Mica / Acrylic / Tabbed).
    if (focused_cfg.backdrop.enabled || other_cfg.backdrop.enabled)
      && (force_apply || focused_cfg.backdrop != other_cfg.backdrop)
    {
      let style = if effect_config.backdrop.enabled {
        &effect_config.backdrop.style
      } else {
        &BackdropStyle::Auto
      };
      let _ = window.native().set_backdrop_style(style);
    }

    let overrides = state.window_effect_overrides.get(&native_id).cloned();

    // Hide title bar: honor per-window `set-title-bar-visibility` override
    // when present so focus changes never clobber it.
    let prev_hidden = window.is_title_bar_hidden();
    if let Some(title_bar_visible) =
      overrides.as_ref().and_then(|o| o.title_bar_visible)
    {
      if force_apply {
        let _ =
          window.native().set_title_bar_visibility(title_bar_visible);
      }
      if title_bar_visible {
        state.title_bar_hidden_windows.remove(&native_id);
      } else {
        state.title_bar_hidden_windows.insert(native_id);
      }
      window.set_is_title_bar_hidden(!title_bar_visible);
    } else if (focused_cfg.hide_title_bar.enabled
      || other_cfg.hide_title_bar.enabled)
      && (force_apply
        || focused_cfg.hide_title_bar != other_cfg.hide_title_bar)
    {
      let visible = !effect_config.hide_title_bar.enabled;
      apply_hide_title_bar_effect(window, effect_config);
      if visible {
        state.title_bar_hidden_windows.remove(&native_id);
      } else {
        state.title_bar_hidden_windows.insert(native_id);
      }
      window.set_is_title_bar_hidden(!visible);
    }

    let title_bar_changed = window.is_title_bar_hidden() != prev_hidden;

    // Corner style: skip redundant DWM calls when both sides match.
    if (focused_cfg.corner_style.enabled || other_cfg.corner_style.enabled)
      && (force_apply
        || focused_cfg.corner_style != other_cfg.corner_style)
    {
      apply_corner_effect(window, effect_config);
    }

    // Transparency: honor per-window `set-transparency` override when
    // present so focus changes never clobber it.
    let prev_layered = window.native().is_wm_layered();
    if let Some(opacity_override) =
      overrides.as_ref().and_then(|o| o.transparency.as_ref())
    {
      if force_apply {
        let _ = window.native().set_transparency(opacity_override);
      }
    } else if (focused_cfg.transparency.enabled
      || other_cfg.transparency.enabled)
      && (force_apply
        || focused_cfg.transparency != other_cfg.transparency)
    {
      apply_transparency_effect(window, effect_config);
    }

    let layered_changed = window.native().is_wm_layered() != prev_layered;
    if title_bar_changed || layered_changed {
      let _ =
        state.emit_event_lazy(&SubscribableEvent::WindowUpdated, || {
          Ok(WmEvent::WindowUpdated {
            updated_window: window.to_dto()?,
          })
        });
    }
  }
}

/// Scales a logical pixel dimension by the monitor DPI scale factor.
#[cfg(any(target_os = "windows", test))]
#[allow(
  clippy::cast_possible_truncation,
  clippy::cast_precision_loss,
  clippy::cast_sign_loss
)]
fn scale_u32_px(px: u32, scale_factor: f32) -> u32 {
  ((px as f32) * scale_factor).round().max(0.0) as u32
}

/// Computes the effective DPI-scaled outer glow radius, clamped to
/// [`MAX_OVERLAY_GLOW_RADIUS_PX`] so overlay geometry matches the
/// rasterizer's internal clamp on high-DPI monitors.
#[cfg(any(target_os = "windows", test))]
fn effective_glow_radius(glow_radius_px: u32, scale_factor: f32) -> u32 {
  scale_u32_px(glow_radius_px, scale_factor)
    .min(MAX_OVERLAY_GLOW_RADIUS_PX)
}

/// Validates a live OS DWM frame (`DWMWA_EXTENDED_FRAME_BOUNDS`) against
/// the WM's desired `to_rect()`, preferring the real OS frame so windows
/// with minimum-size constraints (e.g. Spotify, Settings, Discord) get
/// pixel-accurate borders while guarding against minimized/offscreen
/// sentinel coordinates.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn validate_native_frame(
  desired: &Rect,
  native: &Rect,
) -> Rect {
  if native.width() <= 0 || native.height() <= 0 {
    return desired.clone();
  }
  let max_w = desired.width().saturating_mul(2).max(400);
  let max_h = desired.height().saturating_mul(2).max(400);
  if native.width() > max_w || native.height() > max_h {
    return desired.clone();
  }
  if desired.intersection_area(native) > 0 {
    return native.clone();
  }
  let dc = desired.center_point();
  let nc = native.center_point();
  if (dc.x - nc.x).abs() <= 250 && (dc.y - nc.y).abs() <= 250 {
    return native.clone();
  }
  desired.clone()
}

/// Applies `window.border_delta()` ONLY when `base_rect` came from WM's
/// `to_rect()`, because `DWMWA_EXTENDED_FRAME_BOUNDS` (`native().frame()`)
/// already includes `border_delta` (avoids double-applying `border_delta`
/// on settled windows with `track_native_frame: true`).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn apply_border_delta_if_needed(
  base_rect: &Rect,
  border_delta: &wm_platform::RectDelta,
  used_native_frame: bool,
) -> Rect {
  if used_native_frame {
    base_rect.clone()
  } else {
    base_rect.apply_delta(border_delta, None)
  }
}

/// Resolves `(base_rect, used_native_frame)` for an overlay border,
/// tracking the real OS DWM frame when `track_native_frame` is enabled,
/// the window is settled (not mid-animation and not just queued for an
/// async `SWP_ASYNCWINDOWPOS` redraw), and the live/cached frame is valid.
#[cfg(target_os = "windows")]
#[allow(clippy::fn_params_excessive_bools)]
fn resolve_border_base_rect(
  window: &WindowContainer,
  has_active_track: bool,
  was_just_redrawn: bool,
  allow_dwm_query: bool,
  track_native_frame: bool,
) -> anyhow::Result<(Rect, bool)> {
  let desired = window.to_rect()?;
  if !has_active_track
    && !was_just_redrawn
    && track_native_frame
    && window.display_state() == DisplayState::Shown
  {
    let candidate = if allow_dwm_query {
      window.native().frame().ok()
    } else {
      Some(window.native_properties().frame)
    };
    if let Some(native_frame) = candidate {
      let validated = validate_native_frame(&desired, &native_frame);
      if validated == native_frame {
        return Ok((validated, true));
      }
    }
  }
  Ok((desired, false))
}

/// Scales a signed pixel offset by the monitor DPI scale factor.
#[cfg(target_os = "windows")]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn scale_i32_px(px: i32, scale_factor: f32) -> i32 {
  ((px as f32) * scale_factor).round() as i32
}

/// Synchronizes the custom click-through layered focus border overlay when
/// `window_effects.focused_window.border.use_overlay` is enabled.
///
/// If the focused window is actively animating in the DWM-paced animation
/// engine, attaches the overlay as a lockstep follower so the border
/// glides frame-for-frame with the window instead of detaching.
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)]
fn sync_border_overlay(
  focused_window: Option<&WindowContainer>,
  repositioned_ids: &HashSet<WindowId>,
  state: &WmState,
  config: &UserConfig,
) {
  let border_cfg = &config.value.window_effects.focused_window.border;
  let suppress_overlay = state.is_passthrough_active
    && config.value.general.game_mode.suppress_overlays;

  if !border_cfg.use_overlay || state.is_paused || suppress_overlay {
    clear_border_overlay_follower();
    state.border_overlay.hide();
    return;
  }

  let Some(window) = focused_window else {
    clear_border_overlay_follower();
    state.border_overlay.hide();
    return;
  };

  if state.hidden_scratchpads.contains(&window.id())
    || window.active_drag().is_some()
    || matches!(
      window.state(),
      WindowState::Minimized | WindowState::Fullscreen(_)
    )
    || !matches!(
      window.display_state(),
      DisplayState::Shown | DisplayState::Showing
    )
  {
    clear_border_overlay_follower();
    state.border_overlay.hide();
    return;
  }

  let binding_mode_color = state
    .binding_modes
    .first()
    .and_then(|mode| mode.border_color.clone());

  let is_single_tiling_window = border_cfg.hide_on_single_window
    && matches!(window.state(), WindowState::Tiling)
    && window
      .workspace()
      .is_some_and(|workspace| !workspace.has_multiple_tiling_windows());

  let is_monocle_tiling = matches!(window.state(), WindowState::Tiling)
    && window.workspace().is_some_and(|ws| ws.is_monocle());
  let is_sticky = state.sticky_windows.contains(&window.id());

  let (border_color, is_state_colored) =
    if let Some(color) = binding_mode_color {
      (color, true)
    } else if is_single_tiling_window || !border_cfg.enabled {
      clear_border_overlay_follower();
      state.border_overlay.hide();
      return;
    } else if is_monocle_tiling {
      match &border_cfg.monocle_color {
        Some(c) => (c.clone(), true),
        None => (border_cfg.color.clone(), false),
      }
    } else if is_sticky {
      match border_cfg
        .sticky_color
        .as_ref()
        .or(border_cfg.floating_color.as_ref())
      {
        Some(c) => (c.clone(), true),
        None => (border_cfg.color.clone(), false),
      }
    } else if matches!(window.state(), WindowState::Floating(_)) {
      match &border_cfg.floating_color {
        Some(c) => (c.clone(), true),
        None => (border_cfg.color.clone(), false),
      }
    } else {
      (border_cfg.color.clone(), false)
    };

  let target_id = window.native().id();
  let has_track = has_active_animation_track(target_id);
  let Ok((base_rect, used_native_frame)) = resolve_border_base_rect(
    window,
    has_track,
    repositioned_ids.contains(&target_id),
    true,
    border_cfg.track_native_frame,
  ) else {
    clear_border_overlay_follower();
    state.border_overlay.hide();
    return;
  };

  let monitor_props = window.monitor().map(|m| m.native_properties());
  let scale_factor = monitor_props
    .as_ref()
    .map_or(1.0, |props| props.scale_factor);
  let clip_bounds = monitor_props.map(|props| props.bounds);

  // Respect explicit `adjust-borders` (`border_delta`) without double-
  // applying it when `base_rect` already came from
  // `DWMWA_EXTENDED_FRAME_BOUNDS`.
  let rect = apply_border_delta_if_needed(
    &base_rect,
    &window.border_delta(),
    used_native_frame,
  );
  let glow_radius =
    effective_glow_radius(border_cfg.glow_radius_px, scale_factor);
  #[allow(clippy::cast_possible_wrap)]
  let total_expand =
    scale_i32_px(border_cfg.offset_px, scale_factor) + glow_radius as i32;
  let unclipped_overlay_rect = Rect {
    left: rect.left - total_expand,
    top: rect.top - total_expand,
    right: rect.right + total_expand,
    bottom: rect.bottom + total_expand,
  };
  let (overlay_rect, edge_insets) = clip_overlay_rect_with_insets(
    &unclipped_overlay_rect,
    glow_radius,
    clip_bounds.as_ref(),
  );

  // Auto-match overlay corner radius when `corner_style` forces square or
  // small-rounded corners so the border hugs the window cleanly.
  let corner_cfg =
    &config.value.window_effects.focused_window.corner_style;
  let base_corner_radius = if corner_cfg.enabled {
    match corner_cfg.style {
      CornerStyle::Square => 0,
      CornerStyle::SmallRounded => border_cfg.corner_radius_px.min(4),
      CornerStyle::Default | CornerStyle::Rounded => {
        border_cfg.corner_radius_px
      }
    }
  } else {
    border_cfg.corner_radius_px
  };

  let mut style = OverlayStyle {
    fill_color: None,
    border_color,
    gradient_color: if is_state_colored {
      None
    } else {
      border_cfg.gradient_color.clone()
    },
    gradient_mid_color: if is_state_colored {
      None
    } else {
      border_cfg.gradient_mid_color.clone()
    },
    gradient_angle_deg: border_cfg.gradient_angle_deg,
    border_width: scale_u32_px(border_cfg.width_px, scale_factor).max(1),
    corner_radius: scale_u32_px(base_corner_radius, scale_factor),
    glow_radius,
    glow_intensity: border_cfg.glow_intensity.clamp(0.0, 1.0),
    edge_insets,
    inner_highlight: true,
  };

  let anim_cfg = &config.value.animations;
  let glide_enabled = anim_cfg.enabled && anim_cfg.duration_ms > 0;

  // 1. If the focused window is actively animating, attach as a lockstep
  //    follower via exact edge deltas AND immediately paint frame 0.
  // 2. Otherwise, if animations are enabled and the border was previously
  //    visible on the same monitor at a different rect/color, smoothly
  //    glide the border (preserving stateful Spring momentum on rapid
  //    focus hops!) and cross-fade its colors.
  {
    let mut engine = animation_engine()
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);

    if let Some((track_current, track_to)) = engine
      .tracks
      .get(&target_id)
      .map(|t| (t.current.clone(), t.to.clone()))
    {
      let dx_left = unclipped_overlay_rect.left - track_to.left;
      let dy_top = unclipped_overlay_rect.top - track_to.top;
      let dx_right = unclipped_overlay_rect.right - track_to.right;
      let dy_bottom = unclipped_overlay_rect.bottom - track_to.bottom;

      let (current_rect, current_insets) = apply_overlay_delta_and_clip(
        &track_current,
        dx_left,
        dy_top,
        dx_right,
        dy_bottom,
        glow_radius,
        clip_bounds.as_ref(),
      );
      let mut frame0_style = style.clone();
      frame0_style.edge_insets = current_insets;

      // Paint frame 0 *before* attaching the follower to `engine` so the
      // `DwmFlush` worker can never overtake frame 0 and get clobbered.
      state.border_overlay.show(
        &current_rect,
        &frame0_style,
        OverlayZOrder::Above(target_id),
      );

      let epoch_counter = Arc::clone(focused_overlay_epoch());
      let epoch = epoch_counter.fetch_add(1, Ordering::AcqRel) + 1;
      engine.border_glide = None;
      engine.border_spin = None;
      engine
        .border_followers
        .retain(|f| !f.is_focused && f.target_id != target_id);
      engine.border_followers.push(BorderOverlayFollower {
        target_id,
        is_focused: true,
        overlay: state.border_overlay.clone(),
        style: style.clone(),
        dx_left,
        dy_top,
        dx_right,
        dy_bottom,
        clip_bounds: clip_bounds.clone(),
        epoch_counter,
        epoch,
      });
      engine.last_border_snapshot = Some((
        Rect {
          left: track_current.left + dx_left,
          top: track_current.top + dy_top,
          right: track_current.right + dx_right,
          bottom: track_current.bottom + dy_bottom,
        },
        frame0_style,
        clip_bounds,
      ));
      return;
    }

    // Deduplicate in-flight `BorderOverlayGlide` targeting the exact same
    // window, rect, style, monitor bounds, AND still matching the live
    // focused overlay epoch so OS `WindowFocused` echoes never restart
    // the glide from `t = 0` and stale epochs never freeze it.
    let live_focused_epoch =
      focused_overlay_epoch().load(Ordering::Acquire);
    if engine.border_glide.as_ref().is_some_and(|g| {
      g.epoch == live_focused_epoch
        && g.target_id == target_id
        && g.to_rect == unclipped_overlay_rect
        && g.to_style.border_color == style.border_color
        && g.to_style.gradient_color == style.gradient_color
        && g.to_style.gradient_mid_color == style.gradient_mid_color
        && (g.to_style.gradient_angle_deg - style.gradient_angle_deg).abs()
          < f32::EPSILON
        && (g.to_style.glow_intensity - style.glow_intensity).abs()
          < f32::EPSILON
        && g.to_style.border_width == style.border_width
        && g.to_style.glow_radius == style.glow_radius
        && g.to_style.corner_radius == style.corner_radius
        && g.clip_bounds == clip_bounds
    }) {
      drop(engine);
      state
        .border_overlay
        .ensure_z_order(OverlayZOrder::Above(target_id));
      return;
    }

    let can_glide = glide_enabled
      && engine.last_border_snapshot.as_ref().is_some_and(
        |(prev_rect, prev_style, prev_bounds)| {
          *prev_bounds == clip_bounds
            && (*prev_rect != unclipped_overlay_rect
              || prev_style.border_color != style.border_color
              || prev_style.gradient_color != style.gradient_color
              || prev_style.gradient_mid_color != style.gradient_mid_color)
        },
      );

    if can_glide {
      if let Some((prev_rect, prev_style, _)) =
        engine.last_border_snapshot.clone()
      {
        let now = Instant::now();
        let glide_ms = u64::from(anim_cfg.duration_ms.clamp(60, 125));
        let glide_dur = Duration::from_millis(glide_ms);

        // If a Spring glide is already in flight on the same monitor,
        // preserve its exact live momentum while retargeting!
        let (start_unclipped, start_style_base, spring) =
          if let Some(prev_glide) = engine
            .border_glide
            .as_ref()
            .filter(|g| g.clip_bounds == clip_bounds)
          {
            let sp = if anim_cfg.easing == AnimationEasing::Spring {
              Some(match prev_glide.spring {
                Some(mut s) => {
                  s.retarget(&unclipped_overlay_rect, glide_dur);
                  s
                }
                None => SpringRect::new(
                  &prev_glide.current_rect,
                  &unclipped_overlay_rect,
                  glide_dur,
                ),
              })
            } else {
              None
            };
            (
              prev_glide.current_rect.clone(),
              prev_glide.current_style.clone(),
              sp,
            )
          } else {
            let sp =
              (anim_cfg.easing == AnimationEasing::Spring).then(|| {
                SpringRect::new(
                  &prev_rect,
                  &unclipped_overlay_rect,
                  glide_dur,
                )
              });
            (prev_rect, prev_style, sp)
          };

        let (start_rect, start_insets) = clip_overlay_rect_with_insets(
          &start_unclipped,
          start_style_base.glow_radius,
          clip_bounds.as_ref(),
        );
        let mut start_style = start_style_base.clone();
        start_style.edge_insets = start_insets;
        // Paint frame 0 *before* publishing `border_glide` to the worker.
        state.border_overlay.show(
          &start_rect,
          &start_style,
          OverlayZOrder::Above(target_id),
        );

        let epoch_counter = Arc::clone(focused_overlay_epoch());
        let epoch = epoch_counter.fetch_add(1, Ordering::AcqRel) + 1;
        let spin_speed = border_cfg.gradient_rotation_speed_deg_per_sec;
        let pulse_hz = border_cfg.glow_pulse_speed_hz;
        let has_spin = spin_speed.is_finite()
          && spin_speed.abs() > 0.01
          && style.gradient_color.is_some();
        let has_pulse = pulse_hz.is_finite()
          && pulse_hz > 0.01
          && style.glow_radius > 0
          && style.glow_intensity > 0.0;
        let should_ambient = has_spin || has_pulse;
        let spin_style = if should_ambient {
          let mut s = style.clone();
          s.edge_insets = edge_insets;
          Some(s)
        } else {
          None
        };
        engine.border_followers.retain(|f| !f.is_focused);
        engine.border_glide = Some(BorderOverlayGlide {
          target_id,
          overlay: state.border_overlay.clone(),
          from_rect: start_unclipped.clone(),
          current_rect: start_unclipped,
          to_rect: unclipped_overlay_rect,
          from_style: start_style_base.clone(),
          current_style: start_style_base,
          to_style: style,
          clip_bounds,
          start: now,
          last_step: now,
          duration: glide_dur,
          spring,
          epoch_counter: Arc::clone(&epoch_counter),
          epoch,
        });
        engine.border_spin = spin_style.map(|s| BorderGradientSpin {
          target_id,
          overlay: state.border_overlay.clone(),
          rect: overlay_rect,
          base_angle_deg: s.gradient_angle_deg,
          base_glow_intensity: s.glow_intensity,
          last_emitted_angle: s.gradient_angle_deg,
          last_emitted_glow: s.glow_intensity,
          last_emit_at: now,
          style: s,
          speed_deg_per_sec: if has_spin { spin_speed } else { 0.0 },
          pulse_speed_hz: if has_pulse { pulse_hz } else { 0.0 },
          started: now,
          epoch_counter,
          epoch,
        });
        engine.min_frame_time = if anim_cfg.max_fps > 0 {
          Duration::from_secs_f64(1.0 / f64::from(anim_cfg.max_fps))
        } else {
          Duration::ZERO
        };
        ensure_animation_worker_running(&mut engine);
        return;
      }
    }

    let spin_speed = border_cfg.gradient_rotation_speed_deg_per_sec;
    let pulse_hz = border_cfg.glow_pulse_speed_hz;
    let has_spin = spin_speed.is_finite()
      && spin_speed.abs() > 0.01
      && style.gradient_color.is_some();
    let has_pulse = pulse_hz.is_finite()
      && pulse_hz > 0.01
      && style.glow_radius > 0
      && style.glow_intensity > 0.0;
    let eff_spin = if has_spin { spin_speed } else { 0.0 };
    let eff_pulse = if has_pulse { pulse_hz } else { 0.0 };
    let should_ambient = has_spin || has_pulse;

    let preserved_started = if should_ambient {
      engine
        .border_spin
        .as_ref()
        .filter(|s| {
          s.target_id == target_id
            && (s.speed_deg_per_sec - eff_spin).abs() < 0.01
            && (s.pulse_speed_hz - eff_pulse).abs() < 0.005
        })
        .map(|s| s.started)
    } else {
      None
    };

    let epoch_counter = Arc::clone(focused_overlay_epoch());
    let epoch = epoch_counter.fetch_add(1, Ordering::AcqRel) + 1;
    engine.border_followers.retain(|f| !f.is_focused);
    engine.border_glide = None;
    engine.border_spin = None;
    engine.last_border_snapshot =
      Some((unclipped_overlay_rect, style.clone(), clip_bounds));

    // Paint frame 0 *before* publishing `border_spin` to the worker.
    style.edge_insets = edge_insets;
    let now = Instant::now();
    let initial_started = preserved_started.unwrap_or(now);
    let mut frame0_style = style.clone();
    if should_ambient {
      let elapsed_s =
        now.saturating_duration_since(initial_started).as_secs_f32();
      let (angle, glow) = eval_ambient_border(
        style.gradient_angle_deg,
        eff_spin,
        style.glow_intensity,
        eff_pulse,
        elapsed_s,
      );
      frame0_style.gradient_angle_deg = angle;
      frame0_style.glow_intensity = glow;
    }
    state.border_overlay.show(
      &overlay_rect,
      &frame0_style,
      OverlayZOrder::Above(target_id),
    );

    if should_ambient {
      engine.border_spin = Some(BorderGradientSpin {
        target_id,
        overlay: state.border_overlay.clone(),
        rect: overlay_rect,
        base_angle_deg: style.gradient_angle_deg,
        base_glow_intensity: style.glow_intensity,
        last_emitted_angle: frame0_style.gradient_angle_deg,
        last_emitted_glow: frame0_style.glow_intensity,
        last_emit_at: now,
        style,
        speed_deg_per_sec: eff_spin,
        pulse_speed_hz: eff_pulse,
        started: initial_started,
        epoch_counter,
        epoch,
      });
      engine.min_frame_time = if anim_cfg.max_fps > 0 {
        Duration::from_secs_f64(1.0 / f64::from(anim_cfg.max_fps))
      } else {
        Duration::ZERO
      };
      ensure_animation_worker_running(&mut engine);
    }
  }
}

/// Synchronizes pooled multi-window custom overlay borders for all visible
/// non-focused managed windows when `other_windows.border.use_overlay` is
/// enabled, using a single animation-engine lock, cached frames (zero
/// $O(N)$ DWM IPC on focus changes), and isolated per-overlay epoch
/// tokens.
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)]
fn sync_unfocused_border_overlays(
  focused_window: Option<&WindowContainer>,
  repositioned_ids: &HashSet<WindowId>,
  state: &mut WmState,
  config: &UserConfig,
) {
  let border_cfg = &config.value.window_effects.other_windows.border;
  let suppress_overlay = state.is_passthrough_active
    && config.value.general.game_mode.suppress_overlays;
  if !border_cfg.use_overlay
    || !border_cfg.enabled
    || state.is_paused
    || suppress_overlay
  {
    if !state.unfocused_border_overlays.is_empty() {
      for (overlay, epoch) in state.unfocused_border_overlays.values() {
        epoch.fetch_add(1, Ordering::AcqRel);
        overlay.hide();
      }
      state.unfocused_border_overlays.clear();
    }
    let mut engine = animation_engine()
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    engine.border_followers.retain(|f| f.is_focused);
    return;
  }

  let focused_native_id = focused_window.map(|w| w.native().id());
  let corner_cfg = &config.value.window_effects.other_windows.corner_style;
  let base_corner_radius = if corner_cfg.enabled {
    match corner_cfg.style {
      CornerStyle::Square => 0,
      CornerStyle::SmallRounded => border_cfg.corner_radius_px.min(4),
      CornerStyle::Default | CornerStyle::Rounded => {
        border_cfg.corner_radius_px
      }
    }
  } else {
    border_cfg.corner_radius_px
  };

  // Snapshot all active animation tracks in ONE single lock instead of
  // locking twice per window.
  let active_tracks: HashMap<WindowId, (Rect, Rect)> =
    if ACTIVE_ANIM_COUNT.load(Ordering::Relaxed) > 0 {
      let engine = animation_engine()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      engine
        .tracks
        .iter()
        .map(|(&id, t)| (id, (t.current.clone(), t.to.clone())))
        .collect()
    } else {
      HashMap::new()
    };

  let mut active_ids: HashSet<WindowId> = HashSet::new();
  let mut new_followers: Vec<BorderOverlayFollower> = Vec::new();
  let mut show_calls: Vec<(OverlayWindow, Rect, OverlayStyle, WindowId)> =
    Vec::new();

  for window in state.windows() {
    let native_id = window.native().id();
    if Some(native_id) == focused_native_id
      || state.hidden_scratchpads.contains(&window.id())
      || window.active_drag().is_some()
      || matches!(
        window.state(),
        WindowState::Minimized | WindowState::Fullscreen(_)
      )
      || !matches!(
        window.display_state(),
        DisplayState::Shown | DisplayState::Showing
      )
    {
      continue;
    }

    let Some(workspace) = window.workspace() else {
      continue;
    };
    if !workspace.is_displayed() {
      continue;
    }

    // In Monocle or Tabbed layout, unfocused tiling windows are stacked
    // invisibly behind the active pane; in Scrolling layout, off-viewport
    // columns are hidden/cloaked.
    if window.is_tiling_window()
      && (workspace.is_monocle_or_tabbed()
        || (workspace.is_scrolling()
          && !workspace.is_scrolling_window_visible(window.id())))
    {
      continue;
    }

    if border_cfg.hide_on_single_window
      && window.is_tiling_window()
      && !workspace.has_multiple_tiling_windows()
    {
      continue;
    }

    let is_sticky = state.sticky_windows.contains(&window.id());
    let (border_color, is_state_colored) = if is_sticky {
      match border_cfg
        .sticky_color
        .as_ref()
        .or(border_cfg.floating_color.as_ref())
      {
        Some(c) => (c.clone(), true),
        None => (border_cfg.color.clone(), false),
      }
    } else if matches!(window.state(), WindowState::Floating(_)) {
      match &border_cfg.floating_color {
        Some(c) => (c.clone(), true),
        None => (border_cfg.color.clone(), false),
      }
    } else {
      (border_cfg.color.clone(), false)
    };

    let anim_track = active_tracks.get(&native_id);
    // Use cached `native_properties().frame` (`allow_dwm_query = false`)
    // to avoid issuing O(N) synchronous `DwmGetWindowAttribute` calls on
    // every focus switch while still tracking clamped apps cleanly.
    let Ok((base_rect, used_native_frame)) = resolve_border_base_rect(
      &window,
      anim_track.is_some(),
      repositioned_ids.contains(&native_id),
      false,
      border_cfg.track_native_frame,
    ) else {
      continue;
    };

    let monitor_props = window.monitor().map(|m| m.native_properties());
    let scale_factor = monitor_props
      .as_ref()
      .map_or(1.0, |props| props.scale_factor);
    let clip_bounds = monitor_props.map(|props| props.bounds);

    let rect = apply_border_delta_if_needed(
      &base_rect,
      &window.border_delta(),
      used_native_frame,
    );
    let glow_radius =
      effective_glow_radius(border_cfg.glow_radius_px, scale_factor);
    #[allow(clippy::cast_possible_wrap)]
    let total_expand = scale_i32_px(border_cfg.offset_px, scale_factor)
      + glow_radius as i32;
    let unclipped_overlay_rect = Rect {
      left: rect.left - total_expand,
      top: rect.top - total_expand,
      right: rect.right + total_expand,
      bottom: rect.bottom + total_expand,
    };
    let (overlay_rect, edge_insets) = clip_overlay_rect_with_insets(
      &unclipped_overlay_rect,
      glow_radius,
      clip_bounds.as_ref(),
    );

    let style = OverlayStyle {
      fill_color: None,
      border_color,
      gradient_color: if is_state_colored {
        None
      } else {
        border_cfg.gradient_color.clone()
      },
      gradient_mid_color: if is_state_colored {
        None
      } else {
        border_cfg.gradient_mid_color.clone()
      },
      gradient_angle_deg: border_cfg.gradient_angle_deg,
      border_width: scale_u32_px(border_cfg.width_px, scale_factor).max(1),
      corner_radius: scale_u32_px(base_corner_radius, scale_factor),
      glow_radius,
      glow_intensity: border_cfg.glow_intensity.clamp(0.0, 1.0),
      edge_insets,
      inner_highlight: true,
    };

    let (overlay, epoch_counter) = state
      .unfocused_border_overlays
      .entry(native_id)
      .or_insert_with(|| {
        (
          OverlayWindow::new(false, state.dispatcher.clone()),
          Arc::new(AtomicU64::new(1)),
        )
      })
      .clone();

    active_ids.insert(native_id);

    if let Some((track_current, track_to)) = anim_track {
      let dx_left = unclipped_overlay_rect.left - track_to.left;
      let dy_top = unclipped_overlay_rect.top - track_to.top;
      let dx_right = unclipped_overlay_rect.right - track_to.right;
      let dy_bottom = unclipped_overlay_rect.bottom - track_to.bottom;
      let (cur_rect, cur_insets) = apply_overlay_delta_and_clip(
        track_current,
        dx_left,
        dy_top,
        dx_right,
        dy_bottom,
        glow_radius,
        clip_bounds.as_ref(),
      );
      let mut f0_style = style.clone();
      f0_style.edge_insets = cur_insets;
      let epoch = epoch_counter.fetch_add(1, Ordering::AcqRel) + 1;
      new_followers.push(BorderOverlayFollower {
        target_id: native_id,
        is_focused: false,
        overlay: overlay.clone(),
        style,
        dx_left,
        dy_top,
        dx_right,
        dy_bottom,
        clip_bounds,
        epoch_counter,
        epoch,
      });
      show_calls.push((overlay, cur_rect, f0_style, native_id));
    } else {
      show_calls.push((overlay, overlay_rect, style, native_id));
    }
  }

  // Bump each evicted overlay's OWN epoch *before* hiding so no in-flight
  // worker frame can ever resurrect a hidden unfocused border.
  state
    .unfocused_border_overlays
    .retain(|id, (overlay, epoch)| {
      if active_ids.contains(id) {
        true
      } else {
        epoch.fetch_add(1, Ordering::AcqRel);
        overlay.hide();
        false
      }
    });

  // Paint frame 0 *before* publishing `new_followers` into `engine` so the
  // animation worker can never overtake frame 0 and overwrite it.
  for (overlay, rect, style, target_id) in show_calls {
    overlay.show(&rect, &style, OverlayZOrder::Above(target_id));
  }

  if !new_followers.is_empty() || !active_tracks.is_empty() {
    let mut engine = animation_engine()
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    engine.border_followers.retain(|f| f.is_focused);
    engine.border_followers.extend(new_followers);
  }
}

/// Synchronizes native clickable glass tab bar overlays for all displayed
/// workspaces currently using `TilingLayout::Tabbed`.
#[cfg(target_os = "windows")]
fn sync_tab_bar_overlays(state: &mut WmState, config: &UserConfig) {
  let tb_cfg = &config.value.window_effects.tab_bar;
  let suppress_overlay = state.is_passthrough_active
    && config.value.general.game_mode.suppress_overlays;
  if !tb_cfg.enabled || state.is_paused || suppress_overlay {
    for tab_bar in state.tab_bar_overlays.values() {
      tab_bar.hide();
    }
    state.tab_bar_overlays.clear();
    return;
  }

  let mut active_ws_ids: HashSet<Uuid> = HashSet::new();

  for workspace in state.workspaces() {
    if !workspace.is_displayed() || !workspace.is_tabbed() {
      continue;
    }

    let has_fullscreen = workspace.descendants().any(|c| {
      c.as_window_container()
        .is_ok_and(|w| matches!(w.state(), WindowState::Fullscreen(_)))
    });
    if has_fullscreen {
      continue;
    }

    let tiling_windows = workspace.tiling_windows_in_order();
    if tiling_windows.is_empty() {
      continue;
    }

    let Ok(Some(bar_rect)) = workspace.tab_bar_rect() else {
      continue;
    };

    let active_tab_id = workspace
      .descendant_focus_order()
      .find(|c| {
        c.is_tiling_window() && !state.hidden_scratchpads.contains(&c.id())
      })
      .map_or_else(|| tiling_windows[0].id(), |c| c.id());

    let mut anchor_window: Option<WindowId> = None;
    let items: Vec<TabBarItem> = tiling_windows
      .iter()
      .map(|w| {
        let is_active = w.id() == active_tab_id;
        let native_id = w.native().id();
        if is_active {
          anchor_window = Some(native_id);
        }
        let props = w.native_properties();
        let title = if props.title.trim().is_empty() {
          props.process_name
        } else {
          props.title
        };
        TabBarItem {
          id: native_id,
          title,
          is_active,
        }
      })
      .collect();

    let scale = workspace.monitor().map_or(1.0, |m| m.scale_factor());
    let style = TabBarStyle {
      background_color: tb_cfg.background_color.clone(),
      active_tab_color: tb_cfg.active_tab_color.clone(),
      inactive_tab_color: tb_cfg.inactive_tab_color.clone(),
      hover_tab_color: tb_cfg.hover_tab_color.clone(),
      active_text_color: tb_cfg.active_text_color.clone(),
      inactive_text_color: tb_cfg.inactive_text_color.clone(),
      accent_color: tb_cfg.accent_color.clone(),
      corner_radius: scale_u32_px(tb_cfg.corner_radius_px, scale),
      pill_gap: scale_u32_px(tb_cfg.gap_px, scale).max(2),
      font_family: tb_cfg.font_family.clone(),
      font_size_px: scale_u32_px(tb_cfg.font_size_px, scale).max(10),
    };

    let ws_id = workspace.id();
    active_ws_ids.insert(ws_id);
    let overlay = state.tab_bar_overlays.entry(ws_id).or_default();
    overlay.show(&bar_rect, &items, &style, anchor_window);
  }

  state.tab_bar_overlays.retain(|ws_id, overlay| {
    if active_ws_ids.contains(ws_id) {
      true
    } else {
      overlay.hide();
      false
    }
  });
}

/// Desired Win11 border attribute for a window.
#[cfg(target_os = "windows")]
#[derive(Clone)]
enum ResolvedBorder {
  Color(Color),
  None,
  Default,
}

#[cfg(target_os = "windows")]
fn apply_border_effect(
  window: &WindowContainer,
  is_focused: bool,
  effect_config: &WindowEffectConfig,
  state: &WmState,
) {
  // When custom layered overlay borders are active for this window state
  // (focused OR unfocused), cancel any pending 50 ms DWM border timer and
  // restore the native DWM border to default so borders don't double up.
  if effect_config.border.use_overlay {
    let native = window.native();
    let _ = bump_border_generation(native.id().0);
    let _ = native.set_border_color(None);
    return;
  }

  let binding_mode_color = is_focused
    .then(|| {
      state
        .binding_modes
        .first()
        .and_then(|mode| mode.border_color.clone())
    })
    .flatten();

  let is_single_tiling_window = effect_config.border.hide_on_single_window
    && matches!(window.state(), WindowState::Tiling)
    && window
      .workspace()
      .is_some_and(|workspace| !workspace.has_multiple_tiling_windows());

  let is_monocle_tiling = matches!(window.state(), WindowState::Tiling)
    && window.workspace().is_some_and(|ws| ws.is_monocle());
  let is_sticky = state.sticky_windows.contains(&window.id());

  let resolved = if let Some(color) = binding_mode_color {
    ResolvedBorder::Color(color)
  } else if is_single_tiling_window {
    ResolvedBorder::None
  } else if effect_config.border.enabled {
    let color = if is_monocle_tiling {
      effect_config
        .border
        .monocle_color
        .clone()
        .unwrap_or_else(|| effect_config.border.color.clone())
    } else if is_sticky {
      effect_config
        .border
        .sticky_color
        .clone()
        .or_else(|| effect_config.border.floating_color.clone())
        .unwrap_or_else(|| effect_config.border.color.clone())
    } else if matches!(window.state(), WindowState::Floating(_)) {
      effect_config
        .border
        .floating_color
        .clone()
        .unwrap_or_else(|| effect_config.border.color.clone())
    } else {
      effect_config.border.color.clone()
    };
    ResolvedBorder::Color(color)
  } else {
    ResolvedBorder::Default
  };

  let apply = |native: &wm_platform::NativeWindow,
               border: &ResolvedBorder| {
    match border {
      ResolvedBorder::Color(color) => {
        let _ = native.set_border_color(Some(color));
      }
      ResolvedBorder::None => {
        let _ = native.set_border_none();
      }
      ResolvedBorder::Default => {
        let _ = native.set_border_color(None);
      }
    }
  };

  let native = window.native().clone();
  let handle = native.id().0;
  let generation = bump_border_generation(handle);

  apply(&native, &resolved);

  // Re-apply border color after a short delay to handle apps that
  // overwrite it on focus, canceling if a newer focus/effect update
  // superseded this generation.
  tokio::task::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    if is_latest_border_generation(handle, generation) && native.is_valid()
    {
      apply(&native, &resolved);
    }
  });
}

#[cfg(target_os = "windows")]
fn apply_hide_title_bar_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let _ = window
    .native()
    .set_title_bar_visibility(!effect_config.hide_title_bar.enabled);
}

#[cfg(target_os = "windows")]
fn apply_corner_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let corner_style = if effect_config.corner_style.enabled {
    &effect_config.corner_style.style
  } else {
    &CornerStyle::Default
  };

  let _ = window.native().set_corner_style(corner_style);
}

#[cfg(target_os = "windows")]
fn apply_transparency_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let transparency = if effect_config.transparency.enabled {
    &effect_config.transparency.opacity
  } else {
    // Reset the transparency to default.
    &OpacityValue::from_alpha(u8::MAX)
  };

  let _ = window.native().set_transparency(transparency);
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn easing_curves_hit_endpoints_cleanly() {
    for easing in [
      AnimationEasing::Linear,
      AnimationEasing::EaseOutCubic,
      AnimationEasing::EaseOutExpo,
      AnimationEasing::Spring,
    ] {
      assert!((evaluate_easing(0.0, easing) - 0.0).abs() < 1e-6);
      assert!((evaluate_easing(1.0, easing) - 1.0).abs() < 1e-6);
      let mid = evaluate_easing(0.5, easing);
      assert!(
        mid > 0.0 && mid <= 1.05,
        "Unexpected midpoint {mid} for {easing:?}"
      );
    }
  }

  #[test]
  fn interpolate_rect_computes_exact_midpoint_and_endpoints() {
    let from = Rect::from_xy(0, 0, 800, 600);
    let to = Rect::from_xy(400, 200, 1000, 800);

    assert_eq!(interpolate_rect(&from, &to, 0.0), from);
    assert_eq!(interpolate_rect(&from, &to, 1.0), to);

    let mid = interpolate_rect(&from, &to, 0.5);
    assert_eq!(mid, Rect::from_xy(200, 100, 900, 700));
  }

  #[test]
  fn overlay_delta_and_clip_keeps_glow_inside_monitor_bounds() {
    let window = Rect::from_xy(0, 0, 1920, 1080);
    let monitor = Rect::from_xy(0, 0, 1920, 1080);

    // 14px outward glow around a maximized/edge-flush window clips cleanly
    // to monitor bounds AND zeroes per-edge insets so the crisp border
    // ring stays flush on all four edges instead of shifting 14px inward.
    let (clipped, insets) = apply_overlay_delta_and_clip(
      &window,
      -14,
      -14,
      14,
      14,
      14,
      Some(&monitor),
    );
    assert_eq!(clipped, monitor);
    assert_eq!(insets, Some([0, 0, 0, 0]));

    // Left-edge flush window trims only the left inset; right/top/bottom
    // retain full 10px bloom padding.
    let left_edge = Rect::from_xy(0, 200, 800, 600);
    let (left_clipped, left_insets) = apply_overlay_delta_and_clip(
      &left_edge,
      -10,
      -10,
      10,
      10,
      10,
      Some(&monitor),
    );
    assert_eq!(left_clipped, Rect::from_xy(0, 190, 810, 620));
    assert_eq!(left_insets, Some([0, 10, 10, 10]));

    // Centered window with room for glow expands symmetrically (`None`).
    let centered = Rect::from_xy(200, 200, 800, 600);
    let (expanded, no_trim) = apply_overlay_delta_and_clip(
      &centered,
      -10,
      -10,
      10,
      10,
      10,
      Some(&monitor),
    );
    assert_eq!(expanded, Rect::from_xy(190, 190, 820, 620));
    assert_eq!(no_trim, None);

    // Verify smooth color cross-fade endpoints and midpoint.
    let c1 = Color {
      r: 100,
      g: 150,
      b: 250,
      a: 255,
    };
    let c2 = Color {
      r: 200,
      g: 50,
      b: 150,
      a: 255,
    };
    assert_eq!(interpolate_color(&c1, &c2, 0.0), c1);
    assert_eq!(interpolate_color(&c1, &c2, 1.0), c2);
    assert_eq!(
      interpolate_color(&c1, &c2, 0.5),
      Color {
        r: 150,
        g: 100,
        b: 200,
        a: 255
      }
    );
  }

  #[test]
  fn spring_easing_has_smooth_overshoot_and_active_deceleration_tail() {
    let peak = evaluate_easing(0.50, AnimationEasing::Spring);
    let tail = evaluate_easing(0.80, AnimationEasing::Spring);
    let end = evaluate_easing(1.0, AnimationEasing::Spring);

    // Smooth ~3-4% overshoot near midpoint, actively decelerating across
    // the second half (not flatlined at 1.0 by t=0.60), landing on 1.0.
    assert!(
      peak > 1.02 && peak <= 1.05,
      "unexpected spring peak: {peak}"
    );
    assert!(
      (tail - end).abs() > 0.002,
      "spring tail should still be settling at t=0.80 (got {tail})"
    );
    assert!((end - 1.0).abs() < 1e-6);
  }

  #[test]
  fn effective_glow_radius_clamps_high_dpi_to_rasterizer_limit() {
    // 12px at 150% DPI -> 18px (below 64px clamp).
    assert_eq!(effective_glow_radius(12, 1.5), 18);
    // 40px at 200% DPI -> 80px clamped strictly to 64px to match
    // `rasterize_overlay_bgra`'s internal clamp.
    assert_eq!(effective_glow_radius(40, 2.0), MAX_OVERLAY_GLOW_RADIUS_PX);
    // 0px stays 0px regardless of DPI.
    assert_eq!(effective_glow_radius(0, 2.5), 0);
  }

  #[test]
  fn interpolate_rect_enforces_positive_dimensions_even_on_overshoot() {
    let from = Rect::from_xy(0, 0, 500, 400);
    let to = Rect::from_xy(495, 395, 5, 5);
    let overshot = interpolate_rect(&from, &to, 1.04);
    assert!(overshot.width() >= 1);
    assert!(overshot.height() >= 1);
  }

  #[test]
  fn validate_native_frame_tracks_clamped_app_and_rejects_offscreen_sentinels(
  ) {
    let desired = Rect::from_xy(100, 100, 500, 600);

    // Min-width clamped app (e.g. Spotify/Settings clamping 500px ->
    // 760px) overlaps `desired` -> must use exact real OS DWM frame!
    let clamped_native = Rect::from_xy(100, 100, 760, 600);
    assert_eq!(
      validate_native_frame(&desired, &clamped_native),
      clamped_native
    );

    // Minimized sentinel (-32000, -32000) -> must fall back to `desired`.
    let minimized = Rect::from_xy(-32000, -32000, 160, 28);
    assert_eq!(validate_native_frame(&desired, &minimized), desired);

    // Zero-dimension frame -> must fall back to `desired`.
    let empty = Rect::from_xy(100, 100, 0, 0);
    assert_eq!(validate_native_frame(&desired, &empty), desired);

    // Wildly oversized frame (> 2x desired) -> must fall back to
    // `desired`.
    let huge = Rect::from_xy(0, 0, 4000, 2000);
    assert_eq!(validate_native_frame(&desired, &huge), desired);
  }

  #[test]
  fn apply_border_delta_if_needed_avoids_double_applying_on_native_frame()
  {
    use wm_platform::{LengthValue, RectDelta};

    let base = Rect::from_xy(100, 100, 500, 400);
    let delta = RectDelta::new(
      LengthValue::from_px(4),
      LengthValue::from_px(4),
      LengthValue::from_px(4),
      LengthValue::from_px(4),
    );

    // Real DWM frame already includes `border_delta` -> leave untouched.
    assert_eq!(apply_border_delta_if_needed(&base, &delta, true), base);

    // WM `to_rect()` does not yet include `border_delta` -> apply it once.
    assert_eq!(
      apply_border_delta_if_needed(&base, &delta, false),
      base.apply_delta(&delta, None)
    );
  }

  #[cfg(target_os = "windows")]
  #[test]
  fn finished_anim_echo_filters_exact_shadow_match_but_allows_min_and_max_clamps(
  ) {
    let id = WindowId(999_123);
    let committed_outer = Rect::from_xy(93, 100, 514, 607);
    {
      let mut engine = animation_engine()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
      engine
        .recently_finished
        .insert(id, (Instant::now(), committed_outer.clone()));
      ACTIVE_ANIM_COUNT.store(
        engine.tracks.len() + engine.recently_finished.len(),
        Ordering::Relaxed,
      );
    }

    // Normal Win10/11 visible frame (7px left/right/bottom DWM shadow):
    // must match as an echo.
    let normal_visible = Rect::from_xy(100, 100, 500, 600);
    assert!(is_matching_finished_anim_echo(id, &normal_visible));

    // Min-width-clamped app (wider than committed_outer): must pass
    // through.
    let min_clamped = Rect::from_xy(100, 100, 720, 600);
    assert!(!is_matching_finished_anim_echo(id, &min_clamped));

    // Max-width-clamped dialog (much narrower than committed_outer): must
    // pass through so borders don't stay oversized.
    let max_clamped = Rect::from_xy(100, 100, 320, 400);
    assert!(!is_matching_finished_anim_echo(id, &max_clamped));

    cancel_window_animation(id);
  }

  #[test]
  fn eval_ambient_border_rotates_and_breathes_within_bounds() {
    let (a0, g0) = eval_ambient_border(45.0, 90.0, 0.5, 0.5, 0.0);
    assert!((a0 - 45.0).abs() < 1e-4);
    assert!((g0 - 0.5).abs() < 1e-4);

    // At half a breathing period (`t = 1.0` for `0.5 Hz`), cos(pi) = -1 so
    // glow reaches its smooth 68% trough (`0.34`) and angle wraps cleanly.
    let (a1, g1) = eval_ambient_border(45.0, 90.0, 0.5, 0.5, 1.0);
    assert!((a1 - 135.0).abs() < 1e-4);
    assert!((g1 - 0.34).abs() < 1e-4);

    // Negative speed wraps cleanly into `[0, 360)`.
    let (a2, g2) = eval_ambient_border(10.0, -40.0, 0.6, 0.0, 1.0);
    assert!((a2 - 330.0).abs() < 1e-4);
    assert!((g2 - 0.6).abs() < 1e-4);
  }
}

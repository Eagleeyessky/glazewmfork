use std::time::Duration;

use wm_platform::Rect;

/// Default damping ratio for tactile, lightly-underdamped spring motion
/// (~2.5% smooth settle overshoot, zero harsh bounce).
const SPRING_ZETA: f64 = 0.76;

/// Settling threshold in pixels for position convergence.
const POS_EPSILON_PX: f64 = 0.45;

/// Settling threshold in pixels/sec for velocity convergence.
const VEL_EPSILON_PX_S: f64 = 12.0;

/// Exact analytical 1D damped harmonic oscillator
/// (`x'' + 2*zeta*omega*x' + omega^2*(x - target) = 0`) preserving
/// continuous position and velocity across arbitrary framerates
/// (60–360+ Hz) and mid-flight retargets.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpringAxis {
  pub pos: f64,
  pub vel: f64,
  pub target: f64,
}

impl SpringAxis {
  #[must_use]
  pub(crate) fn new(start: f64, target: f64) -> Self {
    Self {
      pos: start,
      vel: 0.0,
      target,
    }
  }

  /// Updates the spring's target while keeping live `(pos, vel)` intact
  /// for C1-continuous velocity-preserving mid-flight retargeting.
  pub(crate) fn retarget(&mut self, new_target: f64) {
    self.target = new_target;
  }

  /// Advances the oscillator analytically by `dt_secs` with natural
  /// angular frequency `omega` (rad/s) and damping ratio `zeta` (`0 < zeta
  /// < 1`).
  ///
  /// Because this uses the closed-form solution of the damped harmonic
  /// ODE, it is unconditionally stable for any `dt_secs` and 100%
  /// framerate- independent across 60 Hz, 144 Hz, 240 Hz, and 360 Hz
  /// displays.
  pub(crate) fn step(&mut self, dt_secs: f64, omega: f64, zeta: f64) {
    if dt_secs <= 0.0 || !dt_secs.is_finite() {
      return;
    }

    let u0 = self.pos - self.target;
    let v0 = self.vel;
    if u0.abs() < POS_EPSILON_PX && v0.abs() < VEL_EPSILON_PX_S {
      self.pos = self.target;
      self.vel = 0.0;
      return;
    }

    let damping = zeta.clamp(0.1, 0.999);
    let freq = omega.clamp(4.0, 120.0);
    let damped_freq = freq * (1.0 - damping * damping).sqrt();
    let decay = (-damping * freq * dt_secs).exp();
    let (sin_wt, cos_wt) = (damped_freq * dt_secs).sin_cos();

    let coeff_a = u0;
    let coeff_b = (v0 + damping * freq * u0) / damped_freq;

    let disp = decay * (coeff_a * cos_wt + coeff_b * sin_wt);
    let next_vel = decay
      * ((coeff_b * damped_freq - coeff_a * damping * freq) * cos_wt
        - (coeff_a * damped_freq + coeff_b * damping * freq) * sin_wt);

    self.pos = self.target + disp;
    self.vel = next_vel;
  }

  #[must_use]
  pub(crate) fn is_settled(&self) -> bool {
    (self.pos - self.target).abs() < POS_EPSILON_PX
      && self.vel.abs() < VEL_EPSILON_PX_S
  }
}

/// Stateful 4-edge (`left`, `top`, `right`, `bottom`) spring physics
/// container for windows, focus border glides, and drag previews.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpringRect {
  pub left: SpringAxis,
  pub top: SpringAxis,
  pub right: SpringAxis,
  pub bottom: SpringAxis,
  pub omega: f64,
  pub zeta: f64,
}

impl SpringRect {
  /// Derives a natural angular frequency `omega` from a target settling
  /// `duration` so the spring settles cleanly around `duration` while
  /// feeling responsive across all user-configured `duration_ms` values.
  #[must_use]
  pub(crate) fn omega_for_duration(duration: Duration) -> f64 {
    let secs = duration.as_secs_f64().clamp(0.05, 1.5);
    // `exp(-zeta * omega * T) ≈ 0.015` => `omega ≈ 4.2 / (zeta * T)`.
    (4.2 / (SPRING_ZETA * secs)).clamp(6.0, 95.0)
  }

  #[must_use]
  pub(crate) fn new(from: &Rect, to: &Rect, duration: Duration) -> Self {
    Self {
      left: SpringAxis::new(f64::from(from.left), f64::from(to.left)),
      top: SpringAxis::new(f64::from(from.top), f64::from(to.top)),
      right: SpringAxis::new(f64::from(from.right), f64::from(to.right)),
      bottom: SpringAxis::new(
        f64::from(from.bottom),
        f64::from(to.bottom),
      ),
      omega: Self::omega_for_duration(duration),
      zeta: SPRING_ZETA,
    }
  }

  /// Retargets all four edges to `new_to` while preserving exact live
  /// velocities across all four axes.
  pub(crate) fn retarget(&mut self, new_to: &Rect, duration: Duration) {
    self.omega = Self::omega_for_duration(duration);
    self.left.retarget(f64::from(new_to.left));
    self.top.retarget(f64::from(new_to.top));
    self.right.retarget(f64::from(new_to.right));
    self.bottom.retarget(f64::from(new_to.bottom));
  }

  /// Advances all four edge springs by `dt` seconds.
  pub(crate) fn step(&mut self, dt_secs: f64) {
    self.left.step(dt_secs, self.omega, self.zeta);
    self.top.step(dt_secs, self.omega, self.zeta);
    self.right.step(dt_secs, self.omega, self.zeta);
    self.bottom.step(dt_secs, self.omega, self.zeta);
  }

  /// Snaps all four axes cleanly to their exact targets with zero
  /// velocity.
  pub(crate) fn snap_to_target(&mut self) {
    for axis in [
      &mut self.left,
      &mut self.top,
      &mut self.right,
      &mut self.bottom,
    ] {
      axis.pos = axis.target;
      axis.vel = 0.0;
    }
  }

  #[must_use]
  pub(crate) fn is_settled(&self) -> bool {
    self.left.is_settled()
      && self.top.is_settled()
      && self.right.is_settled()
      && self.bottom.is_settled()
  }

  /// Converts the current continuous spring state to a valid screen `Rect`
  /// with strictly positive width and height (`>= 1`).
  #[must_use]
  #[allow(clippy::cast_possible_truncation)]
  pub(crate) fn to_rect(self) -> Rect {
    let left = self.left.pos.round() as i32;
    let top = self.top.pos.round() as i32;
    let right = (self.right.pos.round() as i32).max(left + 1);
    let bottom = (self.bottom.pos.round() as i32).max(top + 1);
    Rect {
      left,
      top,
      right,
      bottom,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn spring_axis_is_framerate_independent_between_60hz_and_240hz() {
    let omega = SpringRect::omega_for_duration(Duration::from_millis(160));
    let mut s60 = SpringAxis::new(0.0, 1000.0);
    let mut s240 = SpringAxis::new(0.0, 1000.0);

    // Advance both for the exact same total elapsed time (100 ms):
    // 6 frames at 60 Hz vs 24 frames at 240 Hz.
    for _ in 0..6 {
      s60.step(0.100 / 6.0, omega, SPRING_ZETA);
    }
    for _ in 0..24 {
      s240.step(0.100 / 24.0, omega, SPRING_ZETA);
    }

    assert!(
      (s60.pos - s240.pos).abs() < 1e-6,
      "pos diverged: 60Hz={} vs 240Hz={}",
      s60.pos,
      s240.pos
    );
    assert!(
      (s60.vel - s240.vel).abs() < 1e-4,
      "vel diverged: 60Hz={} vs 240Hz={}",
      s60.vel,
      s240.vel
    );
  }

  #[test]
  fn spring_rect_preserves_momentum_on_mid_flight_retarget() {
    let start = Rect::from_xy(0, 0, 800, 600);
    let first_target = Rect::from_xy(800, 0, 800, 600);
    let reversed_target = Rect::from_xy(100, 0, 800, 600);
    let dur = Duration::from_millis(160);

    let mut spring = SpringRect::new(&start, &first_target, dur);
    // Step 40 ms toward `first_target` so the spring builds strong +X vel.
    spring.step(0.040);
    let vel_before = spring.left.vel;
    let pos_before = spring.left.pos;
    assert!(
      vel_before > 1000.0,
      "expected positive velocity, got {vel_before}"
    );

    // Retarget mid-flight back toward `reversed_target`: velocity and
    // position must remain continuous (no reset to 0!).
    spring.retarget(&reversed_target, dur);
    assert!((spring.left.pos - pos_before).abs() < 1e-9);
    assert!((spring.left.vel - vel_before).abs() < 1e-9);

    // Over the next 5 ms, inertia briefly carries it forward before
    // curving smoothly back toward `reversed_target`.
    spring.step(0.005);
    assert!(spring.left.pos > pos_before);

    // After sufficient time, settles cleanly onto exact `reversed_target`.
    for _ in 0..80 {
      spring.step(0.008);
    }
    assert!(spring.is_settled());
    spring.snap_to_target();
    assert_eq!(spring.to_rect(), reversed_target);
  }

  #[test]
  fn spring_axis_stays_stable_under_large_dt_spike() {
    let omega = SpringRect::omega_for_duration(Duration::from_millis(140));
    let mut axis = SpringAxis::new(0.0, 500.0);
    // Simulate a 2-second sleep/UAC stall in one single tick.
    axis.step(2.0, omega, SPRING_ZETA);
    assert!(axis.pos.is_finite());
    assert!(axis.vel.is_finite());
    assert!(axis.is_settled());
  }
}

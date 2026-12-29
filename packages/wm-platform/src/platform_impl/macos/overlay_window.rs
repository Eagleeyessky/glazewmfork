use crate::{Dispatcher, OverlayStyle, OverlayZOrder, Rect};

/// macOS no-op stub for [`crate::OverlayWindow`].
#[derive(Clone)]
pub(crate) struct OverlayWindow;

impl OverlayWindow {
  /// Creates a no-op overlay window stub on macOS.
  pub(crate) fn new(_topmost: bool, _dispatcher: Dispatcher) -> Self {
    Self
  }

  /// No-op on macOS.
  #[allow(clippy::unused_self)]
  pub(crate) fn show(
    &self,
    _rect: &Rect,
    _style: &OverlayStyle,
    _z_order: OverlayZOrder,
  ) {
  }

  /// No-op on macOS.
  #[allow(clippy::unused_self)]
  pub(crate) fn ensure_z_order(&self, _z_order: OverlayZOrder) {}

  /// No-op on macOS.
  #[allow(clippy::unused_self)]
  pub(crate) fn hide(&self) {}
}

/// Fallback frame pacing sleep on macOS.
pub(crate) fn dwm_flush() {
  std::thread::sleep(std::time::Duration::from_millis(8));
}

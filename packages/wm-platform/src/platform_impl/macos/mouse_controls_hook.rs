use tokio::sync::mpsc;

use crate::{
  Dispatcher, MouseControlEvent, MouseControlModifiers, WindowId,
};

/// No-op macOS stub for [`crate::MouseControlsHook`].
pub(crate) struct MouseControlsHook;

impl MouseControlsHook {
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn new(
    _enabled: bool,
    _modifiers: MouseControlModifiers,
    _event_tx: mpsc::UnboundedSender<MouseControlEvent>,
    _dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    Ok(Self)
  }

  #[allow(clippy::unnecessary_wraps, clippy::unused_self)]
  pub(crate) fn update(
    &mut self,
    _enabled: bool,
    _modifiers: MouseControlModifiers,
  ) -> crate::Result<()> {
    Ok(())
  }
}

pub(crate) fn suppress_modifier_menu() {}

pub(crate) fn update_mouse_control_targets(
  _move_targets: impl IntoIterator<Item = WindowId>,
  _resize_targets: impl IntoIterator<Item = WindowId>,
) {
}

use tokio::sync::mpsc;

use crate::{Rect, TabBarItem, TabBarStyle, WindowId};

/// No-op macOS stub for [`crate::TabBarOverlay`].
#[derive(Clone, Default)]
pub(crate) struct TabBarOverlay;

impl TabBarOverlay {
  pub(crate) fn new() -> Self {
    Self
  }

  #[allow(clippy::unused_self)]
  pub(crate) fn show(
    &self,
    _rect: &Rect,
    _items: &[TabBarItem],
    _style: &TabBarStyle,
    _anchor_window: Option<WindowId>,
  ) {
  }

  #[allow(clippy::unused_self)]
  pub(crate) fn hide(&self) {}
}

pub(crate) fn subscribe_tab_bar_clicks(
) -> mpsc::UnboundedReceiver<WindowId> {
  let (_tx, rx) = mpsc::unbounded_channel();
  rx
}

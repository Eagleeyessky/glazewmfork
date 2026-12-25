use serde::{Deserialize, Serialize};

/// System backdrop material style of a window's frame.
///
/// # Platform-specific
///
/// Only has an effect on Windows 11 (build 22621+).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackdropStyle {
  #[default]
  Auto,
  None,
  Mica,
  Acrylic,
  Tabbed,
}

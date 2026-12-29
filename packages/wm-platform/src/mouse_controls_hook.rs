use tokio::sync::mpsc;

use crate::{platform_impl, Dispatcher, Point, WindowId};

/// Bitmask flags for exact modifier matching in [`MouseControlsHook`].
pub(crate) const MOD_ALT: u8 = 0b0001;
pub(crate) const MOD_WIN: u8 = 0b0010;
pub(crate) const MOD_CTRL: u8 = 0b0100;
pub(crate) const MOD_SHIFT: u8 = 0b1000;

/// Modifier keys required to trigger modifier + mouse drag/resize.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MouseControlModifiers {
  pub alt: bool,
  pub win: bool,
  pub ctrl: bool,
  pub shift: bool,
}

impl MouseControlModifiers {
  /// Converts this modifier combination into a compact bitmask.
  #[must_use]
  pub const fn to_bits(self) -> u8 {
    let mut bits = 0u8;
    if self.alt {
      bits |= MOD_ALT;
    }
    if self.win {
      bits |= MOD_WIN;
    }
    if self.ctrl {
      bits |= MOD_CTRL;
    }
    if self.shift {
      bits |= MOD_SHIFT;
    }
    bits
  }
}

/// Returns `true` iff the pressed modifier bitmask matches `required`
/// **exactly** (rejecting extra modifiers such as `AltGr` = `Ctrl+Alt`
/// when only `Alt` is required).
#[must_use]
pub(crate) const fn modifiers_match_exact(
  required: u8,
  actual: u8,
) -> bool {
  required != 0 && actual == required
}

/// Events emitted by [`MouseControlsHook`] when modifier + mouse controls
/// intercept a drag or resize gesture.
#[derive(Clone, Debug)]
pub enum MouseControlEvent {
  /// Modifier + Left-click intercepted to begin moving a window.
  MoveStart { position: Point },

  /// Modifier + Right-click intercepted to begin resizing a window.
  ResizeStart { position: Point },

  /// Cursor moved while an intercepted drag or resize is active.
  DragMove { position: Point },

  /// Intercepted drag or resize button was released or cancelled.
  DragEnd,
}

/// Click-swallowing low-level mouse hook for modifier + mouse window
/// move/resize controls (Hyprland/Astur-style).
pub struct MouseControlsHook {
  inner: platform_impl::MouseControlsHook,
  event_rx: mpsc::UnboundedReceiver<MouseControlEvent>,
}

impl MouseControlsHook {
  /// Creates a new `MouseControlsHook`.
  ///
  /// When `enabled` is `false`, no OS hook is installed until
  /// [`Self::update`] enables it.
  pub fn new(
    enabled: bool,
    modifiers: MouseControlModifiers,
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let inner = platform_impl::MouseControlsHook::new(
      enabled, modifiers, event_tx, dispatcher,
    )?;

    Ok(Self { inner, event_rx })
  }

  /// Updates whether the hook is enabled and which modifier combination
  /// activates it.
  ///
  /// Disabling uninstalls the underlying OS hook cleanly.
  pub fn update(
    &mut self,
    enabled: bool,
    modifiers: MouseControlModifiers,
  ) -> crate::Result<()> {
    self.inner.update(enabled, modifiers)
  }

  /// Receives the next intercepted mouse control event.
  pub async fn next_event(&mut self) -> Option<MouseControlEvent> {
    self.event_rx.recv().await
  }
}

/// Sends a harmless unassigned virtual-key mask sequence on Windows so
/// releasing `Alt` does not activate application menu bars (`SC_KEYMENU`)
/// and releasing `Win` does not open the Start Menu.
pub fn suppress_modifier_menu() {
  platform_impl::suppress_modifier_menu();
}

/// Updates the set of managed, eligible window handles that
/// [`MouseControlsHook`] is allowed to intercept on modifier + click.
///
/// Clicks over the desktop, taskbar, ignored apps, or fullscreen games
/// pass straight through to the OS untouched.
pub fn update_mouse_control_targets(
  targets: impl IntoIterator<Item = WindowId>,
) {
  platform_impl::update_mouse_control_targets(targets);
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn exact_modifier_matching_rejects_altgr_and_extra_modifiers() {
    let alt_only = MouseControlModifiers {
      alt: true,
      ..Default::default()
    }
    .to_bits();

    // Pure Alt matches.
    assert!(modifiers_match_exact(alt_only, MOD_ALT));

    // AltGr reports Ctrl + Alt on Windows -> MUST be rejected.
    assert!(!modifiers_match_exact(alt_only, MOD_ALT | MOD_CTRL));

    // Alt+Shift+Click -> MUST be rejected.
    assert!(!modifiers_match_exact(alt_only, MOD_ALT | MOD_SHIFT));

    // Alt+Win -> MUST be rejected.
    assert!(!modifiers_match_exact(alt_only, MOD_ALT | MOD_WIN));

    // Empty required mask never matches.
    assert!(!modifiers_match_exact(0, 0));
    assert!(!modifiers_match_exact(0, MOD_ALT));

    // Ctrl+Alt configured explicitly requires both and no Shift/Win.
    let ctrl_alt = MouseControlModifiers {
      ctrl: true,
      alt: true,
      ..Default::default()
    }
    .to_bits();
    assert!(modifiers_match_exact(ctrl_alt, MOD_CTRL | MOD_ALT));
    assert!(!modifiers_match_exact(ctrl_alt, MOD_ALT));
    assert!(!modifiers_match_exact(
      ctrl_alt,
      MOD_CTRL | MOD_ALT | MOD_SHIFT
    ));
  }
}

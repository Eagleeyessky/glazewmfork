use tracing::info;
use wm_common::{DisplayState, HideMethod};
use wm_platform::NativeWindow;

use crate::{
  commands::{
    general::{cancel_window_animation, clear_drag_preview_animation},
    window::unmanage_window,
  },
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_window_hidden(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    info!("Window hidden: {window}");

    #[cfg(target_os = "windows")]
    if state
      .active_mouse_control
      .as_ref()
      .is_some_and(|mc| mc.window_id == window.id())
    {
      state.active_mouse_control = None;
      clear_drag_preview_animation();
      state.drag_preview_overlay.hide();
    }
    if window.active_drag().is_some() {
      clear_drag_preview_animation();
      state.drag_preview_overlay.hide();
      window.set_active_drag(None);
    }
    cancel_window_animation(window.native().id());

    // Never unmanage a scratchpad window intentionally hidden by
    // `toggle-scratchpad` / `move-to-scratchpad` (even under `Hide` or
    // `PlaceInCorner` hide methods).
    if state.hidden_scratchpads.contains(&window.id()) {
      window.set_display_state(DisplayState::Hidden);
      return Ok(());
    }

    // Update the display state.
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Hiding
    {
      window.set_display_state(DisplayState::Hidden);
      return Ok(());
    }

    // Unmanage the window if it's not in a display state transition. Also,
    // since window events are not 100% guaranteed to be in correct order,
    // we need to ignore events where the window is not actually hidden.
    if (config.value.general.hide_method == HideMethod::PlaceInCorner
      || window.display_state() == DisplayState::Shown)
      && !window.native().is_visible().unwrap_or(false)
    {
      unmanage_window(window, state)?;
    }
  }

  Ok(())
}

use wm_common::WmEvent;

use crate::{
  commands::general::{
    clear_border_overlay_follower, clear_drag_preview_animation,
  },
  traits::WindowGetters,
  wm_state::WmState,
};

/// Pauses or unpauses the WM.
pub fn toggle_pause(state: &mut WmState) {
  let is_paused = !state.is_paused;
  state.is_paused = is_paused;

  // Hide active overlays and clear any in-flight drag state when paused;
  // redraw and restore effects on unpause.
  if is_paused {
    #[cfg(target_os = "windows")]
    {
      state.active_mouse_control = None;
    }
    for window in state.windows() {
      if window.active_drag().is_some() {
        window.set_active_drag(None);
      }
    }
    clear_border_overlay_follower();
    clear_drag_preview_animation();
    state.border_overlay.hide();
    state.drag_preview_overlay.hide();
  } else {
    state
      .pending_sync
      .queue_container_to_redraw(state.root_container.clone())
      .queue_all_effects_update();
  }

  state.emit_event(WmEvent::PauseChanged { is_paused });
}

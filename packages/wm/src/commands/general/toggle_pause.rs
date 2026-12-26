use wm_common::WmEvent;

use crate::wm_state::WmState;

/// Pauses or unpauses the WM.
pub fn toggle_pause(state: &mut WmState) {
  let is_paused = !state.is_paused;
  state.is_paused = is_paused;

  // Hide active overlays when paused; redraw and restore effects on
  // unpause.
  if is_paused {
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

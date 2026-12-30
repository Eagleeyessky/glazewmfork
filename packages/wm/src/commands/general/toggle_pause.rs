use wm_common::{WindowRuleEvent, WmEvent};

use crate::{
  commands::{
    general::{
      clear_border_overlay_follower, clear_drag_preview_animation,
    },
    window::run_window_rules,
  },
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Pauses or unpauses the WM.
#[allow(clippy::unnecessary_wraps)]
pub fn toggle_pause(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let is_paused = !state.is_paused;
  state.is_paused = is_paused;

  // Hide active overlays and clear any in-flight drag state when paused;
  // run deferred `Manage` rules, redraw, and restore effects on unpause.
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
    for (overlay, epoch) in state.unfocused_border_overlays.values() {
      epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
      overlay.hide();
    }
    for tab_bar in state.tab_bar_overlays.values() {
      tab_bar.hide();
    }
    state.drag_preview_overlay.hide();
  } else {
    let pending_ids: Vec<uuid::Uuid> =
      state.pending_manage_rule_windows.drain().collect();
    state.is_managing_window = true;
    for id in pending_ids {
      if let Some(window) = state
        .container_by_id(id)
        .and_then(|c| c.as_window_container().ok())
      {
        match run_window_rules(
          window,
          &WindowRuleEvent::Manage,
          state,
          config,
        ) {
          Ok(Some(managed)) => {
            if let Ok(dto) = managed.to_dto() {
              state.emit_event(WmEvent::WindowManaged {
                managed_window: dto,
              });
            }
          }
          Ok(None) => {}
          Err(err) => {
            // Never abort unpause (which would leave keybindings and mouse
            // hooks stranded) if a single deferred Manage rule fails.
            tracing::warn!(
              "Deferred Manage window rule failed on unpause: {err}"
            );
          }
        }
      }
    }
    state.is_managing_window = false;

    state
      .pending_sync
      .queue_container_to_redraw(state.root_container.clone())
      .queue_all_effects_update();
  }

  state.emit_event(WmEvent::PauseChanged { is_paused });
  Ok(())
}

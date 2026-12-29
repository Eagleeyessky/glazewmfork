use tracing::info;
use wm_common::{FloatingStateConfig, WindowState};

use crate::{
  commands::{
    container::move_container_within_tree, window::update_window_state,
  },
  models::{Container, Workspace},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Pins or unpins the subject window as sticky so it automatically follows
/// across workspace switches on its monitor (ideal for `PiP` videos, notes,
/// or chat windows).
pub fn toggle_sticky(
  subject_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Ok(window) = subject_container.as_window_container() else {
    return Ok(());
  };

  let window_id = window.id();
  if state.sticky_windows.remove(&window_id) {
    info!("Unpinned sticky window: {window}");
    state.pending_sync.queue_focused_effect_update();
    return Ok(());
  }

  // Convert tiling windows to always-on-top floating when pinning sticky.
  let window = if matches!(window.state(), WindowState::Floating(_)) {
    window
  } else {
    let floating_defaults =
      &config.value.window_behavior.state_defaults.floating;
    update_window_state(
      window,
      WindowState::Floating(FloatingStateConfig {
        centered: floating_defaults.centered,
        shown_on_top: true,
      }),
      state,
      config,
    )?
  };

  state.sticky_windows.insert(window.id());
  info!("Pinned sticky window: {window}");

  if let Some(workspace) = window.workspace() {
    state.pending_sync.queue_workspace_to_reorder(workspace);
  }
  state.pending_sync.queue_focused_effect_update();

  Ok(())
}

/// Moves any visible sticky windows from `from_workspace` onto
/// `to_workspace` during a workspace switch on the same monitor.
pub fn relocate_sticky_windows(
  from_workspace: &Workspace,
  to_workspace: &Workspace,
  state: &mut WmState,
) {
  if from_workspace.id() == to_workspace.id()
    || state.sticky_windows.is_empty()
  {
    return;
  }

  let sticky_children: Vec<Container> = from_workspace
    .children()
    .into_iter()
    .filter(|c| {
      state.sticky_windows.contains(&c.id())
        && !state.hidden_scratchpads.contains(&c.id())
    })
    .collect();

  for child in sticky_children {
    if let Err(err) = move_container_within_tree(
      &child,
      &to_workspace.clone().into(),
      to_workspace.child_count(),
      state,
    ) {
      tracing::warn!("Failed to relocate sticky window: {err}");
    }
  }
}

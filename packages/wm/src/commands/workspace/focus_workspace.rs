use anyhow::Context;
use tracing::info;

use super::activate_workspace;
use crate::{
  commands::{
    container::{move_container_within_tree, set_focused_descendant},
    window::relocate_sticky_windows,
    workspace::deactivate_workspace,
  },
  models::WorkspaceTarget,
  traits::CommonGetters,
  user_config::UserConfig,
  wm_state::WmState,
};

/// Focuses a workspace by a given target.
///
/// This target can be a workspace name, the most recently focused
/// workspace, the next workspace, the previous workspace, or the workspace
/// in a given direction from the currently focused workspace.
///
/// The workspace will be activated if it isn't already active.
pub fn focus_workspace(
  target: WorkspaceTarget,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_workspace = state
    .focused_container()
    .and_then(|focused| focused.workspace())
    .context("No workspace is currently focused.")?;

  let (target_workspace_name, target_workspace) =
    state.workspace_by_target(&focused_workspace, target, config)?;

  // Retrieve or activate the target workspace by its name.
  let target_workspace = match target_workspace {
    Some(_) => anyhow::Ok(target_workspace),
    _ => match target_workspace_name {
      Some(name) => {
        activate_workspace(Some(&name), None, state, config)?;

        Ok(state.workspace_by_name(&name))
      }
      _ => Ok(None),
    },
  }?;

  if let Some(target_workspace) = target_workspace {
    if target_workspace.id() == focused_workspace.id() {
      return Ok(());
    }

    info!("Focusing workspace: {target_workspace}");

    // Get the currently displayed workspace on the same monitor that the
    // workspace to focus is on.
    let displayed_workspace = target_workspace
      .monitor()
      .and_then(|monitor| monitor.displayed_workspace())
      .context("No workspace is currently displayed.")?;

    // Relocate any sticky windows pinned on `displayed_workspace` onto
    // `target_workspace` so they stay visible across workspace switches.
    relocate_sticky_windows(&displayed_workspace, &target_workspace, state);

    // Set focus to whichever visible window last had focus in workspace
    // (skipping hidden scratchpads). If the workspace has no visible
    // windows, focus the workspace itself.
    let container_to_focus = target_workspace
      .descendant_focus_order()
      .find(|c| !state.hidden_scratchpads.contains(&c.id()))
      .unwrap_or_else(|| target_workspace.clone().into());

    set_focused_descendant(&container_to_focus, None);
    state.pending_sync.queue_focus_change();

    // Display the workspace to switch focus to.
    state
      .pending_sync
      .queue_container_to_redraw(displayed_workspace)
      .queue_container_to_redraw(target_workspace.clone());

    // Get empty workspace to destroy (if one is found). A workspace whose
    // only remaining children are hidden scratchpads is considered empty;
    // relocate those hidden scratchpads to `target_workspace` first so
    // they remain toggleable without creating ghost workspaces.
    let workspace_to_destroy =
      state.workspaces().into_iter().find(|workspace| {
        !workspace.config().keep_alive
          && !workspace.is_displayed()
          && !workspace
            .children()
            .iter()
            .any(|c| !state.hidden_scratchpads.contains(&c.id()))
      });

    if let Some(workspace) = workspace_to_destroy {
      let hidden_children: Vec<_> = workspace
        .children()
        .into_iter()
        .filter(|c| state.hidden_scratchpads.contains(&c.id()))
        .collect();

      for child in hidden_children {
        let _ = move_container_within_tree(
          &child,
          &target_workspace.clone().into(),
          target_workspace.child_count(),
          state,
        );
      }

      deactivate_workspace(workspace, state)?;
    }

    // Save the currently focused workspace as recent.
    state.recent_workspace_name = Some(focused_workspace.config().name);
    state.pending_sync.queue_cursor_jump();
  }

  Ok(())
}

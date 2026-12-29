use anyhow::Context;
use uuid::Uuid;

use super::{move_container_within_tree, set_focused_descendant};
use crate::{
  commands::{
    window::relocate_sticky_windows, workspace::deactivate_workspace,
  },
  traits::CommonGetters,
  wm_state::WmState,
};

/// Focuses the container with the given ID, switching and redrawing
/// workspaces if the target resides on a different or hidden workspace.
pub fn focus_container_by_id(
  container_id: &Uuid,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let focus_target = state
    .container_by_id(*container_id)
    .context("No container with given id")?;

  let prev_workspace = state
    .focused_container()
    .and_then(|focused| focused.workspace());
  let target_workspace = focus_target.workspace();
  let displayed_workspace = target_workspace
    .as_ref()
    .and_then(CommonGetters::monitor)
    .and_then(|monitor| monitor.displayed_workspace());

  // Relocate sticky windows onto `target_workspace` *before* setting focus
  // to `focus_target`, so sticky windows follow across workspace switches
  // without hijacking focus from `focus_target`.
  if let (Some(displayed), Some(target)) =
    (&displayed_workspace, &target_workspace)
  {
    if displayed.id() != target.id() {
      relocate_sticky_windows(displayed, target, state);
    }
  }

  // Set focus to the target container.
  set_focused_descendant(&focus_target, None);
  state.pending_sync.queue_focus_change().queue_cursor_jump();

  if let Some(target_workspace) = target_workspace {
    let switched_workspace = prev_workspace
      .as_ref()
      .is_some_and(|prev| prev.id() != target_workspace.id());

    if switched_workspace {
      if let Some(displayed_workspace) = displayed_workspace {
        if displayed_workspace.id() != target_workspace.id() {
          state
            .pending_sync
            .queue_container_to_redraw(displayed_workspace)
            .queue_container_to_redraw(target_workspace.clone());
        }
      }

      if let Some(prev_workspace) = prev_workspace {
        state.recent_workspace_name = Some(prev_workspace.config().name);
      }

      // Clean up any non-displayed empty workspace that isn't kept alive,
      // relocating hidden scratchpads first so they remain toggleable.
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
    }
  }

  Ok(())
}

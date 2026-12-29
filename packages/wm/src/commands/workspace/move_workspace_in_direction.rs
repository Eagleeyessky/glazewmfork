use anyhow::Context;
use wm_common::{TilingLayout, WmEvent};
use wm_platform::{Direction, Rect};

use super::{
  activate_workspace, deactivate_workspace,
  repair_master_stack_after_removal, sort_workspaces,
};
use crate::{
  commands::container::move_container_within_tree,
  models::Workspace,
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn move_workspace_in_direction(
  workspace: &Workspace,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let origin_monitor = workspace.monitor().context("No monitor.")?;
  let target_monitor =
    state.monitor_in_direction(&origin_monitor, direction)?;

  if let Some(target_monitor) = target_monitor {
    // Ensure the origin monitor will not be left with zero workspaces if
    // this is its only workspace and no inactive workspace configs remain.
    if origin_monitor.child_count() <= 1
      && config
        .inactive_workspace_configs(&state.workspaces())
        .is_empty()
    {
      tracing::warn!(
        "Cannot move only workspace off monitor: no inactive workspace configs available."
      );
      return Ok(());
    }

    // Get currently displayed workspace on the target monitor.
    let displayed_workspace = target_monitor
      .displayed_workspace()
      .context("No displayed workspace.")?;

    move_container_within_tree(
      &workspace.clone().into(),
      &target_monitor.clone().into(),
      target_monitor.child_count(),
      state,
    )?;

    // Adapt `MasterStack` axis if moving between landscape & portrait.
    if workspace.effective_layout(config.value.window_behavior.layout)
      == TilingLayout::MasterStack
    {
      let preferred = workspace.preferred_master_direction();
      if workspace.tiling_direction() != preferred {
        workspace.set_tiling_direction(preferred);
        let _ = repair_master_stack_after_removal(workspace);
      }
    }

    let workspace_rect = workspace.to_rect()?;
    let windows = workspace
      .descendants()
      .filter_map(|descendant| descendant.as_window_container().ok());

    for window in windows {
      window.set_has_pending_dpi_adjustment(true);

      let placement = window.floating_placement();
      let clamped = Rect::from_xy(
        placement.x(),
        placement.y(),
        placement.width().min(workspace_rect.width()),
        placement.height().min(workspace_rect.height()),
      )
      .translate_to_center(&workspace_rect);
      window.set_floating_placement(clamped);
    }

    state
      .pending_sync
      .queue_cursor_jump()
      .queue_container_to_redraw(workspace.clone())
      .queue_container_to_redraw(displayed_workspace);

    match origin_monitor.child_count() {
      0 => {
        // Prevent origin monitor from having no workspaces.
        activate_workspace(None, Some(origin_monitor), state, config)?;
      }
      _ => {
        // Redraw the workspace on the origin monitor.
        state.pending_sync.queue_container_to_redraw(
          origin_monitor
            .displayed_workspace()
            .context("No displayed workspace.")?,
        );
      }
    }

    // Get empty workspace to destroy (if one is found). Cannot destroy
    // empty workspaces if they're the only workspace on the monitor.
    let workspace_to_destroy =
      target_monitor.workspaces().into_iter().find(|workspace| {
        !workspace.config().keep_alive
          && !workspace.has_children()
          && !workspace.is_displayed()
      });

    if let Some(workspace) = workspace_to_destroy {
      deactivate_workspace(workspace, state)?;
    }

    sort_workspaces(&target_monitor, config)?;

    state.emit_event(WmEvent::WorkspaceUpdated {
      updated_workspace: workspace.to_dto()?,
    });
  }

  Ok(())
}

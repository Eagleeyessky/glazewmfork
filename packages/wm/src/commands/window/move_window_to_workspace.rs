use anyhow::Context;
use tracing::info;

use crate::{
  commands::{
    container::{
      enforce_master_ratio, move_container_within_tree,
      set_focused_descendant,
    },
    window::layout_insertion_target,
    workspace::{activate_workspace, repair_master_stack_after_removal},
  },
  models::{WindowContainer, WorkspaceTarget},
  traits::{
    CommonGetters, PositionGetters, TilingSizeGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn move_window_to_workspace(
  window: WindowContainer,
  target: WorkspaceTarget,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let current_workspace = window.workspace().context("No workspace.")?;
  let current_monitor =
    current_workspace.monitor().context("No monitor.")?;

  let (target_workspace_name, target_workspace) =
    state.workspace_by_target(&current_workspace, target, config)?;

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
    if target_workspace.id() == current_workspace.id() {
      return Ok(());
    }

    // Explicitly moving a sticky window to another workspace unpins it so
    // it does not snap back on the next workspace switch.
    if state.sticky_windows.remove(&window.id()) {
      window.set_is_sticky(false);
    }

    info!(
      "Moving window to workspace: '{}'.",
      target_workspace.config().name
    );

    let target_monitor =
      target_workspace.monitor().context("No monitor.")?;

    // Since target workspace could be on a different monitor, adjustments
    // might need to be made because of DPI.
    if current_monitor
      .has_dpi_difference(&target_monitor.clone().into())?
    {
      window.set_has_pending_dpi_adjustment(true);
    }

    // Update floating placement if the window has to cross monitors.
    if target_monitor.id() != current_monitor.id() {
      window.set_floating_placement(
        window
          .floating_placement()
          .translate_to_center(&target_workspace.to_rect()?),
      );
    }

    if let WindowContainer::NonTilingWindow(window) = &window {
      window.set_insertion_target(None);
    }

    // Focus target is `None` if the window is not focused.
    let focus_target = state.focus_target_after_removal(&window);

    let focus_reset_target = if target_workspace.is_displayed() {
      None
    } else {
      target_monitor.descendant_focus_order().next()
    };

    // Update per-workspace gaps for tiling windows and insert according
    // to the destination workspace's active autotiling layout.
    if let WindowContainer::TilingWindow(tiling_window) = &window {
      tiling_window.set_gaps_config(
        target_workspace.effective_gaps(&config.value.gaps),
      );
      let (target_parent, target_index) =
        layout_insertion_target(&target_workspace, None, config)?;
      move_container_within_tree(
        &window.clone().into(),
        &target_parent,
        target_index,
        state,
      )?;
      repair_master_stack_after_removal(&current_workspace)?;
      enforce_master_ratio(&target_workspace, config);
    } else {
      move_container_within_tree(
        &window.clone().into(),
        &target_workspace.clone().into(),
        target_workspace.child_count(),
        state,
      )?;
    }

    // When moving a focused window within the tree to another workspace,
    // the target workspace will get displayed. If moving the window e.g.
    // from monitor 1 -> 2, and the target workspace is hidden on that
    // monitor, reset focus inside `target_monitor` WITHOUT shifting
    // `target_monitor` itself to index 0 of `root_container`.
    if let Some(focus_reset_target) = focus_reset_target {
      let stop_at = focus_reset_target
        .workspace()
        .map_or_else(|| focus_reset_target.clone(), Into::into);
      set_focused_descendant(&focus_reset_target, Some(&stop_at));
    }

    // Retain focus within the workspace from where the window was moved.
    if let Some(focus_target) = focus_target {
      set_focused_descendant(&focus_target, None);
      state.pending_sync.queue_focus_change();
    }

    match window {
      WindowContainer::NonTilingWindow(_) => {
        state.pending_sync.queue_container_to_redraw(window);
      }
      WindowContainer::TilingWindow(_) => {
        state
          .pending_sync
          .queue_containers_to_redraw(current_workspace.tiling_children())
          .queue_containers_to_redraw(target_workspace.tiling_children());
      }
    }

    state
      .pending_sync
      .queue_workspace_to_reorder(target_workspace);
  }

  Ok(())
}

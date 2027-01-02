use anyhow::Context;
use wm_common::{
  InvokeUpdateWorkspaceConfig, TilingDirection, TilingLayout, WmEvent,
  WorkspaceConfig,
};

use super::{
  flatten_all_splits_in_workspace, reorganize_as_master_stack,
  sort_workspaces,
};
use crate::{
  commands::container::{balance_sizes, enforce_master_ratio},
  models::Workspace,
  traits::{CommonGetters, TilingDirectionGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn update_workspace_config(
  workspace: &Workspace,
  state: &mut WmState,
  config: &UserConfig,
  new_config: &InvokeUpdateWorkspaceConfig,
) -> anyhow::Result<()> {
  let current_config = workspace.config();

  // Validate the workspace name change.
  if let Some(new_name) = &new_config.name {
    if new_name != &current_config.name
      && state.workspace_by_name(new_name).is_some()
    {
      anyhow::bail!("The workspace \"{new_name}\" already exists");
    }
  }

  // Reject non-finite master ratios so IPC callers cannot poison config.
  let sanitized_master_ratio = match new_config.master_ratio {
    Some(ratio) if ratio.is_finite() => Some(ratio.clamp(0.1, 0.9)),
    Some(_) => anyhow::bail!("master_ratio must be a finite number"),
    None => None,
  };

  let prev_layout =
    workspace.effective_layout(config.value.window_behavior.layout);

  // Update the config with the incoming values.
  let updated_config = WorkspaceConfig {
    name: new_config
      .name
      .clone()
      .unwrap_or(current_config.name.clone()),
    display_name: new_config
      .display_name
      .clone()
      .or(current_config.display_name.clone()),
    bind_to_monitor: new_config
      .bind_to_monitor
      .or(current_config.bind_to_monitor),
    keep_alive: new_config.keep_alive.unwrap_or(current_config.keep_alive),
    layout: new_config.layout.or(current_config.layout),
    master_ratio: sanitized_master_ratio.or(current_config.master_ratio),
    scrolling_column_width: current_config.scrolling_column_width,
    default_tiling_direction: current_config.default_tiling_direction,
    gaps: current_config.gaps,
  };

  let old_name = current_config.name.clone();
  let new_name_effective = updated_config.name.clone();
  workspace.set_config(updated_config);

  if old_name != new_name_effective
    && state.recent_workspace_name.as_deref() == Some(old_name.as_str())
  {
    state.recent_workspace_name = Some(new_name_effective);
  }

  let mut needs_redraw = false;

  if let Some(layout) = new_config.layout {
    workspace.set_active_layout(layout);
    if layout != TilingLayout::Monocle {
      workspace.set_prev_layout_before_monocle(None);
    }
    if layout != TilingLayout::Tabbed {
      workspace.set_prev_layout_before_tabbed(None);
    }

    if layout != prev_layout {
      match layout {
        TilingLayout::Columns => {
          workspace.set_tiling_direction(TilingDirection::Horizontal);
          flatten_all_splits_in_workspace(workspace)?;
          balance_sizes(&workspace.clone().into(), state)?;
        }
        TilingLayout::MasterStack => {
          workspace
            .set_tiling_direction(workspace.preferred_master_direction());
          reorganize_as_master_stack(workspace, config)?;
          enforce_master_ratio(workspace, config);
        }
        TilingLayout::Manual
        | TilingLayout::Dwindle
        | TilingLayout::CenteredMaster
        | TilingLayout::Grid
        | TilingLayout::Scrolling
        | TilingLayout::Tabbed
        | TilingLayout::Monocle => {}
      }

      state
        .pending_sync
        .queue_workspace_to_reorder(workspace.clone())
        .queue_focused_effect_update();
      needs_redraw = true;
    }
  }

  if let Some(ratio) = sanitized_master_ratio {
    workspace.set_active_master_ratio(ratio);
    enforce_master_ratio(workspace, config);
    needs_redraw = true;
  }

  if needs_redraw {
    state
      .pending_sync
      .queue_container_to_redraw(workspace.clone());
  }

  sort_workspaces(
    &workspace.monitor().context("No displayed workspace.")?,
    config,
  )?;

  // TODO: Re-assign bound workspaces to their respective monitors.

  state.emit_event(WmEvent::WorkspaceUpdated {
    updated_workspace: workspace.to_dto()?,
  });

  Ok(())
}

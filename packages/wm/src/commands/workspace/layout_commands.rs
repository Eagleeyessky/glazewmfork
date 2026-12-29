use anyhow::Context;
use tracing::info;
use wm_common::{TilingDirection, TilingLayout, WmEvent};

use crate::{
  commands::container::{
    balance_sizes, enforce_master_ratio, flatten_split_container,
    wrap_in_split_container,
  },
  models::{SplitContainer, TilingContainer, Workspace},
  traits::{CommonGetters, TilingDirectionGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Sets the active tiling layout of `workspace` at runtime, reorganizing
/// existing tiling containers when switching to `Columns` or `MasterStack`
/// and redrawing smoothly.
pub fn set_workspace_layout(
  workspace: &Workspace,
  layout: TilingLayout,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let prev_layout =
    workspace.effective_layout(config.value.window_behavior.layout);
  if prev_layout == layout {
    return Ok(());
  }

  info!(
    "Setting workspace '{}' layout: {:?} -> {:?}",
    workspace.config().name,
    prev_layout,
    layout
  );

  workspace.set_active_layout(layout);
  if layout != TilingLayout::Monocle {
    workspace.set_prev_layout_before_monocle(None);
  }

  match layout {
    TilingLayout::Columns => {
      workspace.set_tiling_direction(TilingDirection::Horizontal);
      flatten_all_splits_in_workspace(workspace)?;
      balance_sizes(&workspace.clone().into(), state)?;
    }
    TilingLayout::MasterStack => {
      let master_dir = workspace
        .config()
        .default_tiling_direction
        .unwrap_or(TilingDirection::Horizontal);
      workspace.set_tiling_direction(master_dir);
      reorganize_as_master_stack(workspace, config)?;
      enforce_master_ratio(workspace, config);
    }
    TilingLayout::Manual | TilingLayout::Dwindle | TilingLayout::Monocle => {
    }
  }

  state
    .pending_sync
    .queue_container_to_redraw(workspace.clone())
    .queue_workspace_to_reorder(workspace.clone())
    .queue_focused_effect_update();

  state.emit_event(WmEvent::WorkspaceUpdated {
    updated_workspace: workspace.to_dto()?,
  });

  Ok(())
}

/// Cycles `workspace` to the next layout (`Manual -> Dwindle ->
/// MasterStack -> Columns -> Monocle -> Manual`).
pub fn cycle_workspace_layout(
  workspace: &Workspace,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let current =
    workspace.effective_layout(config.value.window_behavior.layout);
  set_workspace_layout(workspace, current.next(), state, config)
}

/// Toggles `TilingLayout::Monocle` on `workspace`, restoring its previous
/// layout when toggled back off.
pub fn toggle_monocle(
  workspace: &Workspace,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let current =
    workspace.effective_layout(config.value.window_behavior.layout);

  if current == TilingLayout::Monocle {
    let restore = workspace
      .prev_layout_before_monocle()
      .filter(|&l| l != TilingLayout::Monocle)
      .unwrap_or_else(|| {
        let global = config.value.window_behavior.layout;
        if global == TilingLayout::Monocle {
          TilingLayout::Manual
        } else {
          global
        }
      });
    set_workspace_layout(workspace, restore, state, config)
  } else {
    workspace.set_prev_layout_before_monocle(Some(current));
    set_workspace_layout(workspace, TilingLayout::Monocle, state, config)
  }
}

/// Adjusts the workspace's `master_ratio` by `delta` (clamped to
/// `0.1..=0.9`) and redraws immediately if a master/stack split is active.
pub fn adjust_master_ratio(
  workspace: &Workspace,
  delta: f32,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if !delta.is_finite() {
    return Ok(());
  }

  let current =
    workspace.effective_master_ratio(config.value.window_behavior.master_ratio);
  let next = (current + delta).clamp(0.1, 0.9);
  workspace.set_active_master_ratio(next);
  enforce_master_ratio(workspace, config);

  state
    .pending_sync
    .queue_container_to_redraw(workspace.clone());

  state.emit_event(WmEvent::WorkspaceUpdated {
    updated_workspace: workspace.to_dto()?,
  });

  Ok(())
}

/// Flattens every nested `SplitContainer` inside `workspace` so all tiling
/// windows become direct siblings of the workspace.
fn flatten_all_splits_in_workspace(
  workspace: &Workspace,
) -> anyhow::Result<()> {
  loop {
    let split = workspace
      .descendants()
      .find_map(|c| c.as_split().cloned());
    match split {
      Some(split) => flatten_split_container(split)?,
      None => return Ok(()),
    }
  }
}

/// Reorganizes `workspace`'s tiling windows into a clean `[master,
/// V[stack...]]` master-stack tree when 3+ tiling windows exist.
pub(crate) fn reorganize_as_master_stack(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<()> {
  flatten_all_splits_in_workspace(workspace)?;

  let tiling_children: Vec<TilingContainer> =
    workspace.tiling_children().collect();
  if tiling_children.len() <= 2 {
    return Ok(());
  }

  let effective_gaps = workspace.effective_gaps(&config.value.gaps);
  let stack_split = SplitContainer::new(
    workspace.tiling_direction().inverse(),
    effective_gaps,
  );
  let stack_children = &tiling_children[1..];
  wrap_in_split_container(
    &stack_split,
    &workspace.clone().into(),
    stack_children,
  )?;

  // Equalize windows inside the stack column.
  let stack_panes: Vec<TilingContainer> =
    stack_split.tiling_children().collect();
  #[allow(clippy::cast_precision_loss)]
  let equal = 1.0 / (stack_panes.len().max(1) as f32);
  for pane in stack_panes {
    crate::traits::TilingSizeGetters::set_tiling_size(&pane, equal);
  }

  Ok(())
}

/// Helper to resolve the focused workspace from a subject container.
pub(crate) fn workspace_of(
  subject: &crate::models::Container,
) -> anyhow::Result<Workspace> {
  subject.workspace().context("No workspace.")
}

#[cfg(test)]
mod tests {
  use wm_common::TilingDirection;
  use wm_platform::Rect;

  use super::*;
  use crate::{
    models::{Monitor, TilingWindow},
    traits::{PositionGetters, TilingSizeGetters},
  };

  #[test]
  fn monocle_expands_all_tiling_windows_without_destroying_split_sizes() {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![w1.clone().into(), w2.clone().into()])
      .call();
    let _monitor = Monitor::mock()
      .bounds(Rect::from_xy(0, 0, 1920, 1080))
      .working_area(Rect::from_xy(0, 0, 1920, 1080))
      .workspaces(vec![ws.clone()])
      .call();

    w1.set_tiling_size(0.6);
    w2.set_tiling_size(0.4);

    // Enable Monocle: both windows resolve to the full workspace rect,
    // while preserving their underlying 0.6 / 0.4 tiling sizes.
    ws.set_active_layout(TilingLayout::Monocle);
    let ws_rect = ws.to_rect().unwrap();
    assert_eq!(w1.to_rect().unwrap(), ws_rect);
    assert_eq!(w2.to_rect().unwrap(), ws_rect);
    assert!((w1.tiling_size() - 0.6).abs() < 1e-6);
    assert!((w2.tiling_size() - 0.4).abs() < 1e-6);

    // Restoring Manual restores the exact split geometry immediately.
    ws.set_active_layout(TilingLayout::Manual);
    assert!(w1.to_rect().unwrap().width() > w2.to_rect().unwrap().width());
    assert!(w1.to_rect().unwrap().width() < ws_rect.width());
  }

  #[test]
  fn layout_cycle_visits_all_five_layouts_and_wraps() {
    let mut cur = TilingLayout::Manual;
    let mut seen = vec![cur];
    for _ in 0..5 {
      cur = cur.next();
      seen.push(cur);
    }
    assert_eq!(
      seen,
      vec![
        TilingLayout::Manual,
        TilingLayout::Dwindle,
        TilingLayout::MasterStack,
        TilingLayout::Columns,
        TilingLayout::Monocle,
        TilingLayout::Manual,
      ]
    );
  }
}

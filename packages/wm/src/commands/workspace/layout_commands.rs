use anyhow::Context;
use tracing::info;
use wm_common::{
  SubscribableEvent, TilingDirection, TilingLayout, WmEvent,
};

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
  if layout != TilingLayout::Tabbed {
    workspace.set_prev_layout_before_tabbed(None);
  }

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
    .queue_container_to_redraw(workspace.clone())
    .queue_workspace_to_reorder(workspace.clone())
    .queue_focused_effect_update();

  state.emit_event_lazy(&SubscribableEvent::WorkspaceUpdated, || {
    Ok(WmEvent::WorkspaceUpdated {
      updated_workspace: workspace.to_dto()?,
    })
  })?;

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

/// Toggles `TilingLayout::Tabbed` on `workspace`, restoring its previous
/// layout when toggled back off.
pub fn toggle_tabbed(
  workspace: &Workspace,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let current =
    workspace.effective_layout(config.value.window_behavior.layout);

  if current == TilingLayout::Tabbed {
    let restore = workspace
      .prev_layout_before_tabbed()
      .filter(|&l| l != TilingLayout::Tabbed)
      .unwrap_or_else(|| {
        let global = config.value.window_behavior.layout;
        if global == TilingLayout::Tabbed {
          TilingLayout::Manual
        } else {
          global
        }
      });
    set_workspace_layout(workspace, restore, state, config)
  } else {
    workspace.set_prev_layout_before_tabbed(Some(current));
    set_workspace_layout(workspace, TilingLayout::Tabbed, state, config)
  }
}

/// Adjusts the workspace's `master_ratio` (or `scrolling_column_width` in
/// `Scrolling` layout) by `delta` and redraws immediately.
pub fn adjust_master_ratio(
  workspace: &Workspace,
  delta: f32,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if !delta.is_finite() {
    return Ok(());
  }

  let layout =
    workspace.effective_layout(config.value.window_behavior.layout);
  if layout == TilingLayout::Scrolling {
    let current = workspace.effective_scrolling_column_width(
      config.value.window_behavior.scrolling_column_width,
    );
    let next = (current + delta).clamp(0.2, 1.0);
    workspace.set_active_scrolling_column_width(next);
  } else {
    let current = workspace
      .effective_master_ratio(config.value.window_behavior.master_ratio);
    let next = (current + delta).clamp(0.1, 0.9);
    workspace.set_active_master_ratio(next);
    enforce_master_ratio(workspace, config);
  }

  state
    .pending_sync
    .queue_container_to_redraw(workspace.clone());

  state.emit_event_lazy(&SubscribableEvent::WorkspaceUpdated, || {
    Ok(WmEvent::WorkspaceUpdated {
      updated_workspace: workspace.to_dto()?,
    })
  })?;

  Ok(())
}

/// Flattens every nested `SplitContainer` inside `workspace` so all tiling
/// windows become direct siblings of the workspace.
pub(crate) fn flatten_all_splits_in_workspace(
  workspace: &Workspace,
) -> anyhow::Result<()> {
  loop {
    let split =
      workspace.descendants().find_map(|c| c.as_split().cloned());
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
  let effective_gaps = workspace.effective_gaps(&config.value.gaps);
  reorganize_as_master_stack_with_gaps(workspace, effective_gaps)
}

/// Reorganizes `workspace` into `[master, stack_split]` using the given
/// `gaps_config` (callable without `&UserConfig`, e.g. on window removal).
pub(crate) fn reorganize_as_master_stack_with_gaps(
  workspace: &Workspace,
  effective_gaps: wm_common::GapsConfig,
) -> anyhow::Result<()> {
  flatten_all_splits_in_workspace(workspace)?;

  let tiling_children: Vec<TilingContainer> =
    workspace.tiling_children().collect();
  if tiling_children.len() <= 2 {
    return Ok(());
  }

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

/// Repairs a `MasterStack` workspace after a tiling window is removed,
/// floated, minimized, or moved out — preserving the workspace's primary
/// axis (including portrait monitors), rebuilding `[new_master,
/// stack_split]` when 3+ windows remain after master removal, and
/// re-enforcing `master_ratio`.
pub(crate) fn repair_master_stack_after_removal(
  workspace: &Workspace,
) -> anyhow::Result<()> {
  if workspace.effective_layout_with_default() != TilingLayout::MasterStack
  {
    return Ok(());
  }

  workspace.set_tiling_direction(workspace.preferred_master_direction());

  // When the master pane was removed from a 4+ window `MasterStack`
  // workspace, `flatten_child_split_containers` collapses the
  // perpendicular stack split into 3+ flat siblings on the workspace.
  // Rebuild a clean `[new_master, stack_split]` tree.
  if workspace.tiling_children().count() > 2 {
    reorganize_as_master_stack_with_gaps(
      workspace,
      workspace.gaps_config(),
    )?;
  }

  let tiling_children: Vec<TilingContainer> =
    workspace.tiling_children().collect();
  if tiling_children.len() == 2 {
    // Keep the stack container perpendicular to the workspace's primary
    // axis (handles 3+ window MasterStack rotating between landscape and
    // portrait monitors).
    if let Some(stack_split) = tiling_children[1].as_split() {
      let desired_stack_dir = workspace.tiling_direction().inverse();
      if stack_split.tiling_direction() != desired_stack_dir {
        stack_split.set_tiling_direction(desired_stack_dir);
      }
    }

    let ratio = workspace.effective_master_ratio_with_default();
    crate::traits::TilingSizeGetters::set_tiling_size(
      &tiling_children[0],
      ratio,
    );
    crate::traits::TilingSizeGetters::set_tiling_size(
      &tiling_children[1],
      1.0 - ratio,
    );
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
  fn layout_cycle_visits_all_nine_layouts_and_wraps() {
    let mut cur = TilingLayout::Manual;
    let mut seen = vec![cur];
    for _ in 0..9 {
      cur = cur.next();
      seen.push(cur);
    }
    assert_eq!(
      seen,
      vec![
        TilingLayout::Manual,
        TilingLayout::Dwindle,
        TilingLayout::MasterStack,
        TilingLayout::CenteredMaster,
        TilingLayout::Columns,
        TilingLayout::Grid,
        TilingLayout::Scrolling,
        TilingLayout::Tabbed,
        TilingLayout::Monocle,
        TilingLayout::Manual,
      ]
    );
  }

  #[test]
  fn repair_master_stack_rebuilds_stack_split_after_master_removal_on_4_windows(
  ) {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let w3 = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![
        w1.clone().into(),
        w2.clone().into(),
        w3.clone().into(),
      ])
      .call();
    let _monitor = Monitor::mock()
      .bounds(Rect::from_xy(0, 0, 1920, 1080))
      .working_area(Rect::from_xy(0, 0, 1920, 1080))
      .workspaces(vec![ws.clone()])
      .call();

    ws.set_default_layout(TilingLayout::MasterStack);
    ws.set_default_master_ratio(0.6);

    // Simulate post-master-removal state where 3 flattened siblings sit
    // directly on the workspace with an inverted Vertical axis.
    repair_master_stack_after_removal(&ws).unwrap();

    // Workspace axis restored to Horizontal (landscape monitor), 2 direct
    // tiling children: `[w1 (master 0.6), Split(Vertical, [w2, w3])
    // (0.4)]`.
    assert_eq!(ws.tiling_direction(), TilingDirection::Horizontal);
    let children: Vec<_> = ws.tiling_children().collect();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].id(), w1.id());
    assert!((children[0].tiling_size() - 0.6).abs() < 1e-5);
    assert!((children[1].tiling_size() - 0.4).abs() < 1e-5);
    assert_eq!(children[1].tiling_children().count(), 2);
  }

  #[test]
  fn portrait_monitor_master_stack_uses_vertical_primary_axis() {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![w1.into(), w2.into()])
      .call();
    let _portrait = Monitor::mock()
      .bounds(Rect::from_xy(0, 0, 1080, 1920))
      .working_area(Rect::from_xy(0, 0, 1080, 1920))
      .workspaces(vec![ws.clone()])
      .call();

    ws.set_default_layout(TilingLayout::MasterStack);
    assert_eq!(ws.preferred_master_direction(), TilingDirection::Vertical);
    repair_master_stack_after_removal(&ws).unwrap();
    assert_eq!(ws.tiling_direction(), TilingDirection::Vertical);
  }

  #[test]
  fn default_layout_updates_do_not_shadow_reload_config() {
    let ws = Workspace::mock().call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    // Global default changes flow through cleanly when no runtime override
    // is set.
    ws.set_default_layout(TilingLayout::Monocle);
    assert!(ws.is_monocle());
    assert_eq!(ws.effective_layout_with_default(), TilingLayout::Monocle);

    ws.set_default_layout(TilingLayout::Dwindle);
    assert!(!ws.is_monocle());
    assert_eq!(ws.effective_layout_with_default(), TilingLayout::Dwindle);

    // Runtime override takes precedence until cleared.
    ws.set_active_layout(TilingLayout::Columns);
    assert_eq!(ws.effective_layout_with_default(), TilingLayout::Columns);
    ws.clear_active_layout();
    assert_eq!(ws.effective_layout_with_default(), TilingLayout::Dwindle);
  }

  #[test]
  fn repair_master_stack_flips_stack_split_perpendicular_on_portrait_rotation(
  ) {
    let master = TilingWindow::mock().call();
    let stack1 = TilingWindow::mock().call();
    let stack2 = TilingWindow::mock().call();
    let stack_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![stack1.into(), stack2.into()])
      .call();
    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![master.into(), stack_split.clone().into()])
      .call();
    // Portrait monitor (1080x1920): preferred master direction is
    // Vertical, so the stack split MUST flip to Horizontal
    // (perpendicular)!
    let _portrait = Monitor::mock()
      .bounds(Rect::from_xy(0, 0, 1080, 1920))
      .working_area(Rect::from_xy(0, 0, 1080, 1920))
      .workspaces(vec![ws.clone()])
      .call();

    ws.set_default_layout(TilingLayout::MasterStack);
    ws.set_default_master_ratio(0.55);

    repair_master_stack_after_removal(&ws).unwrap();
    assert_eq!(ws.tiling_direction(), TilingDirection::Vertical);
    assert_eq!(
      stack_split.tiling_direction(),
      TilingDirection::Horizontal
    );
    assert!((stack_split.tiling_size() - 0.45).abs() < 1e-5);
  }

  #[test]
  fn repair_master_stack_flips_stack_split_back_on_landscape_rotation() {
    let master = TilingWindow::mock().call();
    let stack1 = TilingWindow::mock().call();
    let stack2 = TilingWindow::mock().call();
    let stack_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![stack1.into(), stack2.into()])
      .call();
    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![master.into(), stack_split.clone().into()])
      .call();
    // Landscape monitor (2560x1440): preferred master direction is
    // Horizontal, so the stack split MUST flip back to Vertical.
    let _landscape = Monitor::mock()
      .bounds(Rect::from_xy(0, 0, 2560, 1440))
      .working_area(Rect::from_xy(0, 0, 2560, 1440))
      .workspaces(vec![ws.clone()])
      .call();

    ws.set_default_layout(TilingLayout::MasterStack);
    repair_master_stack_after_removal(&ws).unwrap();
    assert_eq!(ws.tiling_direction(), TilingDirection::Horizontal);
    assert_eq!(stack_split.tiling_direction(), TilingDirection::Vertical);
  }

  #[test]
  fn flatten_all_splits_handles_deeply_nested_trees_cleanly() {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let w3 = TilingWindow::mock().call();
    let inner = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![w2.clone().into(), w3.clone().into()])
      .call();
    let outer = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![w1.clone().into(), inner.into()])
      .call();
    let ws = Workspace::mock()
      .tiling_containers(vec![outer.into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    flatten_all_splits_in_workspace(&ws).unwrap();
    let ids: Vec<_> = ws.tiling_children().map(|c| c.id()).collect();
    assert_eq!(ids, vec![w1.id(), w2.id(), w3.id()]);
  }

  #[test]
  fn tabbed_layout_reserves_top_tab_bar_rect_and_preserves_split_sizes() {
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

    w1.set_tiling_size(0.65);
    w2.set_tiling_size(0.35);
    ws.set_tab_bar_metrics(true, 30, 4);
    ws.set_active_layout(TilingLayout::Tabbed);

    let bar = ws.tab_bar_rect().unwrap().expect("expected tab bar rect");
    assert_eq!(bar, Rect::from_xy(0, 0, 1920, 30));

    let expected_content = Rect::from_xy(0, 34, 1920, 1046);
    assert_eq!(w1.to_rect().unwrap(), expected_content);
    assert_eq!(w2.to_rect().unwrap(), expected_content);
    // Underlying split proportions stay completely intact.
    assert!((w1.tiling_size() - 0.65).abs() < 1e-6);
    assert!((w2.tiling_size() - 0.35).abs() < 1e-6);

    // Exiting Tabbed restores original split geometry immediately.
    ws.set_active_layout(TilingLayout::Manual);
    assert_eq!(ws.tab_bar_rect().unwrap(), None);
    assert!(w1.to_rect().unwrap().width() > w2.to_rect().unwrap().width());
    assert_eq!(w1.to_rect().unwrap().y(), 0);
  }
}

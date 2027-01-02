use anyhow::Context;
use wm_common::TilingLayout;

use crate::{
  commands::container::set_focused_descendant,
  models::{Container, TilingContainer, TilingWindow},
  traits::{CommonGetters, TilingSizeGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Promotes the focused tiling window to the master slot (first tiling
/// window) of its workspace by swapping it with the current master window.
///
/// In `master_stack` layout, also enforces the workspace's `master_ratio`
/// on the master slot.
pub fn promote_master(
  subject_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(window) = subject_container.as_tiling_window().cloned() else {
    return Ok(());
  };

  let workspace =
    window.workspace().context("Window has no workspace.")?;

  // Find the first tiling window in the workspace in deterministic DFS
  // pre-order (the top-left master pane).
  let Some(master) =
    workspace.tiling_windows_in_order().into_iter().next()
  else {
    return Ok(());
  };

  if master.id() == window.id() {
    // Already master; if in `master_stack` layout with a stack sibling,
    // snap master ratio back cleanly.
    enforce_master_ratio(&workspace, config);
    state.pending_sync.queue_container_to_redraw(workspace);
    return Ok(());
  }

  swap_tiling_windows(&window, &master)?;
  set_focused_descendant(&window.clone().into(), None);
  enforce_master_ratio(&workspace, config);

  state
    .pending_sync
    .queue_container_to_redraw(workspace)
    .queue_focus_change()
    .queue_cursor_jump();

  Ok(())
}

/// Swaps two attached `TilingWindow`s in-place in the container tree,
/// preserving each slot's exact `tiling_size`, parent, and sibling index.
pub(crate) fn swap_tiling_windows(
  first: &TilingWindow,
  second: &TilingWindow,
) -> anyhow::Result<()> {
  if first.id() == second.id() {
    return Ok(());
  }

  let first_parent =
    first.parent().context("First window has no parent.")?;
  let second_parent =
    second.parent().context("Second window has no parent.")?;
  let first_index = first.index();
  let second_index = second.index();
  let first_size = first.tiling_size();
  let second_size = second.tiling_size();

  if first_parent.id() == second_parent.id() {
    let mut children = first_parent.borrow_children_mut();
    children.swap(first_index, second_index);
    drop(children);

    first.set_tiling_size(second_size);
    second.set_tiling_size(first_size);
  } else {
    let first_id = first.id();
    let second_id = second.id();

    let first_c: Container = first.clone().into();
    let second_c: Container = second.clone().into();

    // Swap child slots directly in both parents without detaching so no
    // intermediate split containers are flattened.
    first_parent.borrow_children_mut()[first_index] = second_c;
    second_parent.borrow_children_mut()[second_index] = first_c;

    *first.borrow_parent_mut() = Some(second_parent.clone());
    *second.borrow_parent_mut() = Some(first_parent.clone());

    // Update child focus orders to reference the swapped child IDs.
    let mut first_order = first_parent.borrow_child_focus_order_mut();
    if let Some(pos) = first_order.iter().position(|&id| id == first_id) {
      first_order[pos] = second_id;
    }
    drop(first_order);

    let mut second_order = second_parent.borrow_child_focus_order_mut();
    if let Some(pos) = second_order.iter().position(|&id| id == second_id)
    {
      second_order[pos] = first_id;
    }
    drop(second_order);

    first.set_tiling_size(second_size);
    second.set_tiling_size(first_size);
  }

  Ok(())
}

/// Applies `master_ratio` to the top-level master/stack split when the
/// workspace uses `TilingLayout::MasterStack`.
pub(crate) fn enforce_master_ratio(
  workspace: &crate::models::Workspace,
  config: &UserConfig,
) {
  if workspace.effective_layout(config.value.window_behavior.layout)
    != TilingLayout::MasterStack
  {
    return;
  }

  let tiling_children: Vec<TilingContainer> =
    workspace.tiling_children().collect();
  if tiling_children.len() == 2 {
    let ratio = workspace
      .effective_master_ratio(config.value.window_behavior.master_ratio);
    tiling_children[0].set_tiling_size(ratio);
    tiling_children[1].set_tiling_size(1.0 - ratio);
  }
}

#[cfg(test)]
mod tests {
  use wm_common::TilingDirection;

  use super::*;
  use crate::models::{Monitor, SplitContainer, Workspace};

  #[test]
  fn swaps_tiling_windows_across_nested_splits_preserving_sizes() {
    let master = TilingWindow::mock().call();
    let stack1 = TilingWindow::mock().call();
    let stack2 = TilingWindow::mock().call();

    let stack = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![
        stack1.clone().into(),
        stack2.clone().into(),
      ])
      .call();

    let ws = Workspace::mock()
      .tiling_containers(vec![master.clone().into(), stack.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    // Set distinct sizes after tree construction (`attach_container`
    // normalizes initial sizes to equal shares on attach).
    master.set_tiling_size(0.6);
    stack.set_tiling_size(0.4);
    stack1.set_tiling_size(0.3);
    stack2.set_tiling_size(0.7);

    swap_tiling_windows(&stack2, &master).unwrap();

    // `stack2` is now in master slot (index 0 of workspace, size 0.6).
    assert_eq!(ws.children()[0].id(), stack2.id());
    assert!((stack2.tiling_size() - 0.6).abs() < 1e-6);

    // `master` is now in stack slot 1 (size 0.7).
    assert_eq!(stack.children()[1].id(), master.id());
    assert!((master.tiling_size() - 0.7).abs() < 1e-6);

    // Focus must follow the promoted window (`stack2`) when calling
    // `set_focused_descendant`, not jump back to `master` inside `stack`.
    set_focused_descendant(&stack2.clone().into(), None);
    assert_eq!(
      ws.descendant_focus_order().next().map(|c| c.id()),
      Some(stack2.id())
    );
  }

  #[test]
  fn master_selection_uses_dfs_top_left_window_over_bfs_shallow_sibling() {
    let top_left = TilingWindow::mock().call();
    let bottom_left = TilingWindow::mock().call();
    let right = TilingWindow::mock().call();

    let left_split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![
        top_left.clone().into(),
        bottom_left.clone().into(),
      ])
      .call();

    let ws = Workspace::mock()
      .tiling_containers(vec![left_split.into(), right.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    // DFS pre-order picks `top_left` (depth 2, child 0 of split 0),
    // whereas BFS `descendants()` would mistakenly pick `right` (depth 1).
    let first_dfs = ws.tiling_windows_in_order().into_iter().next();
    assert_eq!(first_dfs.map(|w| w.id()), Some(top_left.id()));
  }
}

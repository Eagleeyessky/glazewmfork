use anyhow::Context;

use super::flatten_split_container;
use crate::{
  models::Container,
  traits::{CommonGetters, TilingSizeGetters, MIN_TILING_SIZE},
};

/// Removes a container from the tree.
///
/// If the container is a tiling container, the siblings will be resized to
/// fill the freed up space. Will flatten empty parent split containers.
#[allow(clippy::needless_pass_by_value)]
pub fn detach_container(child_to_remove: Container) -> anyhow::Result<()> {
  // Flatten the parent split container if it'll be empty after removing
  // the child.
  if let Some(split_parent) = child_to_remove
    .parent()
    .and_then(|parent| parent.as_split().cloned())
  {
    if split_parent.child_count() == 1 {
      flatten_split_container(split_parent)?;
    }
  }

  let parent = child_to_remove.parent().context("No parent.")?;

  parent
    .borrow_children_mut()
    .retain(|c| c.id() != child_to_remove.id());

  parent
    .borrow_child_focus_order_mut()
    .retain(|id| *id != child_to_remove.id());

  *child_to_remove.borrow_parent_mut() = None;

  // Resize the siblings if it is a tiling container.
  if let Ok(child_to_remove) = child_to_remove.as_tiling_container() {
    let tiling_siblings = parent.tiling_children().collect::<Vec<_>>();

    if !tiling_siblings.is_empty() {
      let available_size =
        tiling_siblings.iter().fold(0.0, |sum, container| {
          sum + (container.tiling_size() - MIN_TILING_SIZE).max(0.0)
        });

      #[allow(clippy::cast_precision_loss)]
      let equal_share =
        child_to_remove.tiling_size() / tiling_siblings.len() as f32;

      // Adjust size of the siblings based on the freed up space.
      for sibling in &tiling_siblings {
        let size_delta = if available_size > f32::EPSILON {
          let resize_factor = (sibling.tiling_size() - MIN_TILING_SIZE)
            .max(0.0)
            / available_size;
          resize_factor * child_to_remove.tiling_size()
        } else {
          equal_share
        };

        sibling.set_tiling_size(sibling.tiling_size() + size_delta);
      }
    }
  }

  // If `parent` is a split container left with only a single remaining
  // child after removal, flatten it so no orphan 1-child split remains.
  if let Some(split_parent) = parent.as_split() {
    if split_parent.child_count() == 1 {
      flatten_split_container(split_parent.clone())?;
    }
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::{Monitor, TilingWindow, Workspace};

  #[test]
  fn detach_when_sibling_at_min_size_does_not_produce_nan() {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_containers(vec![w1.clone().into(), w2.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws]).call();

    // Set asymmetric sizes AFTER `Workspace::mock` (which normalizes to
    // 0.5/0.5 on attach) so the `available_size <= f32::EPSILON` branch
    // is actually exercised.
    w1.set_tiling_size(1.0 - MIN_TILING_SIZE);
    w2.set_tiling_size(MIN_TILING_SIZE);

    detach_container(w1.into()).unwrap();

    assert!(w2.tiling_size().is_finite());
    assert!((w2.tiling_size() - 1.0).abs() < 1e-5);
  }

  #[test]
  fn detach_flattens_orphan_single_child_perpendicular_split() {
    use wm_common::TilingDirection;

    use crate::models::SplitContainer;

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
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![master.clone().into(), stack.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    master.set_tiling_size(0.6);
    stack.set_tiling_size(0.4);

    // Detaching `stack2` must flatten the 1-child `stack` split so
    // `stack1` becomes a direct child of `ws` with size 0.4.
    detach_container(stack2.into()).unwrap();

    assert_eq!(ws.children().len(), 2);
    assert_eq!(ws.children()[1].id(), stack1.id());
    assert!((stack1.tiling_size() - 0.4).abs() < 1e-5);
  }
}

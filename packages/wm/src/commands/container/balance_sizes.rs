use anyhow::Context;

use crate::{
  models::{Container, DirectionContainer, TilingContainer},
  traits::{CommonGetters, TilingSizeGetters},
  wm_state::WmState,
};

/// Equalizes the `tiling_size` of all tiling containers within the subject
/// container's workspace so every sibling split has equal proportion.
pub fn balance_sizes(
  subject_container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let workspace = subject_container
    .workspace()
    .context("No workspace to balance.")?;

  balance_direction_container(&workspace.clone().into());
  state.pending_sync.queue_container_to_redraw(workspace);

  Ok(())
}

/// Recursively resets tiling sizes of direct tiling children to `1.0 / n`.
fn balance_direction_container(container: &DirectionContainer) {
  let tiling_children: Vec<TilingContainer> =
    container.tiling_children().collect();

  if tiling_children.is_empty() {
    return;
  }

  #[allow(clippy::cast_precision_loss)]
  let equal_size = 1.0 / tiling_children.len() as f32;

  for child in &tiling_children {
    child.set_tiling_size(equal_size);

    if let TilingContainer::Split(split) = child {
      balance_direction_container(&split.clone().into());
    }
  }
}

#[cfg(test)]
mod tests {
  use wm_common::TilingDirection;

  use super::*;
  use crate::models::{Monitor, SplitContainer, TilingWindow, Workspace};

  #[test]
  fn equalizes_top_level_and_nested_split_sizes() {
    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let w3 = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![w2.clone().into(), w3.clone().into()])
      .call();

    let ws = Workspace::mock()
      .tiling_containers(vec![w1.clone().into(), split.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    // Skew sizes AFTER tree construction so balancing genuinely modifies
    // all four containers.
    w1.set_tiling_size(0.8);
    split.set_tiling_size(0.2);
    w2.set_tiling_size(0.1);
    w3.set_tiling_size(0.9);

    balance_direction_container(&ws.into());

    assert!((w1.tiling_size() - 0.5).abs() < 1e-6);
    assert!((split.tiling_size() - 0.5).abs() < 1e-6);
    assert!((w2.tiling_size() - 0.5).abs() < 1e-6);
    assert!((w3.tiling_size() - 0.5).abs() < 1e-6);
  }
}

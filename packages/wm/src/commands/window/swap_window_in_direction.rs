use anyhow::Context;
use wm_platform::Direction;

use crate::{
  commands::container::{
    set_focused_descendant, swap_tiling_windows, tiling_focus_target,
    workspace_focus_target,
  },
  models::{Container, TilingWindow},
  traits::{CommonGetters, WindowGetters},
  wm_state::WmState,
};

/// Geometrically swaps the subject tiling window with the adjacent tiling
/// window in `direction` across arbitrary nested splits or monitors,
/// keeping focus on the moved window.
pub fn swap_window_in_direction(
  origin_window: &TilingWindow,
  direction: &Direction,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let origin_container: Container = origin_window.clone().into();

  let target_container =
    tiling_focus_target(&origin_container, direction)?.map_or_else(
      || workspace_focus_target(&origin_container, direction, state),
      |container| Ok(Some(container)),
    )?;

  let Some(target_window) = target_container
    .and_then(|c| c.as_tiling_window().cloned())
  else {
    return Ok(());
  };

  let origin_workspace =
    origin_window.workspace().context("Origin window has no workspace.")?;
  let target_workspace =
    target_window.workspace().context("Target window has no workspace.")?;

  swap_tiling_windows(origin_window, &target_window)?;

  // Keep focus on the window the user explicitly swapped.
  set_focused_descendant(&origin_container, None);

  if origin_workspace.id() == target_workspace.id() {
    state
      .pending_sync
      .queue_container_to_redraw(origin_workspace);
  } else {
    origin_window.set_has_pending_dpi_adjustment(true);
    target_window.set_has_pending_dpi_adjustment(true);
    state
      .pending_sync
      .queue_container_to_redraw(origin_workspace)
      .queue_container_to_redraw(target_workspace);
  }

  state
    .pending_sync
    .queue_focus_change()
    .queue_cursor_jump();

  Ok(())
}

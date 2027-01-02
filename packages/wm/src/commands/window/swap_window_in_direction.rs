use anyhow::Context;
use wm_common::{SubscribableEvent, WmEvent};
use wm_platform::Direction;

use crate::{
  commands::container::{
    geometric_tiling_focus_target, monocle_focus_target,
    set_focused_descendant, swap_tiling_windows, tiling_focus_target,
    workspace_focus_target,
  },
  models::{Container, TilingWindow},
  traits::{
    CommonGetters, PositionGetters, TilingSizeGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Geometrically swaps the subject tiling window with the adjacent tiling
/// window in `direction` across arbitrary nested splits or monitors,
/// keeping focus on the moved window.
#[allow(clippy::too_many_lines)]
pub fn swap_window_in_direction(
  origin_window: &TilingWindow,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let origin_container: Container = origin_window.clone().into();
  let origin_workspace = origin_window
    .workspace()
    .context("Origin window has no workspace.")?;

  let target_container = if origin_workspace.is_monocle_or_tabbed() {
    monocle_focus_target(
      &origin_container,
      &origin_workspace,
      direction,
      false,
    )
    .map_or_else(
      || {
        let across =
          workspace_focus_target(&origin_container, direction, state)?;
        if across.is_some() {
          anyhow::Ok(across)
        } else {
          anyhow::Ok(monocle_focus_target(
            &origin_container,
            &origin_workspace,
            direction,
            true,
          ))
        }
      },
      |container| anyhow::Ok(Some(container)),
    )?
  } else if origin_workspace.is_scrolling() {
    if matches!(direction, Direction::Left | Direction::Right) {
      monocle_focus_target(
        &origin_container,
        &origin_workspace,
        direction,
        false,
      )
      .map_or_else(
        || workspace_focus_target(&origin_container, direction, state),
        |container| Ok(Some(container)),
      )?
    } else {
      workspace_focus_target(&origin_container, direction, state)?
    }
  } else if origin_workspace.is_centered_master()
    || origin_workspace.is_grid()
  {
    geometric_tiling_focus_target(
      &origin_container,
      &origin_workspace,
      direction,
    )
    .map_or_else(
      || workspace_focus_target(&origin_container, direction, state),
      |container| Ok(Some(container)),
    )?
  } else {
    tiling_focus_target(&origin_container, direction)?.map_or_else(
      || workspace_focus_target(&origin_container, direction, state),
      |container| Ok(Some(container)),
    )?
  };

  let Some(target_window) =
    target_container.and_then(|c| c.as_tiling_window().cloned())
  else {
    return Ok(());
  };

  let target_workspace = target_window
    .workspace()
    .context("Target window has no workspace.")?;

  swap_tiling_windows(origin_window, &target_window)?;

  // Keep focus on the window the user explicitly swapped.
  set_focused_descendant(&origin_container, None);

  if origin_workspace.id() == target_workspace.id() {
    state
      .pending_sync
      .queue_container_to_redraw(origin_workspace.clone())
      .queue_workspace_to_reorder(origin_workspace);
  } else {
    // Update per-workspace gaps and floating placements for both swapped
    // windows when crossing workspaces/monitors.
    origin_window.set_gaps_config(
      target_workspace.effective_gaps(&config.value.gaps),
    );
    target_window.set_gaps_config(
      origin_workspace.effective_gaps(&config.value.gaps),
    );

    if let Ok(target_rect) = target_workspace.to_rect() {
      origin_window.set_floating_placement(
        origin_window
          .floating_placement()
          .translate_to_center(&target_rect),
      );
    }
    if let Ok(origin_rect) = origin_workspace.to_rect() {
      target_window.set_floating_placement(
        target_window
          .floating_placement()
          .translate_to_center(&origin_rect),
      );
    }

    origin_window.set_has_pending_dpi_adjustment(true);
    target_window.set_has_pending_dpi_adjustment(true);
    state
      .pending_sync
      .queue_container_to_redraw(origin_workspace.clone())
      .queue_container_to_redraw(target_workspace.clone())
      .queue_workspace_to_reorder(origin_workspace)
      .queue_workspace_to_reorder(target_workspace);
  }

  state.emit_event_lazy(
    &SubscribableEvent::FocusedContainerMoved,
    || {
      Ok(WmEvent::FocusedContainerMoved {
        focused_container: origin_container.to_dto()?,
      })
    },
  )?;

  state.pending_sync.queue_focus_change().queue_cursor_jump();

  Ok(())
}

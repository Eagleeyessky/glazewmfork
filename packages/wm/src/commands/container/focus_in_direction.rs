use std::collections::HashSet;

use anyhow::Context;
use uuid::Uuid;
use wm_common::{TilingDirection, WindowState};
use wm_platform::Direction;

use super::set_focused_descendant;
use crate::{
  models::{Container, TilingContainer},
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
  wm_state::WmState,
};

#[allow(clippy::too_many_lines)]
pub fn focus_in_direction(
  origin_container: &Container,
  direction: &Direction,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let focus_target = match origin_container {
    Container::TilingWindow(_) => {
      // In Monocle or Tabbed layout, step Left/Right without wrapping so
      // boundaries and Up/Down can escape to an adjacent monitor; if no
      // monitor exists in that direction, wrap around cleanly.
      if let Some(workspace) = origin_container
        .workspace()
        .filter(crate::models::Workspace::is_monocle_or_tabbed)
      {
        if let Some(target) = monocle_focus_target(
          origin_container,
          &workspace,
          direction,
          false,
        ) {
          set_focused_descendant(&target, None);
          state
            .pending_sync
            .queue_focus_change()
            .queue_cursor_jump()
            .queue_workspace_to_reorder(workspace);
          return Ok(());
        }

        if let Some(target) =
          workspace_focus_target(origin_container, direction, state)?
        {
          set_focused_descendant(&target, None);
          state.pending_sync.queue_focus_change().queue_cursor_jump();
          return Ok(());
        }

        if let Some(target) = monocle_focus_target(
          origin_container,
          &workspace,
          direction,
          true,
        ) {
          set_focused_descendant(&target, None);
          state
            .pending_sync
            .queue_focus_change()
            .queue_cursor_jump()
            .queue_workspace_to_reorder(workspace);
          return Ok(());
        }

        return Ok(());
      }

      // In Scrolling layout, Left/Right steps along the horizontal strip
      // and redraws the workspace so the focused column glides into view;
      // Up/Down or strip edges escape cleanly to adjacent monitors.
      if let Some(workspace) = origin_container
        .workspace()
        .filter(crate::models::Workspace::is_scrolling)
      {
        if matches!(direction, Direction::Left | Direction::Right) {
          if let Some(target) = monocle_focus_target(
            origin_container,
            &workspace,
            direction,
            false,
          ) {
            set_focused_descendant(&target, None);
            state
              .pending_sync
              .queue_focus_change()
              .queue_cursor_jump()
              .queue_container_to_redraw(workspace);
            return Ok(());
          }
        }

        if let Some(target) =
          workspace_focus_target(origin_container, direction, state)?
        {
          set_focused_descendant(&target, None);
          state.pending_sync.queue_focus_change().queue_cursor_jump();
          return Ok(());
        }

        return Ok(());
      }

      // In CenteredMaster or Grid layout, pick the nearest visually
      // adjacent tiling window using 2D screen geometry rather than the
      // preserved underlying split tree.
      if let Some(workspace) = origin_container
        .workspace()
        .filter(|ws| ws.is_centered_master() || ws.is_grid())
      {
        if let Some(target) = geometric_tiling_focus_target(
          origin_container,
          &workspace,
          direction,
        ) {
          set_focused_descendant(&target, None);
          state.pending_sync.queue_focus_change().queue_cursor_jump();
          return Ok(());
        }

        if let Some(target) =
          workspace_focus_target(origin_container, direction, state)?
        {
          set_focused_descendant(&target, None);
          state.pending_sync.queue_focus_change().queue_cursor_jump();
          return Ok(());
        }

        return Ok(());
      }

      // If a suitable focus target isn't found in the current workspace,
      // attempt to find a workspace in the given direction.
      tiling_focus_target(origin_container, direction)?.map_or_else(
        || workspace_focus_target(origin_container, direction, state),
        |container| Ok(Some(container)),
      )?
    }
    Container::NonTilingWindow(ref non_tiling_window) => {
      match non_tiling_window.state() {
        WindowState::Floating(_) => floating_focus_target(
          origin_container,
          direction,
          &state.hidden_scratchpads,
        ),
        WindowState::Fullscreen(_) => {
          workspace_focus_target(origin_container, direction, state)?
        }
        _ => None,
      }
    }
    Container::Workspace(_) => {
      workspace_focus_target(origin_container, direction, state)?
    }
    _ => None,
  };

  // Set focus to the target container.
  if let Some(focus_target) = focus_target {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change().queue_cursor_jump();
  }

  Ok(())
}

pub(crate) fn monocle_focus_target(
  origin_container: &Container,
  workspace: &crate::models::Workspace,
  direction: &Direction,
  wrap: bool,
) -> Option<Container> {
  let tiling_windows: Vec<Container> = workspace
    .tiling_windows_in_order()
    .into_iter()
    .map(Into::into)
    .collect();

  if tiling_windows.len() <= 1 {
    return None;
  }

  let idx = tiling_windows
    .iter()
    .position(|c| c.id() == origin_container.id())?;

  let next_idx = if wrap {
    match direction {
      Direction::Right | Direction::Down => {
        (idx + 1) % tiling_windows.len()
      }
      Direction::Left | Direction::Up => {
        (idx + tiling_windows.len() - 1) % tiling_windows.len()
      }
    }
  } else {
    match direction {
      Direction::Right if idx + 1 < tiling_windows.len() => idx + 1,
      Direction::Left if idx > 0 => idx - 1,
      _ => return None,
    }
  };

  tiling_windows.get(next_idx).cloned()
}

/// Finds the visually nearest tiling window in `direction` on computed 2D
/// layouts (`CenteredMaster`, `Grid`) using exact on-screen tile centers.
pub(crate) fn geometric_tiling_focus_target(
  origin_container: &Container,
  workspace: &crate::models::Workspace,
  direction: &Direction,
) -> Option<Container> {
  let origin_rect = origin_container.to_rect().ok()?;
  let origin_x =
    f64::from(origin_rect.x()) + f64::from(origin_rect.width()) * 0.5;
  let origin_y =
    f64::from(origin_rect.y()) + f64::from(origin_rect.height()) * 0.5;

  workspace
    .tiling_windows_in_order()
    .into_iter()
    .filter(|w| w.id() != origin_container.id())
    .filter_map(|candidate| {
      let rect = candidate.to_rect().ok()?;
      let cand_x = f64::from(rect.x()) + f64::from(rect.width()) * 0.5;
      let cand_y = f64::from(rect.y()) + f64::from(rect.height()) * 0.5;
      let delta_x = cand_x - origin_x;
      let delta_y = cand_y - origin_y;

      let (primary, secondary) = match direction {
        Direction::Left if delta_x < -1.0 => (-delta_x, delta_y.abs()),
        Direction::Right if delta_x > 1.0 => (delta_x, delta_y.abs()),
        Direction::Up if delta_y < -1.0 => (-delta_y, delta_x.abs()),
        Direction::Down if delta_y > 1.0 => (delta_y, delta_x.abs()),
        _ => return None,
      };

      // Strongly prefer tiles aligned on the perpendicular axis while
      // picking the nearest tile along the primary direction.
      let score = primary + secondary * 2.5;
      Some((score, Container::from(candidate)))
    })
    .min_by(|(a, _), (b, _)| a.total_cmp(b))
    .map(|(_, c)| c)
}

fn floating_focus_target(
  origin_container: &Container,
  direction: &Direction,
  hidden_scratchpads: &HashSet<Uuid>,
) -> Option<Container> {
  let is_floating = |sibling: &Container| {
    !hidden_scratchpads.contains(&sibling.id())
      && sibling.as_non_tiling_window().is_some_and(|window| {
        matches!(window.state(), WindowState::Floating(_))
      })
  };

  let mut floating_siblings =
    origin_container.siblings().filter(is_floating);

  // Wrap around cleanly through all floating siblings in order.
  match direction {
    Direction::Left => origin_container
      .prev_siblings()
      .find(is_floating)
      .or_else(|| floating_siblings.last()),
    Direction::Right => origin_container
      .next_siblings()
      .find(is_floating)
      .or_else(|| floating_siblings.next()),
    // Cannot focus vertically from a floating window.
    _ => None,
  }
}

/// Gets a focus target within the current workspace. Traverse upwards from
/// the origin container to find an adjacent container that can be focused.
pub(crate) fn tiling_focus_target(
  origin_container: &Container,
  direction: &Direction,
) -> anyhow::Result<Option<Container>> {
  let tiling_direction = TilingDirection::from_direction(direction);
  let mut origin_or_ancestor = origin_container.clone();

  // Traverse upwards from the focused container. Stop searching when a
  // workspace is encountered.
  while !origin_or_ancestor.is_workspace() {
    let parent = origin_or_ancestor
      .parent()
      .and_then(|parent| parent.as_direction_container().ok())
      .context("No direction container.")?;

    // Skip if the tiling direction doesn't match.
    if parent.tiling_direction() != tiling_direction {
      origin_or_ancestor = parent.into();
      continue;
    }

    // Get the next/prev tiling sibling depending on the tiling direction.
    let focus_target = match direction {
      Direction::Up | Direction::Left => origin_or_ancestor
        .prev_siblings()
        .find_map(|c| c.as_tiling_container().ok()),
      _ => origin_or_ancestor
        .next_siblings()
        .find_map(|c| c.as_tiling_container().ok()),
    };

    match focus_target {
      Some(target) => {
        // Return once a suitable focus target is found.
        return Ok(match target {
          TilingContainer::TilingWindow(_) => Some(target.into()),
          TilingContainer::Split(split) => split
            .descendant_in_direction(&direction.inverse())
            .map(Into::into),
        });
      }
      None => origin_or_ancestor = parent.into(),
    }
  }

  Ok(None)
}

/// Gets a focus target outside of the current workspace in the given
/// direction.
///
/// This will descend into the workspace in the given direction, and will
/// always return a tiling container. This makes it different from the
/// `focus_workspace` command with `FocusWorkspaceTarget::Direction`.
pub(crate) fn workspace_focus_target(
  origin_container: &Container,
  direction: &Direction,
  state: &WmState,
) -> anyhow::Result<Option<Container>> {
  let monitor = origin_container.monitor().context("No monitor.")?;

  let target_workspace = state
    .monitor_in_direction(&monitor, direction)?
    .and_then(|monitor| monitor.displayed_workspace());

  let focused_fullscreen = target_workspace
    .as_ref()
    .and_then(|workspace| workspace.descendant_focus_order().next())
    .filter(|focused| match focused {
      Container::NonTilingWindow(window) => {
        matches!(window.state(), WindowState::Fullscreen(_))
      }
      _ => false,
    });

  let focus_target = focused_fullscreen
    .or_else(|| {
      target_workspace.as_ref().and_then(|workspace| {
        if workspace.is_monocle_or_tabbed() {
          workspace
            .descendant_focus_order()
            .find(Container::is_tiling_window)
        } else {
          workspace
            .descendant_in_direction(&direction.inverse())
            .map(Into::into)
        }
      })
    })
    .or(target_workspace.map(Into::into));

  Ok(focus_target)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::{Monitor, NonTilingWindow, Workspace};

  #[test]
  fn floating_focus_cycles_through_all_windows_without_ping_pong() {
    let f1 = NonTilingWindow::mock().title("f1".to_string()).call();
    let f2 = NonTilingWindow::mock().title("f2".to_string()).call();
    let f3 = NonTilingWindow::mock().title("f3".to_string()).call();
    let ws = Workspace::mock()
      .non_tiling_windows(vec![f1.clone(), f2.clone(), f3.clone()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws]).call();

    let empty = HashSet::new();

    // Right: f1 -> f2 -> f3 -> f1
    assert_eq!(
      floating_focus_target(&f1.clone().into(), &Direction::Right, &empty)
        .unwrap()
        .id(),
      f2.id()
    );
    assert_eq!(
      floating_focus_target(&f2.clone().into(), &Direction::Right, &empty)
        .unwrap()
        .id(),
      f3.id()
    );
    assert_eq!(
      floating_focus_target(&f3.clone().into(), &Direction::Right, &empty)
        .unwrap()
        .id(),
      f1.id()
    );

    // Left: f1 -> f3 -> f2 -> f1
    assert_eq!(
      floating_focus_target(&f1.clone().into(), &Direction::Left, &empty)
        .unwrap()
        .id(),
      f3.id()
    );
    assert_eq!(
      floating_focus_target(&f3.clone().into(), &Direction::Left, &empty)
        .unwrap()
        .id(),
      f2.id()
    );
    assert_eq!(
      floating_focus_target(&f2.clone().into(), &Direction::Left, &empty)
        .unwrap()
        .id(),
      f1.id()
    );

    // Hidden scratchpad (`f2`) must be skipped when cycling floating
    // focus.
    let hidden = HashSet::from([f2.id()]);
    assert_eq!(
      floating_focus_target(
        &f1.clone().into(),
        &Direction::Right,
        &hidden
      )
      .unwrap()
      .id(),
      f3.id()
    );
  }

  #[test]
  fn monocle_focus_cycles_and_wraps_all_tiling_windows() {
    use crate::models::TilingWindow;

    let w1 = TilingWindow::mock().call();
    let w2 = TilingWindow::mock().call();
    let w3 = TilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_containers(vec![
        w1.clone().into(),
        w2.clone().into(),
        w3.clone().into(),
      ])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    // Non-wrapping mode stops at boundaries so multi-monitor focus works.
    assert_eq!(
      monocle_focus_target(
        &w1.clone().into(),
        &ws,
        &Direction::Right,
        false
      )
      .unwrap()
      .id(),
      w2.id()
    );
    assert!(monocle_focus_target(
      &w3.clone().into(),
      &ws,
      &Direction::Right,
      false
    )
    .is_none());
    assert!(monocle_focus_target(
      &w1.clone().into(),
      &ws,
      &Direction::Left,
      false
    )
    .is_none());
    assert!(monocle_focus_target(
      &w2.clone().into(),
      &ws,
      &Direction::Up,
      false
    )
    .is_none());

    // Wrapping fallback cycles all tiling windows on single-monitor
    // setups.
    assert_eq!(
      monocle_focus_target(
        &w3.clone().into(),
        &ws,
        &Direction::Right,
        true
      )
      .unwrap()
      .id(),
      w1.id()
    );
    assert_eq!(
      monocle_focus_target(
        &w1.clone().into(),
        &ws,
        &Direction::Left,
        true
      )
      .unwrap()
      .id(),
      w3.id()
    );
  }
}

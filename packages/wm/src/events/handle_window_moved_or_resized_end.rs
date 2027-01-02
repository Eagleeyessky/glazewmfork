use anyhow::Context;
use wm_common::{
  try_warn, FullscreenStateConfig, SubscribableEvent, TilingDirection,
  TilingLayout, WindowState, WmEvent,
};
use wm_platform::{LengthValue, Point, Rect};

use crate::{
  commands::{
    container::{
      enforce_master_ratio, move_container_within_tree, replace_container,
      wrap_in_split_container,
    },
    general::clear_drag_preview_animation,
    window::{set_window_size, update_window_state},
  },
  events::update_floating_window_position,
  models::{
    DirectionContainer, NonTilingWindow, SplitContainer, TilingContainer,
    WindowContainer,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Handles the event for when a window is finished being moved or resized
/// by the user (e.g. via the window's drag handles).
///
/// This resizes the window if it's a tiling window and attach a dragged
/// floating window.
///
/// TODO: Move this to a better location - maybe a new `active_drag_ext`
/// mod.
#[allow(clippy::too_many_lines)]
pub fn handle_window_moved_or_resized_end(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  clear_drag_preview_animation();
  state.drag_preview_overlay.hide();

  let Some(active_drag) = window.active_drag() else {
    return Ok(());
  };

  match &window {
    WindowContainer::NonTilingWindow(window) => {
      let is_maximized = try_warn!(window.native().is_maximized());

      window.update_native_properties(|properties| {
        properties.is_maximized = is_maximized;
      });

      let nearest_monitor = state
        .nearest_monitor(&window.native())
        .context("Failed to get workspace of nearest monitor.")?;

      let should_fullscreen = window.should_fullscreen(
        &nearest_monitor
          .displayed_workspace()
          .context("No workspace.")?,
      )?;

      if is_maximized || should_fullscreen {
        let fullscreen_state = if let WindowState::Fullscreen(
          fullscreen_state,
        ) = window.state()
        {
          fullscreen_state
        } else {
          config
            .value
            .window_behavior
            .state_defaults
            .fullscreen
            .clone()
        };

        let window = update_window_state(
          window.clone().into(),
          WindowState::Fullscreen(FullscreenStateConfig {
            maximized: is_maximized,
            ..fullscreen_state
          }),
          state,
          config,
        )?;

        window.set_active_drag(None);

        if is_maximized {
          // Dequeue the window from redraw if it's maximized, since the
          // window is already in the correct state.
          state
            .pending_sync
            .dequeue_container_from_redraw(window.clone());
        } else {
          // Force a redraw to snap the window to the monitor edges.
          // TODO: Skip redraw if it's already matches fullscreen frame.
          state
            .pending_sync
            .queue_container_to_redraw(window.clone())
            .queue_focused_effect_update();
        }

        return Ok(());
      }

      if active_drag.is_from_floating {
        update_floating_window_position(
          window,
          window.native_properties().frame,
          &nearest_monitor,
          state,
        )?;
        window.set_active_drag(None);
        state.pending_sync.queue_focused_effect_update();
      } else {
        // Record the window's actual post-drag outer frame in
        // `last_rendered_rects` so animations glide smoothly from where
        // the user dropped it instead of teleporting back to pre-drag.
        let post_drag_frame = window.native_properties().frame;
        #[cfg(target_os = "windows")]
        let rendered_rect = window.total_border_delta().map_or_else(
          |_| post_drag_frame.clone(),
          |delta| post_drag_frame.apply_delta(&delta, None),
        );
        #[cfg(not(target_os = "windows"))]
        let rendered_rect = post_drag_frame;
        state
          .last_rendered_rects
          .insert(window.native().id(), rendered_rect);

        // Window is a temporary floating window that should be
        // reverted back to tiling.
        let window = drop_as_tiling_window(window, state, config)?;
        window.set_active_drag(None);
        state.pending_sync.queue_focused_effect_update();
      }
    }
    WindowContainer::TilingWindow(window) => {
      tracing::info!(
        "Tiling window move/resize ended: {}",
        window.as_window_container()?
      );

      let frame = window.native_properties().frame;

      // Keep `last_rendered_rects` synced with the resized frame so any
      // snap-back animation starts from the actual post-resize bounds.
      #[cfg(target_os = "windows")]
      let rendered_rect = window.total_border_delta().map_or_else(
        |_| frame.clone(),
        |delta| frame.apply_delta(&delta, None),
      );
      #[cfg(not(target_os = "windows"))]
      let rendered_rect = frame.clone();
      state
        .last_rendered_rects
        .insert(window.native().id(), rendered_rect);

      // In Monocle or Tabbed layout, do not write the full-pane frame
      // dimensions back into underlying split proportions.
      if !window
        .workspace()
        .is_some_and(|ws| ws.is_monocle_or_tabbed())
      {
        // Update the window's size based on the new frame position. This
        // means we use the actual window dimensions as the source of
        // truth.
        set_window_size(
          window.clone().into(),
          Some(LengthValue::from_px(frame.width())),
          Some(LengthValue::from_px(frame.height())),
          state,
        )?;
      }

      window.set_active_drag(None);

      // Force a redraw of the window to snap it back to its original
      // position. This is necessary when:
      // - The window is the only tiling window in the workspace.
      // - The window is not past the movement threshold for transitioning
      //   to floating while being dragged.
      // - Resizing in a direction that doesn't change the window's tiling
      //   size.
      state
        .pending_sync
        .queue_container_to_redraw(window.clone())
        .queue_focused_effect_update();
    }
  }

  Ok(())
}

/// Handles transition from temporary floating window to tiling window on
/// drag end.
#[allow(clippy::too_many_lines)]
fn drop_as_tiling_window(
  moved_window: &NonTilingWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  tracing::info!(
    "Tiling window drag ended: {}",
    moved_window.as_window_container()?
  );

  let mouse_pos = state.dispatcher.cursor_position()?;
  let mouse_workspace = state
    .monitor_at_point(&mouse_pos)
    .and_then(|monitor| monitor.displayed_workspace())
    .or_else(|| moved_window.workspace())
    .context("Couldn't find workspace for window drop.")?;

  // If the drag crosses onto a different monitor, flag any DPI mismatch
  // and re-center `floating_placement` on the destination workspace so
  // toggling back to floating later never teleports to the old monitor.
  if let Some(origin_monitor) = moved_window.monitor() {
    let dest_monitor_id = mouse_workspace.monitor().map(|m| m.id());
    if dest_monitor_id != Some(origin_monitor.id()) {
      if origin_monitor
        .has_dpi_difference(&mouse_workspace.clone().into())?
      {
        moved_window.set_has_pending_dpi_adjustment(true);
      }
      moved_window.set_floating_placement(
        moved_window
          .floating_placement()
          .translate_to_center(&mouse_workspace.to_rect()?),
      );
    }
  }

  // Respect Monocle / Tabbed / Columns / MasterStack workspace layout
  // invariants on drop instead of creating arbitrary nested splits.
  let target_layout =
    mouse_workspace.effective_layout(config.value.window_behavior.layout);
  if matches!(
    target_layout,
    TilingLayout::Monocle
      | TilingLayout::Tabbed
      | TilingLayout::Columns
      | TilingLayout::MasterStack
  ) {
    moved_window.set_insertion_target(None);
    if moved_window
      .workspace()
      .is_none_or(|ws| ws.id() != mouse_workspace.id())
    {
      move_container_within_tree(
        &moved_window.clone().into(),
        &mouse_workspace.clone().into(),
        mouse_workspace.child_count(),
        state,
      )?;
    }

    // `update_window_state(..., Tiling)` calls `layout_insertion_target`
    // once, inserts into the workspace's layout, and enforces
    // master_ratio.
    let moved_window = update_window_state(
      moved_window.as_window_container()?,
      WindowState::Tiling,
      state,
      config,
    )?;
    enforce_master_ratio(&mouse_workspace, config);
    state
      .pending_sync
      .queue_container_to_redraw(mouse_workspace);
    return Ok(moved_window);
  }

  // Get the workspace, split containers, and other windows under the
  // dragged window.
  let containers_at_pos = state
    .containers_at_point(&mouse_workspace.clone().into(), &mouse_pos)
    .into_iter()
    .filter(|container| container.id() != moved_window.id());

  // Get the deepest direction container under the dragged window.
  let target_parent: DirectionContainer = containers_at_pos
    .filter_map(|container| container.as_direction_container().ok())
    .fold(mouse_workspace.into(), |acc, container| {
      if container.ancestors().count() > acc.ancestors().count() {
        container
      } else {
        acc
      }
    });

  // If the target parent has no children (i.e. an empty workspace), then
  // add the window directly.
  if target_parent.tiling_children().count() == 0 {
    move_container_within_tree(
      &moved_window.clone().into(),
      &target_parent.clone().into(),
      0,
      state,
    )?;

    moved_window.set_insertion_target(None);

    return update_window_state(
      moved_window.as_window_container()?,
      WindowState::Tiling,
      state,
      config,
    );
  }

  let nearest_container = target_parent
    .children()
    .into_iter()
    .filter_map(|container| container.as_tiling_container().ok())
    .try_fold(None, |acc: Option<TilingContainer>, container| match acc {
      Some(acc) => {
        let is_nearer = acc.to_rect()?.distance_to_point(&mouse_pos)
          < container.to_rect()?.distance_to_point(&mouse_pos);

        anyhow::Ok(Some(if is_nearer { acc } else { container }))
      }
      None => Ok(Some(container)),
    })?
    .context("No nearest container.")?;

  let tiling_direction = target_parent.tiling_direction();
  let drop_position =
    drop_position(&mouse_pos, &nearest_container.to_rect()?);

  // Convert the temporary floating window directly to a `TilingWindow`
  // WITHOUT calling `update_window_state(..., Tiling)`. Under `Dwindle`
  // layout, `update_window_state` would invoke `dwindle_insertion_target`
  // and wrap `nearest_container` in a new split *before* we wrap or splice
  // it below `target_parent`, corrupting parent links in the container
  // tree.
  let target_workspace = target_parent
    .workspace()
    .context("Target parent has no workspace.")?;
  let tiling_window = moved_window
    .to_tiling(target_workspace.effective_gaps(&config.value.gaps));
  tiling_window.set_is_sticky(false);
  state.sticky_windows.remove(&tiling_window.id());

  replace_container(
    &tiling_window.clone().into(),
    &moved_window.parent().context("No parent.")?,
    moved_window.index(),
  )?;
  let moved_window: WindowContainer = tiling_window.into();

  let should_split = nearest_container.is_tiling_window()
    && match tiling_direction {
      TilingDirection::Horizontal => {
        drop_position == DropPosition::Top
          || drop_position == DropPosition::Bottom
      }
      TilingDirection::Vertical => {
        drop_position == DropPosition::Left
          || drop_position == DropPosition::Right
      }
    };

  if should_split {
    let split_container = SplitContainer::new(
      tiling_direction.inverse(),
      target_workspace.effective_gaps(&config.value.gaps),
    );

    wrap_in_split_container(
      &split_container,
      &target_parent.clone().into(),
      &[nearest_container],
    )?;

    let target_index = match drop_position {
      DropPosition::Top | DropPosition::Left => 0,
      _ => 1,
    };

    move_container_within_tree(
      &moved_window.clone().into(),
      &split_container.into(),
      target_index,
      state,
    )?;
  } else {
    let target_index = match drop_position {
      DropPosition::Top | DropPosition::Left => nearest_container.index(),
      _ => nearest_container.index() + 1,
    };

    move_container_within_tree(
      &moved_window.clone().into(),
      &target_parent.clone().into(),
      target_index,
      state,
    )?;
  }

  let _ = state.emit_event_lazy(&SubscribableEvent::WindowUpdated, || {
    Ok(WmEvent::WindowUpdated {
      updated_window: moved_window.to_dto()?,
    })
  });

  state
    .pending_sync
    .queue_container_to_redraw(target_parent)
    .queue_workspace_to_reorder(target_workspace)
    .queue_focused_effect_update();

  Ok(moved_window)
}

/// Computes the drop-zone preview rect for managed layouts (`Monocle`,
/// `Columns`, `MasterStack`), or `None` to fall back to nearest-container
/// half-rect splitting (`Manual`, `Dwindle`).
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn layout_drop_preview_rect(
  layout: TilingLayout,
  workspace_rect: &Rect,
  tiling_direction: &TilingDirection,
  existing_tiling_count: usize,
  master_ratio: f32,
) -> Option<Rect> {
  match layout {
    TilingLayout::Monocle | TilingLayout::Tabbed => {
      Some(workspace_rect.clone())
    }
    TilingLayout::Columns | TilingLayout::Scrolling => {
      if existing_tiling_count == 0 {
        return Some(workspace_rect.clone());
      }
      let next_cols =
        i32::try_from(existing_tiling_count + 1).unwrap_or(2);
      let col_w = (workspace_rect.width() / next_cols).max(1);
      Some(Rect {
        left: workspace_rect.right - col_w,
        top: workspace_rect.top,
        right: workspace_rect.right,
        bottom: workspace_rect.bottom,
      })
    }
    TilingLayout::CenteredMaster | TilingLayout::Grid => {
      if existing_tiling_count == 0 {
        return Some(workspace_rect.clone());
      }
      let half_w = (workspace_rect.width() / 2).max(1);
      Some(Rect {
        left: workspace_rect.right - half_w,
        top: workspace_rect.top,
        right: workspace_rect.right,
        bottom: workspace_rect.bottom,
      })
    }
    TilingLayout::MasterStack => {
      if existing_tiling_count == 0 {
        return Some(workspace_rect.clone());
      }
      let ratio = master_ratio.clamp(0.1, 0.9);
      let next_stack_count =
        i32::try_from(existing_tiling_count).unwrap_or(1).max(1);
      match tiling_direction {
        TilingDirection::Horizontal => {
          let master_w =
            ((workspace_rect.width() as f32) * ratio).round() as i32;
          let stack_left =
            (workspace_rect.left + master_w).min(workspace_rect.right - 1);
          let slot_h = (workspace_rect.height() / next_stack_count).max(1);
          Some(Rect {
            left: stack_left,
            top: workspace_rect.bottom - slot_h,
            right: workspace_rect.right,
            bottom: workspace_rect.bottom,
          })
        }
        TilingDirection::Vertical => {
          let master_h =
            ((workspace_rect.height() as f32) * ratio).round() as i32;
          let stack_top =
            (workspace_rect.top + master_h).min(workspace_rect.bottom - 1);
          let slot_w = (workspace_rect.width() / next_stack_count).max(1);
          Some(Rect {
            left: workspace_rect.right - slot_w,
            top: stack_top,
            right: workspace_rect.right,
            bottom: workspace_rect.bottom,
          })
        }
      }
    }
    TilingLayout::Manual | TilingLayout::Dwindle => None,
  }
}

/// Computes the screen rectangle where a dragged tiling window would land
/// if dropped at `mouse_pos`, for rendering the live drop-zone preview
/// overlay.
#[cfg(target_os = "windows")]
pub(crate) fn compute_drop_preview_rect(
  dragged_window: &WindowContainer,
  mouse_pos: &Point,
  state: &WmState,
  config: &UserConfig,
) -> Option<Rect> {
  let mouse_workspace = state
    .monitor_at_point(mouse_pos)
    .and_then(|monitor| monitor.displayed_workspace())
    .or_else(|| dragged_window.workspace())?;

  let layout =
    mouse_workspace.effective_layout(config.value.window_behavior.layout);
  let ws_rect = if layout == TilingLayout::Tabbed {
    mouse_workspace.tabbed_content_rect().ok()?
  } else {
    mouse_workspace.to_rect().ok()?
  };
  let existing_tiling_count = mouse_workspace
    .descendants()
    .filter(|c| c.is_tiling_window() && c.id() != dragged_window.id())
    .count();
  let master_ratio = mouse_workspace
    .effective_master_ratio(config.value.window_behavior.master_ratio);

  if let Some(layout_rect) = layout_drop_preview_rect(
    layout,
    &ws_rect,
    &mouse_workspace.tiling_direction(),
    existing_tiling_count,
    master_ratio,
  ) {
    return Some(layout_rect);
  }

  let containers_at_pos = state
    .containers_at_point(&mouse_workspace.clone().into(), mouse_pos)
    .into_iter()
    .filter(|container| container.id() != dragged_window.id());

  let target_parent: DirectionContainer = containers_at_pos
    .filter_map(|container| container.as_direction_container().ok())
    .fold(mouse_workspace.into(), |acc, container| {
      if container.ancestors().count() > acc.ancestors().count() {
        container
      } else {
        acc
      }
    });

  if target_parent.tiling_children().count() == 0 {
    return target_parent.to_rect().ok();
  }

  let nearest_container = target_parent
    .children()
    .into_iter()
    .filter_map(|container| container.as_tiling_container().ok())
    .fold(None, |acc: Option<(TilingContainer, f32)>, container| {
      let Ok(rect) = container.to_rect() else {
        return acc;
      };
      let dist = rect.distance_to_point(mouse_pos);
      match acc {
        Some((prev, prev_dist)) if prev_dist < dist => {
          Some((prev, prev_dist))
        }
        _ => Some((container, dist)),
      }
    })
    .map(|(container, _)| container)?;

  let nearest_rect = nearest_container.to_rect().ok()?;
  Some(drop_preview_half_rect(
    &nearest_rect,
    &drop_position(mouse_pos, &nearest_rect),
  ))
}

/// Computes the half-rect preview overlay inside `target_rect` for a
/// resolved `DropPosition`.
#[cfg(any(target_os = "windows", test))]
fn drop_preview_half_rect(
  target_rect: &Rect,
  position: &DropPosition,
) -> Rect {
  let half_w = target_rect.width() / 2;
  let half_h = target_rect.height() / 2;

  match position {
    DropPosition::Left => Rect {
      left: target_rect.left,
      top: target_rect.top,
      right: target_rect.left + half_w,
      bottom: target_rect.bottom,
    },
    DropPosition::Right => Rect {
      left: target_rect.right - half_w,
      top: target_rect.top,
      right: target_rect.right,
      bottom: target_rect.bottom,
    },
    DropPosition::Top => Rect {
      left: target_rect.left,
      top: target_rect.top,
      right: target_rect.right,
      bottom: target_rect.top + half_h,
    },
    DropPosition::Bottom => Rect {
      left: target_rect.left,
      top: target_rect.bottom - half_h,
      right: target_rect.right,
      bottom: target_rect.bottom,
    },
  }
}

/// Represents where the window was dropped over another.
#[derive(Debug, Clone, PartialEq)]
enum DropPosition {
  Top,
  Bottom,
  Left,
  Right,
}

/// Gets the drop position for a window based on the mouse position.
///
/// Divides the window rect into four diagonal quadrants normalized by
/// width and height so top/bottom and left/right drop zones stay balanced
/// even on wide or tall windows.
fn drop_position(mouse_pos: &Point, rect: &Rect) -> DropPosition {
  let center = rect.center_point();
  let delta_x = f64::from(mouse_pos.x - center.x);
  let delta_y = f64::from(mouse_pos.y - center.y);

  let norm_x = delta_x.abs() / f64::from(rect.width().max(1));
  let norm_y = delta_y.abs() / f64::from(rect.height().max(1));

  if norm_x > norm_y {
    // Window is in the left or right triangle.
    if delta_x > 0.0 {
      DropPosition::Right
    } else {
      DropPosition::Left
    }
  } else {
    // Window is in the top or bottom triangle.
    if delta_y > 0.0 {
      DropPosition::Bottom
    } else {
      DropPosition::Top
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn drop_position_normalizes_wide_rects() {
    // Ultrawide window: 2000x400, center (1000, 200).
    // Point (1200, 50): dx=+200 (10% of width), dy=-150 (37.5% of height).
    // Should clearly resolve to Top rather than Right.
    let rect = Rect::from_xy(0, 0, 2000, 400);
    assert_eq!(
      drop_position(&Point { x: 1200, y: 50 }, &rect),
      DropPosition::Top
    );
    assert_eq!(
      drop_position(&Point { x: 1850, y: 200 }, &rect),
      DropPosition::Right
    );
  }

  #[test]
  fn drop_preview_half_rect_splits_all_four_edges() {
    let target = Rect::from_xy(100, 50, 800, 600);
    assert_eq!(
      drop_preview_half_rect(&target, &DropPosition::Left),
      Rect::from_xy(100, 50, 400, 600)
    );
    assert_eq!(
      drop_preview_half_rect(&target, &DropPosition::Right),
      Rect::from_xy(500, 50, 400, 600)
    );
    assert_eq!(
      drop_preview_half_rect(&target, &DropPosition::Top),
      Rect::from_xy(100, 50, 800, 300)
    );
    assert_eq!(
      drop_preview_half_rect(&target, &DropPosition::Bottom),
      Rect::from_xy(100, 350, 800, 300)
    );
  }

  #[test]
  fn layout_drop_preview_rect_handles_monocle_columns_and_master_stack() {
    let ws = Rect::from_xy(0, 0, 1920, 1080);

    // Monocle and Tabbed preview the full content rect.
    assert_eq!(
      layout_drop_preview_rect(
        TilingLayout::Monocle,
        &ws,
        &TilingDirection::Horizontal,
        3,
        0.55
      ),
      Some(ws.clone())
    );
    assert_eq!(
      layout_drop_preview_rect(
        TilingLayout::Tabbed,
        &ws,
        &TilingDirection::Horizontal,
        3,
        0.55
      ),
      Some(ws.clone())
    );

    // Columns with 2 existing windows previews the new rightmost 1/3
    // strip.
    assert_eq!(
      layout_drop_preview_rect(
        TilingLayout::Columns,
        &ws,
        &TilingDirection::Horizontal,
        2,
        0.55
      ),
      Some(Rect::from_xy(1280, 0, 640, 1080))
    );

    // MasterStack (landscape, 1 existing master) previews the entire right
    // stack pane `(1 - 0.55) = 45%`.
    let ms1 = layout_drop_preview_rect(
      TilingLayout::MasterStack,
      &ws,
      &TilingDirection::Horizontal,
      1,
      0.55,
    )
    .unwrap();
    assert_eq!(ms1, Rect::from_xy(1056, 0, 864, 1080));

    // MasterStack (landscape, 2 existing windows -> 1 master + 1 stack)
    // previews the bottom half of the right stack column.
    let ms2 = layout_drop_preview_rect(
      TilingLayout::MasterStack,
      &ws,
      &TilingDirection::Horizontal,
      2,
      0.55,
    )
    .unwrap();
    assert_eq!(ms2, Rect::from_xy(1056, 540, 864, 540));

    // Portrait MasterStack (vertical, 2 existing windows) previews the
    // bottom-right horizontal stack slot.
    let portrait = Rect::from_xy(0, 0, 1080, 1920);
    let ms_portrait = layout_drop_preview_rect(
      TilingLayout::MasterStack,
      &portrait,
      &TilingDirection::Vertical,
      2,
      0.5,
    )
    .unwrap();
    assert_eq!(ms_portrait, Rect::from_xy(540, 960, 540, 960));

    // Manual & Dwindle delegate to nearest-container half-rect logic.
    assert_eq!(
      layout_drop_preview_rect(
        TilingLayout::Manual,
        &ws,
        &TilingDirection::Horizontal,
        2,
        0.55
      ),
      None
    );
    assert_eq!(
      layout_drop_preview_rect(
        TilingLayout::Dwindle,
        &ws,
        &TilingDirection::Horizontal,
        2,
        0.55
      ),
      None
    );
  }

  #[test]
  fn dwindle_direct_tiling_replacement_keeps_single_parent_tree_invariant()
  {
    use crate::models::{Monitor, TilingWindow, Workspace};

    // Simulate dropping a dragged temporary floating window onto the top
    // half of `nearest` in a `Dwindle` horizontal workspace: converting
    // via `to_tiling` + `replace_container` + `wrap_in_split_container`
    // must preserve strict single-parent tree integrity with zero
    // duplicate child references.
    let nearest = TilingWindow::mock().call();
    let dragged = NonTilingWindow::mock().call();
    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![nearest.clone().into()])
      .non_tiling_windows(vec![dragged.clone()])
      .call();
    let _monitor = Monitor::mock()
      .bounds(Rect::from_xy(0, 0, 1920, 1080))
      .working_area(Rect::from_xy(0, 0, 1920, 1080))
      .workspaces(vec![ws.clone()])
      .call();
    ws.set_default_layout(TilingLayout::Dwindle);

    let tiling = dragged.to_tiling(wm_common::GapsConfig::default());
    replace_container(
      &tiling.clone().into(),
      &ws.clone().into(),
      dragged.index(),
    )
    .unwrap();

    let split = SplitContainer::new(
      TilingDirection::Vertical,
      wm_common::GapsConfig::default(),
    );
    wrap_in_split_container(
      &split,
      &ws.clone().into(),
      &[nearest.clone().into()],
    )
    .unwrap();

    // Detach `tiling` from `ws` and attach at index 0 inside `split`.
    crate::commands::container::detach_container(tiling.clone().into())
      .unwrap();
    crate::commands::container::attach_container(
      &tiling.clone().into(),
      &split.clone().into(),
      Some(0),
    )
    .unwrap();

    // Verify strict parent/child consistency across the entire workspace.
    assert_eq!(ws.child_count(), 1);
    assert_eq!(ws.children()[0].id(), split.id());
    assert_eq!(split.parent().map(|p| p.id()), Some(ws.id()));
    assert_eq!(split.child_count(), 2);
    assert_eq!(split.children()[0].id(), tiling.id());
    assert_eq!(split.children()[1].id(), nearest.id());
    assert_eq!(tiling.parent().map(|p| p.id()), Some(split.id()));
    assert_eq!(nearest.parent().map(|p| p.id()), Some(split.id()));
  }
}

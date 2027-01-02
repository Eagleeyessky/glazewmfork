use anyhow::Context;
#[cfg(target_os = "macos")]
use wm_common::try_warn;
#[cfg(target_os = "windows")]
use wm_common::{
  ActiveDrag, ActiveDragOperation, SubscribableEvent, WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::{
  suppress_modifier_menu, NativeWindowWindowsExt, WindowZOrder,
  SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE,
  SWP_NOZORDER,
};
use wm_platform::{MouseButton, MouseControlEvent, MouseEvent};
#[cfg(any(target_os = "windows", test))]
use wm_platform::{Point, Rect};

#[cfg(any(target_os = "windows", test))]
use crate::wm_state::ResizeEdge;
use crate::{
  commands::container::set_focused_descendant, traits::CommonGetters,
  user_config::UserConfig, wm_state::WmState,
};
#[cfg(target_os = "windows")]
use crate::{
  commands::general::{
    cancel_window_animation, clear_border_overlay_follower,
    clear_drag_preview_animation,
  },
  events::{handle_window_moved_or_resized_end, update_drag_state},
  traits::WindowGetters,
  wm_state::{ActiveMouseControl, MouseControlMode},
};
#[cfg(target_os = "macos")]
use crate::{
  events::handle_window_moved_or_resized_end, traits::WindowGetters,
};

#[allow(clippy::too_many_lines)]
pub fn handle_mouse_move(
  event: &MouseEvent,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  // Ignore mouse move events if the WM is paused. The mouse listener
  // should anyways be disabled when the WM is paused, but this is just in
  // case any events slipped through while disabling.
  if state.is_paused {
    return Ok(());
  }

  // On macOS, detect when a window drag operation has ended by listening
  // to the release of left click.
  //
  // This cannot be used for Windows, since it leads to race conditions
  // where the mouse event comes in before the `MovedOrResized` event with
  // `is_interactive_end`. For example, if the user drags to maximize a
  // window, the WS_MAXIMIZED state is sometimes set after the mouse event.
  #[cfg(target_os = "macos")]
  if let MouseEvent::ButtonUp { button, .. } = event {
    if *button == MouseButton::Left {
      let active_drag_windows = state
        .windows()
        .into_iter()
        .filter(|window| window.active_drag().is_some());

      // Only one window should ever be actively dragged at a time, but
      // just in case, iterate over all active drag windows.
      for window in active_drag_windows {
        let new_rect = try_warn!(window.native().frame());

        window.update_native_properties(|properties| {
          properties.frame = new_rect;
        });

        handle_window_moved_or_resized_end(&window, state, config)?;
      }
    }

    return Ok(());
  }

  if let MouseEvent::Move {
    pressed_buttons,
    // LINT: `window_below_cursor` is only used on macOS.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    window_below_cursor,
    position,
    ..
  } = event
  {
    // Ignore focus-follows-cursor while dragging or resizing a window.
    #[cfg(target_os = "windows")]
    if state.active_mouse_control.is_some() {
      return Ok(());
    }

    // Ignore event if left/right-click is down. Otherwise, this causes
    // focus to jitter when a window is being resized by its drag
    // handles. Also ignore if the OS focused window isn't the same as
    // the WM's focused window.
    if pressed_buttons.contains(&MouseButton::Left)
      || pressed_buttons.contains(&MouseButton::Right)
      || !state.is_focus_synced
      || !config.value.general.focus_follows_cursor
    {
      return Ok(());
    }

    let window_under_cursor = {
      #[cfg(target_os = "macos")]
      {
        window_below_cursor.and_then(|window_id| {
          use crate::traits::WindowGetters;

          state
            .windows()
            .into_iter()
            .find(|w| w.native().id() == window_id)
        })
      }
      #[cfg(target_os = "windows")]
      {
        state
          .dispatcher
          .window_from_point(position)?
          .and_then(|native| state.window_from_native(&native))
      }
    };

    // Set focus to whichever window is currently under the cursor.
    if let Some(window) = window_under_cursor {
      let focused_container =
        state.focused_container().context("No focused container.")?;

      if focused_container.id() != window.id() {
        set_focused_descendant(&window.as_container(), None);
        state.pending_sync.queue_focus_change();
      }
    } else {
      // Focus the monitor if no window is under the cursor. Ignore
      // transient coordinates outside any known monitor rect.
      let Some(cursor_monitor) = state.monitor_at_point(position) else {
        return Ok(());
      };

      let focused_monitor = state
        .focused_container()
        .context("No focused container.")?
        .monitor()
        .context("Focused container has no monitor.")?;

      // Avoid setting focus to the same monitor, and avoid focusing a
      // hidden scratchpad on an otherwise-empty monitor.
      if cursor_monitor.id() != focused_monitor.id() {
        let target = cursor_monitor
          .displayed_workspace()
          .and_then(|ws| {
            let found = ws
              .descendant_focus_order()
              .find(|c| !state.hidden_scratchpads.contains(&c.id()));
            found.or_else(|| Some(ws.into()))
          })
          .unwrap_or_else(|| cursor_monitor.as_container());
        set_focused_descendant(&target, None);
        state.pending_sync.queue_focus_change();
      }
    }
  }

  Ok(())
}

/// Handles click-swallowed Hyprland/Astur-style modifier + mouse move and
/// resize events from `MouseControlsHook`.
#[cfg_attr(
  not(target_os = "windows"),
  allow(
    unused_variables,
    clippy::needless_pass_by_value,
    clippy::unnecessary_wraps
  )
)]
#[allow(clippy::too_many_lines)]
pub fn handle_mouse_control(
  event: MouseControlEvent,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  #[cfg(target_os = "windows")]
  {
    match event {
      MouseControlEvent::MoveStart { position }
      | MouseControlEvent::ResizeStart { position }
        if state.is_paused
          || !config.value.general.mouse_controls.enabled =>
      {
        let _ = position;
      }
      MouseControlEvent::MoveStart { position } => {
        start_active_mouse_control(position, false, state, config)?;
      }
      MouseControlEvent::ResizeStart { position } => {
        start_active_mouse_control(position, true, state, config)?;
      }
      MouseControlEvent::DragMove { position } => {
        apply_mouse_control_move(&position, state, config)?;
      }
      MouseControlEvent::DragEnd { position } => {
        if let Some(pos) = position {
          if state.active_mouse_control.is_some() {
            apply_mouse_control_move(&pos, state, config)?;
          }
        }
        finish_active_mouse_control(state, config)?;
      }
    }
  }

  Ok(())
}

/// Applies a cursor position update to an active modifier + mouse move or
/// resize session.
#[cfg(target_os = "windows")]
fn apply_mouse_control_move(
  position: &Point,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  const MIN_RESIZE_WIDTH: i32 = 150;
  const MIN_RESIZE_HEIGHT: i32 = 100;

  let Some(active) = state.active_mouse_control.clone() else {
    return Ok(());
  };

  let Some(window) = state
    .container_by_id(active.window_id)
    .and_then(|c| c.as_window_container().ok())
  else {
    state.active_mouse_control = None;
    clear_drag_preview_animation();
    state.drag_preview_overlay.hide();
    return Ok(());
  };

  let dx = position.x - active.start_cursor.x;
  let dy = position.y - active.start_cursor.y;

  let (new_visible_rect, flags) = match active.mode {
    MouseControlMode::Move => (
      Rect {
        left: active.start_frame.left + dx,
        top: active.start_frame.top + dy,
        right: active.start_frame.right + dx,
        bottom: active.start_frame.bottom + dy,
      },
      SWP_NOACTIVATE
        | SWP_NOSIZE
        | SWP_NOZORDER
        | SWP_NOOWNERZORDER
        | SWP_ASYNCWINDOWPOS,
    ),
    MouseControlMode::Resize(edge) => (
      compute_resized_rect(
        &active.start_frame,
        edge,
        dx,
        dy,
        MIN_RESIZE_WIDTH,
        MIN_RESIZE_HEIGHT,
      ),
      SWP_NOACTIVATE
        | SWP_NOZORDER
        | SWP_NOOWNERZORDER
        | SWP_ASYNCWINDOWPOS,
    ),
  };

  let win32_rect =
    new_visible_rect.apply_delta(&active.total_border_delta, None);
  let _ = window.native().set_window_pos(
    &WindowZOrder::Normal,
    &win32_rect,
    flags,
  );

  window.update_native_properties(|properties| {
    properties.frame = new_visible_rect.clone();
  });

  if matches!(active.mode, MouseControlMode::Move) {
    update_drag_state(
      &window,
      &new_visible_rect,
      Some(position),
      state,
      config,
    )?;
  }

  Ok(())
}

/// Starts a modifier + mouse move or resize session on the managed window
/// under `position`.
#[cfg(target_os = "windows")]
fn start_active_mouse_control(
  position: Point,
  is_resize: bool,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  // Cleanly conclude any stale session before starting a new one.
  if state.active_mouse_control.is_some() {
    finish_active_mouse_control(state, config)?;
  }

  let Some(window) = state
    .dispatcher
    .window_from_point(&position)?
    .and_then(|native| state.window_from_native(&native))
  else {
    return Ok(());
  };

  // Never start manual drag/resize on minimized or fullscreen windows.
  if matches!(
    window.state(),
    WindowState::Minimized | WindowState::Fullscreen(_)
  ) {
    return Ok(());
  }

  if is_resize {
    if !window.native().is_resizable().unwrap_or(true) {
      return Ok(());
    }
    // Do not resize tiling windows inside a Monocle or Tabbed workspace,
    // where hidden splits would be distorted invisibly.
    if window.is_tiling_window()
      && window
        .workspace()
        .is_some_and(|ws| ws.is_monocle_or_tabbed())
    {
      return Ok(());
    }
  }

  // Suppress Alt menu-bar (`SC_KEYMENU`) and Win Start Menu popups when
  // the user releases the modifier key.
  suppress_modifier_menu();

  let focus_changed = state
    .focused_container()
    .is_none_or(|c| c.id() != window.id());

  if focus_changed || !state.is_focus_synced {
    set_focused_descendant(&window.as_container(), None);
    state.is_focus_synced = false;
    let _ = window.native().focus();
    if focus_changed {
      state.emit_event_lazy(&SubscribableEvent::FocusChanged, || {
        Ok(WmEvent::FocusChanged {
          focused_container: window.to_dto()?,
        })
      })?;
    }
  }

  cancel_window_animation(window.native().id());
  clear_border_overlay_follower();
  state.border_overlay.hide();

  let frame = window
    .native()
    .frame()
    .unwrap_or_else(|_| window.native_properties().frame);
  let total_border_delta = window
    .total_border_delta()
    .unwrap_or_else(|_| wm_platform::RectDelta::zero());

  window.update_native_properties(|properties| {
    properties.frame = frame.clone();
  });

  let (mode, operation) = if is_resize {
    (
      MouseControlMode::Resize(compute_resize_edge(&position, &frame)),
      ActiveDragOperation::Resize,
    )
  } else {
    (MouseControlMode::Move, ActiveDragOperation::Move)
  };

  window.set_active_drag(Some(ActiveDrag {
    operation: Some(operation),
    is_from_floating: matches!(window.state(), WindowState::Floating(_)),
    initial_position: frame.clone(),
  }));

  state.active_mouse_control = Some(ActiveMouseControl {
    window_id: window.id(),
    mode,
    start_cursor: position,
    start_frame: frame,
    total_border_delta,
  });

  Ok(())
}

/// Concludes an active modifier + mouse drag/resize session cleanly.
#[cfg(target_os = "windows")]
fn finish_active_mouse_control(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(active) = state.active_mouse_control.take() else {
    return Ok(());
  };

  let Some(window) = state
    .container_by_id(active.window_id)
    .and_then(|c| c.as_window_container().ok())
  else {
    clear_drag_preview_animation();
    state.drag_preview_overlay.hide();
    return Ok(());
  };

  if let Ok(actual_frame) = window.native().frame() {
    window.update_native_properties(|properties| {
      properties.frame = actual_frame;
    });
  }

  handle_window_moved_or_resized_end(&window, state, config)
}

/// Divides `frame` into a 3x3 grid and maps `cursor` to the nearest
/// interactive resize edge or corner (matching Hyprland/Astur behavior).
#[cfg(any(target_os = "windows", test))]
fn compute_resize_edge(cursor: &Point, frame: &Rect) -> ResizeEdge {
  let w = frame.width().max(1);
  let h = frame.height().max(1);
  let rel_x = f64::from(cursor.x - frame.left) / f64::from(w);
  let rel_y = f64::from(cursor.y - frame.top) / f64::from(h);

  let horiz = if rel_x < 0.33 {
    -1
  } else {
    i32::from(rel_x > 0.67)
  };
  let vert = if rel_y < 0.33 {
    -1
  } else {
    i32::from(rel_y > 0.67)
  };

  match (horiz, vert) {
    (-1, -1) => ResizeEdge::TopLeft,
    (1, -1) => ResizeEdge::TopRight,
    (-1, 1) => ResizeEdge::BottomLeft,
    // Center defaults to bottom-right (classic Hyprland behavior).
    (1, 1) | (0, 0) => ResizeEdge::BottomRight,
    (-1, 0) => ResizeEdge::Left,
    (1, 0) => ResizeEdge::Right,
    (0, -1) => ResizeEdge::Top,
    _ => ResizeEdge::Bottom,
  }
}

/// Computes a resized rectangle from `start_frame`, `edge`, cursor delta
/// `(dx, dy)`, and minimum size constraints.
#[cfg(any(target_os = "windows", test))]
fn compute_resized_rect(
  start_frame: &Rect,
  edge: ResizeEdge,
  dx: i32,
  dy: i32,
  min_width: i32,
  min_height: i32,
) -> Rect {
  let mut left = start_frame.left;
  let mut top = start_frame.top;
  let mut right = start_frame.right;
  let mut bottom = start_frame.bottom;

  match edge {
    ResizeEdge::Left | ResizeEdge::TopLeft | ResizeEdge::BottomLeft => {
      left = (start_frame.left + dx).min(start_frame.right - min_width);
    }
    ResizeEdge::Right | ResizeEdge::TopRight | ResizeEdge::BottomRight => {
      right = (start_frame.right + dx).max(start_frame.left + min_width);
    }
    ResizeEdge::Top | ResizeEdge::Bottom => {}
  }

  match edge {
    ResizeEdge::Top | ResizeEdge::TopLeft | ResizeEdge::TopRight => {
      top = (start_frame.top + dy).min(start_frame.bottom - min_height);
    }
    ResizeEdge::Bottom
    | ResizeEdge::BottomLeft
    | ResizeEdge::BottomRight => {
      bottom = (start_frame.bottom + dy).max(start_frame.top + min_height);
    }
    ResizeEdge::Left | ResizeEdge::Right => {}
  }

  Rect {
    left,
    top,
    right,
    bottom,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn compute_resize_edge_maps_corners_edges_and_center() {
    let frame = Rect::from_xy(0, 0, 900, 600);
    assert_eq!(
      compute_resize_edge(&Point { x: 50, y: 50 }, &frame),
      ResizeEdge::TopLeft
    );
    assert_eq!(
      compute_resize_edge(&Point { x: 850, y: 50 }, &frame),
      ResizeEdge::TopRight
    );
    assert_eq!(
      compute_resize_edge(&Point { x: 50, y: 550 }, &frame),
      ResizeEdge::BottomLeft
    );
    assert_eq!(
      compute_resize_edge(&Point { x: 850, y: 550 }, &frame),
      ResizeEdge::BottomRight
    );
    assert_eq!(
      compute_resize_edge(&Point { x: 450, y: 50 }, &frame),
      ResizeEdge::Top
    );
    assert_eq!(
      compute_resize_edge(&Point { x: 50, y: 300 }, &frame),
      ResizeEdge::Left
    );
    assert_eq!(
      compute_resize_edge(&Point { x: 450, y: 300 }, &frame),
      ResizeEdge::BottomRight
    );
  }

  #[test]
  fn compute_resized_rect_clamps_to_min_dimensions() {
    let start = Rect::from_xy(100, 100, 500, 400);

    // Dragging top-left past opposite corner clamps at min size (150x100).
    let clamped = compute_resized_rect(
      &start,
      ResizeEdge::TopLeft,
      900,
      900,
      150,
      100,
    );
    assert_eq!(clamped.right, 600);
    assert_eq!(clamped.bottom, 500);
    assert_eq!(clamped.width(), 150);
    assert_eq!(clamped.height(), 100);

    // Dragging bottom-right expands normally.
    let expanded = compute_resized_rect(
      &start,
      ResizeEdge::BottomRight,
      80,
      -50,
      150,
      100,
    );
    assert_eq!(expanded, Rect::from_xy(100, 100, 580, 350));

    // Edge-only drag preserves orthogonal axis.
    let left_only =
      compute_resized_rect(&start, ResizeEdge::Left, -40, 200, 150, 100);
    assert_eq!(left_only, Rect::from_xy(60, 100, 540, 400));
  }
}

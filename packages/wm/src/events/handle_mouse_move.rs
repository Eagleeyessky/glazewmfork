use anyhow::Context;
#[cfg(target_os = "macos")]
use wm_common::try_warn;
#[cfg(target_os = "windows")]
use wm_common::MouseControlModifier;
#[cfg(target_os = "windows")]
use wm_platform::{
  is_virtual_key_down, NativeWindowWindowsExt, Point, Rect, ResizeEdge,
};
use wm_platform::{MouseButton, MouseEvent};

use crate::{
  commands::container::set_focused_descendant, traits::CommonGetters,
  user_config::UserConfig, wm_state::WmState,
};
#[cfg(target_os = "macos")]
use crate::{
  events::handle_window_moved_or_resized_end, traits::WindowGetters,
};
#[cfg(target_os = "windows")]
use crate::traits::WindowGetters;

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

  // Hyprland/Astur-style modifier + mouse controls (Windows-only):
  // - Modifier + Left-click anywhere on a window: initiate native smooth
  //   interactive drag (integrating with tiling drop-zone previews).
  // - Modifier + Right-click anywhere on a window: initiate native smooth
  //   interactive resize from the nearest corner/edge.
  #[cfg(target_os = "windows")]
  if let MouseEvent::ButtonDown {
    button, position, ..
  } = event
  {
    let mouse_cfg = &config.value.general.mouse_controls;
    if mouse_cfg.enabled && is_modifier_held(mouse_cfg.modifier) {
      if let Some(window) = state
        .dispatcher
        .window_from_point(position)?
        .and_then(|native| state.window_from_native(&native))
      {
        if state
          .focused_container()
          .is_none_or(|c| c.id() != window.id())
        {
          set_focused_descendant(&window.as_container(), None);
          let _ = window.native().focus();
        }

        match button {
          MouseButton::Left => {
            let _ = window.native().begin_interactive_move();
          }
          MouseButton::Right => {
            let frame = window.native_properties().frame;
            let edge = compute_resize_edge(position, &frame);
            let _ = window.native().begin_interactive_resize(edge);
          }
        }
      }
    }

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

      // Avoid setting focus to the same monitor.
      if cursor_monitor.id() != focused_monitor.id() {
        set_focused_descendant(&cursor_monitor.as_container(), None);
        state.pending_sync.queue_focus_change();
      }
    }
  }

  Ok(())
}

/// Checks whether the configured Hyprland-style mouse control modifier is
/// currently held down.
#[cfg(target_os = "windows")]
fn is_modifier_held(modifier: MouseControlModifier) -> bool {
  const VK_SHIFT: u16 = 0x10;
  const VK_CONTROL: u16 = 0x11;
  const VK_MENU: u16 = 0x12;
  const VK_LWIN: u16 = 0x5B;
  const VK_RWIN: u16 = 0x5C;

  match modifier {
    MouseControlModifier::Alt => is_virtual_key_down(VK_MENU),
    MouseControlModifier::Win => {
      is_virtual_key_down(VK_LWIN) || is_virtual_key_down(VK_RWIN)
    }
    MouseControlModifier::CtrlAlt => {
      is_virtual_key_down(VK_CONTROL) && is_virtual_key_down(VK_MENU)
    }
    MouseControlModifier::AltShift => {
      is_virtual_key_down(VK_MENU) && is_virtual_key_down(VK_SHIFT)
    }
  }
}

/// Divides `frame` into a 3x3 grid and maps `cursor` to the nearest
/// interactive resize edge or corner (matching Hyprland/Astur behavior).
#[cfg(target_os = "windows")]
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

#[cfg(all(test, target_os = "windows"))]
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
}

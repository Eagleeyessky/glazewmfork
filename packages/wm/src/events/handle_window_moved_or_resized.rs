use std::{
  collections::HashMap,
  time::{Duration, Instant},
};

use anyhow::Context;
use wm_common::{
  try_warn, ActiveDrag, ActiveDragOperation, DisplayState,
  FloatingStateConfig, FullscreenStateConfig, HideMethod, WindowState,
};
#[cfg(target_os = "macos")]
use wm_platform::{LengthValue, MouseButton, RectDelta};
use wm_platform::{NativeWindow, Rect, WindowId};
#[cfg(target_os = "windows")]
use wm_platform::{NativeWindowWindowsExt, OverlayStyle};

#[cfg(target_os = "windows")]
use crate::commands::general::{
  animate_drag_preview, clear_drag_preview_animation,
  has_active_animation_track, is_matching_finished_anim_echo,
};
use crate::{
  commands::{
    container::{flatten_split_container, move_container_within_tree},
    general::{cancel_window_animation, clear_border_overlay_follower},
    window::update_window_state,
  },
  events::handle_window_moved_or_resized_end,
  models::{Monitor, NonTilingWindow, WindowContainer},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

#[allow(clippy::too_many_lines)]
pub fn handle_window_moved_or_resized(
  native_window: &NativeWindow,
  // LINT: `is_interactive_start` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  is_interactive_start: bool,
  // LINT: `is_interactive_end` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  is_interactive_end: bool,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    // Ignore OS `EVENT_OBJECT_LOCATIONCHANGE` echoes while a manual
    // modifier + mouse drag/resize owns this window, OR while GlazeWM's
    // own DWM animation worker is stepping this window (prevents
    // clobbering floating placements, `Spring` overshoot false-fullscreen
    // triggers, and hundreds of wasted DWM syscalls/sec).
    #[cfg(target_os = "windows")]
    if state
      .active_mouse_control
      .as_ref()
      .is_some_and(|mc| mc.window_id == window.id())
      || (!is_interactive_start
        && !is_interactive_end
        && has_active_animation_track(window.native().id()))
    {
      return Ok(());
    }

    // Ignore events for minimized windows BEFORE mutating
    // `properties.frame` or `shadow_borders` (Windows frequently emits
    // `LOCATIONCHANGE` to `(-32000, -32000)` before
    // `EVENT_SYSTEM_MINIMIZESTART`, which would otherwise clobber cached
    // bounds/shadow borders and trigger a redraw that immediately
    // un-minimizes the window!).
    if window.active_drag().is_none()
      && try_warn!(window.native().is_minimized())
    {
      return Ok(());
    }

    let old_frame_position = window.native_properties().frame;
    let frame_position = try_warn!(window.native().frame());

    // Suppress delayed post-commit `EVENT_OBJECT_LOCATIONCHANGE` echoes
    // matching the animation's final committed rect, while ALWAYS keeping
    // `properties.frame` fresh (so unfocused `track_native_frame` overlays
    // never read stale pre-animation coordinates) and letting genuine
    // min/max-size-clamped frames through.
    #[cfg(target_os = "windows")]
    if !is_interactive_start
      && !is_interactive_end
      && is_matching_finished_anim_echo(
        window.native().id(),
        &frame_position,
      )
    {
      window.update_native_properties(|properties| {
        properties.frame = frame_position;
      });
      return Ok(());
    }

    window.update_native_properties(|properties| {
      properties.frame = frame_position.clone();
    });

    // Handle windows that are actively being dragged.
    if !state.is_paused && window.active_drag().is_some() {
      let is_drag_end = {
        // On Windows, the drag operation has ended when
        // `is_interactive_end` is `true`. This corresponds to a
        // `EVENT_SYSTEM_MOVESIZEEND` event, which is unavailable on macOS.
        #[cfg(target_os = "windows")]
        {
          is_interactive_end
        }
        // On macOS, the drag operation has ended when the mouse button is
        // no longer down. This is a fallback mechanism since for macOS,
        // `is_interactive_end` is always `false`. The `MouseEvent` handler
        // also catches `MouseButtonUp` events, but this provides
        // additional safety.
        // TODO: Can probably remove this check and rely 100% on the mouse
        // event handler.
        #[cfg(target_os = "macos")]
        {
          !state.dispatcher.is_mouse_down(&MouseButton::Left)
        }
      };

      if is_drag_end {
        return handle_window_moved_or_resized_end(&window, state, config);
      }

      return update_drag_state(
        &window,
        &frame_position,
        None,
        state,
        config,
      );
    }

    let old_is_maximized = window.native_properties().is_maximized;
    let is_maximized = try_warn!(window.native().is_maximized());

    // Ignore duplicate move/resize events. Window position changes can
    // trigger multiple events. For example, restoring from maximized can
    // trigger as many as 4 identical events on Windows.
    if old_frame_position == frame_position
      && old_is_maximized == is_maximized
      && !is_interactive_start
    {
      // If a min-size-clamped tiling window refused a shrink and bounced
      // back to its identical clamped frame, ensure `track_native_frame`
      // borders re-sync onto the real clamped DWM frame.
      #[cfg(target_os = "windows")]
      if window.state() == WindowState::Tiling
        && ((config
          .value
          .window_effects
          .focused_window
          .border
          .use_overlay
          && config
            .value
            .window_effects
            .focused_window
            .border
            .track_native_frame)
          || (config
            .value
            .window_effects
            .other_windows
            .border
            .use_overlay
            && config
              .value
              .window_effects
              .other_windows
              .border
              .track_native_frame))
        && window
          .to_rect()
          .is_ok_and(|expected| expected != frame_position)
      {
        state.pending_sync.queue_focused_effect_update();
      }
      return Ok(());
    }

    window.update_native_properties(|properties| {
      properties.is_maximized = is_maximized;
    });

    // If the window is not maximized, update its cached shadow borders.
    // Maximized windows temporarily have 0 shadow borders, in which case
    // we should use its previous value for redraws. If a window launched
    // maximized (initial `shadow_borders == 0`) and just restored into a
    // tile, queue a redraw so the newly discovered shadow borders are
    // compensated instead of leaving 7–14px misaligned gaps (skip on
    // `is_interactive_start` so we never fight a user drag start).
    #[cfg(target_os = "windows")]
    if !is_maximized {
      let old_shadow_borders = window.native_properties().shadow_borders;
      let shadow_borders = try_warn!(window.native().shadow_borders());
      window.update_native_properties(|properties| {
        properties.shadow_borders = shadow_borders.clone();
      });
      if !is_interactive_start
        && shadow_borders != old_shadow_borders
        && !state.is_paused
        && window.state() == WindowState::Tiling
        && window.workspace().is_some_and(|ws| ws.is_displayed())
      {
        state.pending_sync.queue_container_to_redraw(window.clone());
      }
    }

    // Promote stuck `DisplayState::Showing` when a visible window on a
    // displayed workspace reports geometry updates.
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Showing
      && window.workspace().is_some_and(|ws| ws.is_displayed())
      && window.native().is_visible().unwrap_or(false)
    {
      window.set_display_state(DisplayState::Shown);
    }

    // Detect whether the window is starting to be interactively moved or
    // resized by the user (e.g. via the window's drag handles).
    let is_drag_start = !state.is_paused && {
      #[cfg(target_os = "windows")]
      {
        // Drag events can be valid for all window states apart from
        // minimized.
        is_interactive_start
          && !matches!(window.state(), WindowState::Minimized)
      }
      #[cfg(target_os = "macos")]
      {
        // Drag events are never valid for minimized or maximized windows.
        let is_valid_state = !matches!(
          window.state(),
          WindowState::Fullscreen(FullscreenStateConfig {
            maximized: true,
            ..
          }) | WindowState::Minimized
        );

        let is_dragging_other_window =
          state.windows().iter().any(|w| w.active_drag().is_some());

        let is_left_click =
          state.dispatcher.is_mouse_down(&MouseButton::Left);

        // Only consider the window to be dragging if:
        //  1. The window is not minimized or maximized.
        //  2. No other window is being dragged.
        //  3. Left-click is down.
        //  4. The cursor is within 40px margin around the window's frame.
        if is_valid_state && !is_dragging_other_window && is_left_click {
          // The window frame can lag behind the cursor when moving or
          // resizing quickly, so allow for a bit of leeway.
          let frame_to_check = frame_position.apply_delta(
            &RectDelta::new(
              LengthValue::from_px(40),
              LengthValue::from_px(40),
              LengthValue::from_px(40),
              LengthValue::from_px(40),
            ),
            None,
          );

          // TODO: Might be more robust to also check if the window under
          // the cursor (i.e. via `dispatcher.window_from_point`) is not a
          // different window.
          let cursor_position = state.dispatcher.cursor_position()?;
          frame_to_check.contains_point(&cursor_position)
        } else {
          false
        }
      }
    };

    if is_drag_start {
      tracing::info!("Window started dragging: {window}");

      // Cancel any running animation for this window and hide the focus
      // border overlay while the user moves or resizes it.
      cancel_window_animation(window.native().id());
      clear_border_overlay_follower();
      state.border_overlay.hide();

      window.set_active_drag(Some(ActiveDrag {
        operation: None,
        is_from_floating: matches!(
          window.state(),
          WindowState::Floating(_)
        ),
        #[cfg(target_os = "windows")]
        initial_position: old_frame_position.clone(),
        // The updated frame position is used here instead of the initial
        // frame position due to a quirk on macOS. When we resize an
        // AXUIElement to a value outside the allowed min/max width &
        // height, macOS doesn't actually apply that size. However, it
        // still reports the value we attempted to set until a subsequent
        // `WindowEvent::MovedOrResized` event.
        #[cfg(target_os = "macos")]
        initial_position: frame_position.clone(),
      }));

      #[cfg(target_os = "windows")]
      update_drag_state(&window, &frame_position, None, state, config)?;

      return Ok(());
    }

    let nearest_monitor = state
      .nearest_monitor(&window.native())
      .context("No nearest monitor.")?;

    // For `HideMethod::PlaceInCorner`, hiding/showing is implemented by
    // repositioning the window. Since the OS won't emit real
    // shown/hidden events in this mode, update `DisplayState` based on
    // whether the window has been moved to the monitor's bottom corner.
    if config.value.general.hide_method == HideMethod::PlaceInCorner {
      let is_in_corner = is_in_corner(
        &frame_position,
        &nearest_monitor.native_properties().working_area,
      );

      // TODO: Consider redrawing if hidden and should be shown, or if
      // shown and should be hidden.
      // TODO: It can be valid for a floating window to be in the corner,
      // in which case, it currently doesn't get updated to
      // `DisplayState::Shown`.
      let display_state = match (window.display_state(), is_in_corner) {
        (DisplayState::Hiding, true) => DisplayState::Hidden,
        (DisplayState::Showing, false) => DisplayState::Shown,
        _ => window.display_state(),
      };

      if display_state != window.display_state() {
        window.set_display_state(display_state);
        return Ok(());
      }
    }

    let should_fullscreen = {
      let workspace = nearest_monitor
        .displayed_workspace()
        .context("No workspace.")?;

      let should_fullscreen = window.should_fullscreen(&workspace)?;

      match window.state() {
        // Override the fullscreen check for when an app self-exits
        // fullscreen (e.g. Chrome via F11) and restores its window to
        // a position that exactly covers the workspace rect.
        WindowState::Fullscreen(fullscreen)
          if !fullscreen.maximized && should_fullscreen =>
        {
          let workspace_rect = workspace.max_workspace_rect()?;

          let old_frame = old_frame_position
            .apply_delta(&window.border_delta().inverse(), None);
          let new_frame = frame_position
            .apply_delta(&window.border_delta().inverse(), None);

          let old_exceeded =
            old_frame.inset(1).contains_rect(&workspace_rect);
          let new_exceeds =
            new_frame.inset(1).contains_rect(&workspace_rect);

          // The window should no longer be fullscreen if the old frame
          // exceeded the workspace bounds (app was in OS fullscreen), but
          // the new frame no longer does. Configs with 0px outer gaps
          // always use the `should_fullscreen` check, since the old frame
          // will never exceed the workspace bounds.
          if old_exceeded && !new_exceeds {
            false
          } else {
            should_fullscreen
          }
        }
        _ => should_fullscreen,
      }
    };

    // Handle a window being maximized or entering fullscreen.
    // Guard with `!old_is_maximized` (unless already in maximized
    // fullscreen) so newly-managed maximized windows (e.g. Windows 11
    // File Explorer `CabinetWClass`) that emit a startup geometry shift
    // before `restore()` settles are not kicked out of `Tiling`.
    let already_maximized_state = matches!(
      window.state(),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: true,
        ..
      })
    );
    let entered_or_kept_maximized =
      is_maximized && (!old_is_maximized || already_maximized_state);

    if entered_or_kept_maximized || should_fullscreen {
      let is_same_state = entered_or_kept_maximized
        && already_maximized_state
        || should_fullscreen
          && matches!(
            window.state(),
            WindowState::Fullscreen(FullscreenStateConfig {
              maximized: false,
              ..
            })
          );

      // Ignore if there's no state change.
      if is_same_state {
        return Ok(());
      }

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
        window.clone(),
        WindowState::Fullscreen(FullscreenStateConfig {
          maximized: is_maximized,
          ..fullscreen_state
        }),
        state,
        config,
      )?;

      if is_maximized {
        // Dequeue the window from redraw if it's maximized, since the
        // window is already in the correct state.
        state
          .pending_sync
          .dequeue_container_from_redraw(window.clone());
      }

      // TODO: Handle a fullscreen window being moved from one monitor to
      // another.

      return Ok(());
    }

    match window.state() {
      WindowState::Fullscreen(_) => {
        // Window is no longer maximized/fullscreen and should be restored.
        tracing::info!("Restoring window from fullscreen: {window}");

        update_window_state(
          window.clone(),
          window.toggled_state(window.state(), config),
          state,
          config,
        )?;
      }
      WindowState::Floating(_) => {
        if let WindowContainer::NonTilingWindow(window) = window {
          update_floating_window_position(
            &window,
            frame_position,
            &nearest_monitor,
            state,
          )?;
        }
      }
      WindowState::Tiling => {
        // Recover tiling windows that programmatically move or resize
        // themselves out of their tile (e.g. Electron/VS Code/Discord/
        // Steam/Explorer restoring saved session geometry after launch,
        // or Windows Snap Assist), with loop & `WM_GETMINMAXINFO`
        // min-size protection.
        //
        // Notice we intentionally do NOT overwrite `last_rendered_rects`
        // here: keeping `last_rendered_rects` at the expected tiled rect
        // ensures drift recovery snaps back immediately instead of
        // launching a second slam-back animation on min-size-clamped apps.
        if !state.is_paused
          && window.display_state() == DisplayState::Shown
          && !state.hidden_scratchpads.contains(&window.id())
          && window.workspace().is_some_and(|ws| ws.is_displayed())
        {
          if let Ok(expected_rect) = window
            .to_rect()
            .map(|r| r.apply_delta(&window.border_delta(), None))
          {
            let native_id = window.native().id();
            if should_retile_drifted_window(
              &mut state.retile_drift_guard,
              native_id,
              &expected_rect,
              &frame_position,
              Instant::now(),
            ) {
              state.pending_sync.queue_container_to_redraw(window.clone());
            }
          }
        }

        // Always re-sync frame-tracked custom overlay borders when an app
        // self-adjusts its frame (e.g. enforcing minimum size
        // constraints).
        #[cfg(target_os = "windows")]
        if config
          .value
          .window_effects
          .focused_window
          .border
          .use_overlay
          || config.value.window_effects.other_windows.border.use_overlay
        {
          state.pending_sync.queue_focused_effect_update();
        }
      }
      WindowState::Minimized => {}
    }
  }

  Ok(())
}

// TODO: Move to shared location. `handle_window_moved_or_resized_end.rs`
// also uses this.
pub fn update_floating_window_position(
  window: &NonTilingWindow,
  frame_position: Rect,
  nearest_monitor: &Monitor,
  state: &mut WmState,
) -> anyhow::Result<()> {
  tracing::info!(
    "Updating floating window position: {}",
    window.as_window_container()?
  );

  // Update state with the new location of the floating window and keep
  // `last_rendered_rects` (Win32 outer rect with shadow borders on
  // Windows) + focus border overlay synchronized so subsequent animations
  // start from the exact on-screen rect without a shadow-border jump.
  #[cfg(target_os = "windows")]
  let rendered_rect = window.total_border_delta().map_or_else(
    |_| frame_position.clone(),
    |delta| frame_position.apply_delta(&delta, None),
  );
  #[cfg(not(target_os = "windows"))]
  let rendered_rect = frame_position.clone();

  state
    .last_rendered_rects
    .insert(window.native().id(), rendered_rect);
  window.set_floating_placement(frame_position);
  window.set_has_custom_floating_placement(true);
  state.pending_sync.queue_focused_effect_update();

  let monitor = window.monitor().context("No monitor.")?;

  // Update the window's workspace if it goes out of bounds of its
  // current workspace.
  if monitor.id() != nearest_monitor.id() {
    let updated_workspace = nearest_monitor
      .displayed_workspace()
      .context("Failed to get workspace of nearest monitor.")?;

    tracing::info!(
      "Floating window moved to new workspace: {updated_workspace}",
    );

    window.set_insertion_target(None);

    move_container_within_tree(
      &window.clone().into(),
      &updated_workspace.clone().into(),
      updated_workspace.child_count(),
      state,
    )?;
  }

  Ok(())
}

/// Updates the window operation based on changes in frame position.
///
/// This function determines whether a window is being moved or resized and
/// updates its operation state accordingly. If the window is being moved,
/// it's set to floating mode.
#[allow(clippy::too_many_lines)]
pub(crate) fn update_drag_state(
  window: &WindowContainer,
  frame_position: &Rect,
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  cursor_override: Option<&wm_platform::Point>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(active_drag) = window.active_drag() else {
    return Ok(());
  };

  // Ignore if the window position has not changed yet.
  if *frame_position == active_drag.initial_position {
    return Ok(());
  }

  // Determine the drag operation if not already set.
  let is_move = if let Some(operation) = active_drag.operation {
    matches!(operation, ActiveDragOperation::Move)
  } else {
    let is_move = *frame_position != active_drag.initial_position
      && frame_position.height() == active_drag.initial_position.height()
      && frame_position.width() == active_drag.initial_position.width();

    let operation = if is_move {
      ActiveDragOperation::Move
    } else {
      ActiveDragOperation::Resize
    };

    window.set_active_drag(Some(ActiveDrag {
      operation: Some(operation),
      ..active_drag.clone()
    }));

    is_move
  };

  let mut current_window = window.clone();

  // Transition window to be floating while it's being dragged, but only
  // after it has been moved at least 10px from its initial position. The
  // 10px threshold is to account for small movements that may be
  // accidental.
  if is_move && !matches!(current_window.state(), WindowState::Floating(_))
  {
    let move_distance = frame_position
      .center_point()
      .distance_between(&active_drag.initial_position.center_point());

    // Dragging operations on a maximized window can only occur on Windows.
    // The OS immediately restores it while it's being dragged, so we need
    // to update state accordingly without a redraw.
    let is_maximized = matches!(
      current_window.state(),
      WindowState::Fullscreen(FullscreenStateConfig {
        maximized: true,
        ..
      })
    );

    if move_distance >= 10.0 || is_maximized {
      let parent = current_window.parent().context("No parent")?;

      let is_fullscreen =
        matches!(current_window.state(), WindowState::Fullscreen(_))
          && !is_maximized;

      current_window = update_window_state(
        current_window,
        WindowState::Floating(FloatingStateConfig {
          centered: false,
          ..config.value.window_behavior.state_defaults.floating
        }),
        state,
        config,
      )?;

      // `update_window_state` automatically adds the window for redraw,
      // which we don't want in this case. However, for fullscreen windows,
      // we do actually want it to be resized initially so that it's
      // easier to move around while dragging.
      if !is_fullscreen {
        state
          .pending_sync
          .dequeue_container_from_redraw(current_window.clone());
      }

      // Flatten the parent split container if it only contains the window.
      // TODO: Consider doing this to `move_container_within_tree`, so that
      // the behavior is consistent.
      if let Some(split_parent) = parent.as_split() {
        if split_parent.child_count() == 1 {
          flatten_split_container(split_parent.clone())?;

          // Hacky fix to redraw siblings after flattening. The parent is
          // queued for redraw from the state change, which gets detached
          // on flatten.
          // TODO: Change `queue_containers_to_redraw` to iterate over its
          // descendant windows and store those instead.
          state
            .pending_sync
            .queue_containers_to_redraw(current_window.tiling_siblings());
        }
      }
    }
  }

  // Update interactive drop-zone preview overlay while dragging a tiling
  // window (Windows-only; animated morph + alpha fade-in on DWM VSync).
  #[cfg(target_os = "windows")]
  {
    let preview_cfg = &config.value.window_effects.drag_preview;
    if is_move
      && !active_drag.is_from_floating
      && matches!(current_window.state(), WindowState::Floating(_))
      && preview_cfg.enabled
    {
      let cursor_pos = cursor_override
        .cloned()
        .or_else(|| state.dispatcher.cursor_position().ok());

      if let Some((preview_rect, scale_factor)) =
        cursor_pos.and_then(|pos| {
          let rect = crate::events::compute_drop_preview_rect(
            &current_window,
            &pos,
            state,
            config,
          )?;
          let scale = state
            .monitor_at_point(&pos)
            .map_or(1.0, |m| m.native_properties().scale_factor);
          Some((rect, scale))
        })
      {
        let auto_grad =
          preview_cfg.gradient_color.clone().unwrap_or_else(|| {
            wm_platform::Color {
              r: preview_cfg.border_color.r.saturating_add(48),
              g: preview_cfg.border_color.g.saturating_add(28),
              b: preview_cfg.border_color.b.saturating_add(64),
              a: preview_cfg.border_color.a,
            }
          });
        #[allow(
          clippy::cast_possible_truncation,
          clippy::cast_precision_loss,
          clippy::cast_sign_loss
        )]
        let preview_glow = ((preview_cfg.glow_radius.min(32) as f32)
          * scale_factor)
          .round()
          .clamp(0.0, 32.0) as u32;
        #[allow(
          clippy::cast_possible_truncation,
          clippy::cast_precision_loss,
          clippy::cast_sign_loss
        )]
        let style = OverlayStyle {
          fill_color: Some(preview_cfg.fill_color.clone()),
          border_color: preview_cfg.border_color.clone(),
          gradient_color: Some(auto_grad),
          gradient_mid_color: None,
          gradient_angle_deg: 45.0,
          border_width: ((preview_cfg.border_width as f32) * scale_factor)
            .round()
            .max(1.0) as u32,
          corner_radius: ((preview_cfg.corner_radius as f32)
            * scale_factor)
            .round()
            .max(0.0) as u32,
          glow_radius: preview_glow,
          glow_intensity: if preview_glow > 0 { 0.35 } else { 0.0 },
          edge_insets: None,
          inner_highlight: true,
        };
        let animate = config.value.animations.enabled
          && config.value.animations.duration_ms > 0;
        animate_drag_preview(
          &state.drag_preview_overlay,
          &preview_rect,
          &style,
          current_window.native().id(),
          animate,
          config.value.animations.max_fps,
          config.value.animations.easing,
        );
      } else {
        clear_drag_preview_animation();
        state.drag_preview_overlay.hide();
      }
    }
  }

  Ok(())
}

/// Determines whether a `WindowState::Tiling` window whose OS frame
/// drifted away from its expected tiled rect should be snapped back into
/// its tile.
///
/// Guards against infinite feedback loops and `WM_GETMINMAXINFO`
/// minimum-size clamping:
/// - Drift `<= 8px` on all four edges is ignored (DPI/border rounding).
/// - If the app reports the *exact* same clamped `actual_frame` we just
///   tried to correct for the same `expected_frame` within 3 seconds, we
///   stop fighting the app's minimum size immediately.
/// - At most 3 snap-back attempts per `(window_id, expected_frame)` are
///   allowed within a 3-second window.
pub(crate) fn should_retile_drifted_window(
  guard: &mut HashMap<WindowId, (Rect, Rect, Instant, u8)>,
  window_id: WindowId,
  expected_frame: &Rect,
  actual_frame: &Rect,
  now: Instant,
) -> bool {
  const DRIFT_TOLERANCE_PX: i32 = 8;
  const COOLDOWN_WINDOW: Duration = Duration::from_secs(3);
  const MAX_ATTEMPTS: u8 = 3;

  let drifted = (actual_frame.left - expected_frame.left).abs()
    > DRIFT_TOLERANCE_PX
    || (actual_frame.top - expected_frame.top).abs() > DRIFT_TOLERANCE_PX
    || (actual_frame.right - expected_frame.right).abs()
      > DRIFT_TOLERANCE_PX
    || (actual_frame.bottom - expected_frame.bottom).abs()
      > DRIFT_TOLERANCE_PX;

  if !drifted {
    guard.remove(&window_id);
    return false;
  }

  if let Some((prev_expected, prev_actual, started_at, attempts)) =
    guard.get_mut(&window_id)
  {
    let same_target = prev_expected == expected_frame
      && now.saturating_duration_since(*started_at) < COOLDOWN_WINDOW;

    if same_target {
      if prev_actual == actual_frame || *attempts >= MAX_ATTEMPTS {
        return false;
      }
      *prev_actual = actual_frame.clone();
      *attempts += 1;
      return true;
    }
  }

  guard.insert(
    window_id,
    (expected_frame.clone(), actual_frame.clone(), now, 1),
  );
  true
}

/// Gets whether the window is in the corner of the monitor.
fn is_in_corner(window_frame: &Rect, monitor_rect: &Rect) -> bool {
  // Visible portion of the window used when positioning windows in the
  // monitor's corner. See `platform_sync` for how hidden windows are
  // positioned.
  const VISIBLE_SLIVER_PX: i32 = 1;

  // Allow 1px of leeway.
  let is_left_corner =
    (window_frame.right - VISIBLE_SLIVER_PX - monitor_rect.left).abs()
      <= 1;

  // Allow 1px of leeway.
  let is_right_corner =
    (window_frame.x() + VISIBLE_SLIVER_PX - monitor_rect.right).abs() <= 1;

  // On macOS, the window's title bar is prevented from being positioned
  // outside of monitor's working area, so we need to allow ~55px of
  // vertical leeway. Title bar height varies, but can be up to 52px.
  // TODO: See if possible to make this dynamic based on the window's title
  // bar height.
  let is_bottom_of_monitor =
    (window_frame.y() - monitor_rect.bottom).abs() <= 55;

  (is_left_corner || is_right_corner) && is_bottom_of_monitor
}

#[cfg(test)]
mod tests {
  use std::{
    collections::HashMap,
    time::{Duration, Instant},
  };

  use wm_platform::{Rect, WindowId};

  use super::{is_in_corner, should_retile_drifted_window};

  #[test]
  fn matches_corner_positions() {
    let monitor = Rect::from_xy(0, 0, 1920, 1080);

    let frame_in_right_corner = Rect::from_xy(1919, 1050, 600, 600);
    assert!(is_in_corner(&frame_in_right_corner, &monitor));

    let frame_in_left_corner = Rect::from_xy(-599, 1050, 600, 600);
    assert!(is_in_corner(&frame_in_left_corner, &monitor));
  }

  #[test]
  fn does_not_match_non_corner_positions() {
    let monitor = Rect::from_xy(0, 0, 1920, 1080);
    let frame = Rect::from_xy(100, 100, 800, 600);

    assert!(!is_in_corner(&frame, &monitor));
  }

  #[test]
  fn drift_guard_recovers_self_moved_windows_without_fighting_min_size() {
    let mut guard = HashMap::new();
    let id = WindowId(42);
    let expected = Rect::from_xy(960, 0, 960, 1080);
    let t0 = Instant::now();

    // Small DPI/rounding drift (<= 8px) must NOT trigger redraw.
    assert!(!should_retile_drifted_window(
      &mut guard,
      id,
      &expected,
      &Rect::from_xy(964, 2, 956, 1076),
      t0,
    ));

    // Genuine self-move (e.g. Electron restoring saved position) MUST
    // trigger snap-back retile.
    let rogue = Rect::from_xy(100, 100, 1000, 700);
    assert!(should_retile_drifted_window(
      &mut guard, id, &expected, &rogue, t0,
    ));

    // If the app strictly clamps to the EXACT same rect
    // (WM_GETMINMAXINFO), stop immediately instead of looping.
    assert!(!should_retile_drifted_window(
      &mut guard,
      id,
      &expected,
      &rogue,
      t0 + Duration::from_millis(50),
    ));

    // Distinct drifts up to 3 total attempts are permitted, then capped.
    assert!(should_retile_drifted_window(
      &mut guard,
      id,
      &expected,
      &Rect::from_xy(120, 100, 1000, 700),
      t0 + Duration::from_millis(100),
    ));
    assert!(should_retile_drifted_window(
      &mut guard,
      id,
      &expected,
      &Rect::from_xy(140, 100, 1000, 700),
      t0 + Duration::from_millis(150),
    ));
    assert!(!should_retile_drifted_window(
      &mut guard,
      id,
      &expected,
      &Rect::from_xy(160, 100, 1000, 700),
      t0 + Duration::from_millis(200),
    ));

    // Changing the WM's expected target rect (e.g. layout resize) resets
    // the guard immediately.
    let new_expected = Rect::from_xy(0, 0, 1920, 1080);
    assert!(should_retile_drifted_window(
      &mut guard,
      id,
      &new_expected,
      &rogue,
      t0 + Duration::from_millis(250),
    ));
  }
}

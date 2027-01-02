use anyhow::Context;
use tracing::info;
#[cfg(target_os = "windows")]
use wm_common::WindowState;
use wm_common::{
  DisplayState, HideMethod, SubscribableEvent, WindowRuleEvent, WmEvent,
};
use wm_platform::NativeWindow;
#[cfg(target_os = "windows")]
use wm_platform::{MouseButton, NativeWindowWindowsExt};

#[cfg(target_os = "windows")]
use crate::commands::{
  general::clear_drag_preview_animation, window::update_window_state,
};
use crate::{
  commands::{
    container::set_focused_descendant,
    window::{manage_window, run_window_rules},
    workspace::focus_workspace,
  },
  models::WorkspaceTarget,
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

#[allow(clippy::too_many_lines)]
pub fn handle_window_focused(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);
  let focused_container =
    state.focused_container().context("No focused container.")?;

  // Re-evaluate automatic Game Mode / per-app keybinding passthrough on
  // every focus change (including ignored games, RDP, and VM windows).
  state.evaluate_passthrough(Some(native_window), config);

  // Update the focus sync state. If the OS focused window is not same as
  // the WM's focused container, then the focus is not synced.
  state.is_focus_synced = match focused_container.as_window_container() {
    Ok(window) => *window.native() == *native_window,
    _ => native_window.is_desktop_window().unwrap_or(false),
  };

  // Handle overriding focus on close/minimize. After a window is closed
  // or minimized, the OS or the closed application might automatically
  // switch focus to a different window. To force focus to go to the WM's
  // target focus container, we reassign any focus events 100ms after
  // close/minimize. This will cause focus to briefly flicker to the OS
  // focus target and then to the WM's focus target.
  if should_override_focus(state) {
    state.pending_sync.queue_focus_change();
    return Ok(());
  }

  // Ignore the focus event if window is being hidden by the WM.
  if let Some(window) = &found_window {
    if window.display_state() == DisplayState::Hiding {
      return Ok(());
    }
  }

  // Focus effect should be updated for any change in focus that shouldn't
  // be overwritten. The incoming focus event at this point is either:
  //  1. WM's focus container (window or workspace). This is the desktop
  //     window in the case of a workspace.
  //  2. An ignored window.
  //  3. A window that received manual focus.
  //  4. A valid newly-shown window whose initial `EVENT_OBJECT_SHOW` fired
  //     while briefly cloaked/uninitialized (common for UWP/Electron/Win11
  //     apps).
  state.pending_sync.queue_focused_effect_update();

  // Recover any stale `active_drag` left behind if Windows swallowed
  // `EVENT_SYSTEM_MOVESIZEEND` (e.g. UAC prompt, Win+D, Snap Assist, or
  // Alt+Tab while dragging). Guard with `!is_mouse_down(Left)` so a
  // transient popup/toast stealing focus mid-drag never aborts an active
  // drag, and restore the window in place rather than dropping at the new
  // click location.
  #[cfg(target_os = "windows")]
  if !state.is_paused
    && state.active_mouse_control.is_none()
    && !state.dispatcher.is_mouse_down(&MouseButton::Left)
  {
    let focused_native_id = native_window.id();
    let stale_dragged: Vec<_> = state
      .windows()
      .into_iter()
      .filter(|w| {
        w.active_drag().is_some() && w.native().id() != focused_native_id
      })
      .collect();
    for dragged in stale_dragged {
      tracing::info!(
        "Clearing stale active drag after focus change: {dragged}"
      );
      let was_from_floating =
        dragged.active_drag().is_some_and(|d| d.is_from_floating);
      dragged.set_active_drag(None);
      clear_drag_preview_animation();
      state.drag_preview_overlay.hide();
      if !was_from_floating
        && matches!(dragged.state(), WindowState::Floating(_))
      {
        if let Err(err) = update_window_state(
          dragged.clone(),
          WindowState::Tiling,
          state,
          config,
        ) {
          tracing::warn!("Failed to re-tile stale dragged window: {err}");
          state.pending_sync.queue_container_to_redraw(dragged);
        }
      } else {
        state.pending_sync.queue_container_to_redraw(dragged);
      }
    }
  }

  if let Some(window) = found_window {
    let workspace = window.workspace().context("No workspace")?;

    // If a window on a displayed workspace received focus while stuck in
    // `DisplayState::Showing` (e.g. a missed `EVENT_OBJECT_UNCLOAKED`),
    // promote it to `Shown` so animations, frame-tracked borders, and
    // hide/close unmanagement work reliably (skip under `PlaceInCorner`,
    // where off-corner `LOCATIONCHANGE` owns the transition).
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Showing
      && workspace.is_displayed()
      && window.native().is_visible().unwrap_or(false)
    {
      window.set_display_state(DisplayState::Shown);
    }

    // If an application externally self-activates a hidden scratchpad
    // (e.g. notification click or single-instance relaunch), cleanly
    // unhide it so WM state stays in sync with OS visibility.
    if state.hidden_scratchpads.remove(&window.id()) {
      window.set_display_state(DisplayState::Shown);
      #[cfg(target_os = "windows")]
      {
        if config.value.general.hide_method == HideMethod::Cloak {
          let _ = window.native().set_cloaked(false);
          let _ = window.native().set_taskbar_visibility(true);
        } else {
          let _ = window.native().show();
        }
      }
      state.pending_sync.queue_container_to_redraw(window.clone());
    }

    // Native focus has been synced to the WM's focused container.
    if focused_container == window.clone().into() {
      state.is_focus_synced = true;
      state.pending_sync.queue_workspace_to_reorder(workspace);
      return Ok(());
    }

    info!("Window manually focused: {window}");

    // Handle focus events from windows on hidden workspaces. Only switch
    // workspaces if `workspace` is not already displayed (prevents
    // `toggle_workspace_on_refocus` from flipping away from the active
    // workspace).
    if window.display_state() == DisplayState::Hidden
      && !workspace.is_displayed()
    {
      info!("Focusing off-screen window: {window}");

      focus_workspace(
        WorkspaceTarget::Name(workspace.config().name),
        state,
        config,
      )?;
    }

    // Update the WM's focus state.
    set_focused_descendant(&window.clone().into(), None);

    // Run window rules for focus events.
    let Some(window) = run_window_rules(
      window.clone(),
      &WindowRuleEvent::Focus,
      state,
      config,
    )?
    else {
      return Ok(());
    };

    let updated_workspace = window.workspace().context("No workspace")?;
    state.is_focus_synced = true;
    if window.is_tiling_window() && updated_workspace.is_scrolling() {
      state
        .pending_sync
        .queue_container_to_redraw(updated_workspace.clone());
    }
    state
      .pending_sync
      .queue_workspace_to_reorder(updated_workspace);

    // Broadcast the focus change event (lazily skipped if no IPC client
    // subscribes to `FocusChanged`).
    state.emit_event_lazy(&SubscribableEvent::FocusChanged, || {
      Ok(WmEvent::FocusChanged {
        focused_container: window.to_dto()?,
      })
    })?;
  } else if !state.is_paused
    && !state.ignored_windows.contains(native_window)
    && !native_window.is_desktop_window().unwrap_or(false)
  {
    // Late-discovery fallback: modern Windows apps (Electron, WinUI 3,
    // UWP / ApplicationFrameHost, Chrome, Explorer) frequently fire
    // `EVENT_OBJECT_SHOW` while transiently cloaked, zero-sized, or
    // `WS_EX_TOOLWINDOW`, causing `handle_window_shown` to skip them.
    // Managing them cleanly once they become foreground prevents windows
    // from staying permanently untiled.
    manage_window(native_window.clone(), None, state, config)?;
  }

  Ok(())
}

/// Returns true if focus should be reassigned to the WM's focus container.
fn should_override_focus(state: &WmState) -> bool {
  let has_recent_unmanage = state
    .unmanaged_or_minimized_timestamp
    .is_some_and(|time| time.elapsed().as_millis() < 100);

  has_recent_unmanage && !state.is_focus_synced
}

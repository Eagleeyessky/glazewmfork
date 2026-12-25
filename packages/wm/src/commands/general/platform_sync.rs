use std::collections::{HashMap, HashSet};
#[cfg(target_os = "windows")]
use std::sync::{
  atomic::{AtomicU64, Ordering},
  Mutex, OnceLock,
};

use anyhow::Context;
use uuid::Uuid;
#[cfg(target_os = "windows")]
use wm_common::WindowEffectConfig;
use wm_common::{
  CursorJumpTrigger, DisplayState, HideCorner, HideMethod, UniqueExt,
  WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::{
  defer_window_positions, BackdropStyle, Color, CornerStyle,
  NativeWindowWindowsExt, OpacityValue, SET_WINDOW_POS_FLAGS,
};
use wm_platform::{Rect, WindowZOrder};

use crate::{
  models::{Container, WindowContainer},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Shared border generation registry so delayed border re-applications
/// cancel cleanly when superseded by a newer focus or state change.
#[cfg(target_os = "windows")]
fn border_generations() -> &'static Mutex<HashMap<isize, u64>> {
  static GENERATIONS: OnceLock<Mutex<HashMap<isize, u64>>> =
    OnceLock::new();
  GENERATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(target_os = "windows")]
fn bump_border_generation(handle: isize) -> u64 {
  static COUNTER: AtomicU64 = AtomicU64::new(1);
  let gen = COUNTER.fetch_add(1, Ordering::Relaxed);
  let mut guard = border_generations()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  if guard.len() > 2048 {
    guard.clear();
  }
  guard.insert(handle, gen);
  gen
}

#[cfg(target_os = "windows")]
fn is_latest_border_generation(handle: isize, gen: u64) -> bool {
  let guard = border_generations()
    .lock()
    .unwrap_or_else(std::sync::PoisonError::into_inner);
  guard.get(&handle).copied() == Some(gen)
}

/// Synchronizes WM state changes (focus, window positions/z-order, cursor
/// jump, and visual effects) to the underlying OS platform.
pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  if state.pending_sync.needs_focus_update() {
    sync_focus(&focused_container, state)?;
  }

  if !state.pending_sync.containers_to_redraw().is_empty()
    || !state.pending_sync.workspaces_to_reorder().is_empty()
  {
    redraw_containers(&focused_container, state, config)?;
  }

  if state.pending_sync.needs_cursor_jump()
    && config.value.general.cursor_jump.enabled
  {
    jump_cursor(focused_container.clone(), state, config)?;
  }

  if state.pending_sync.needs_focused_effect_update()
    || state.pending_sync.needs_all_effects_update()
  {
    let apply_all = state.pending_sync.needs_all_effects_update();

    // Keep reference to the previous window that had focus effects
    // applied.
    let prev_effects_window = state.prev_effects_window.clone();

    // Only apply focused visual effects when OS focus actually matches the
    // WM's focused container (avoids painting focused borders on a managed
    // window while an ignored window has focus).
    let active_focused_window = if state.is_focus_synced {
      focused_container.as_window_container().ok()
    } else {
      None
    };

    if let Some(window) = &active_focused_window {
      apply_window_effects(window, true, apply_all, state, config);
      state.prev_effects_window = Some(window.clone());
    } else {
      state.prev_effects_window = None;
    }

    let focused_id = active_focused_window.as_ref().map(CommonGetters::id);

    // Get windows that should have the unfocused effects applied to them.
    // For the sake of performance, we only update the previously focused
    // window unless `needs_all_effects_update` is set.
    let unfocused_windows = if apply_all {
      state.windows()
    } else {
      prev_effects_window.into_iter().collect()
    }
    .into_iter()
    .filter(|window| Some(window.id()) != focused_id);

    for window in unfocused_windows {
      apply_window_effects(&window, false, apply_all, state, config);
    }
  }

  state.pending_sync.clear();

  Ok(())
}

fn sync_focus(
  focused_container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let native_window = focused_container.as_window_container().ok();

  // Sets focus to the appropriate target:
  // - If the container is a window, focuses that window.
  // - If the container is a workspace, "resets" focus by focusing the
  //   desktop window.
  //
  // In either case, a `PlatformEvent::WindowFocused` event is subsequently
  // triggered.
  let result = if let Some(window) = native_window {
    tracing::info!("Setting focus to window: {window}");
    window.native().focus()
  } else {
    tracing::info!("Setting focus to the desktop window.");
    state.dispatcher.reset_focus()
  };

  if let Err(err) = result {
    tracing::warn!("Failed to set focus: {}", err);
  }

  state.emit_event(WmEvent::FocusChanged {
    focused_container: focused_container.to_dto()?,
  });

  Ok(())
}

/// Finds windows that should be brought to the top of their workspace's
/// z-order.
///
/// Windows are brought to front if they match the focused window's state
/// (floating/tiling) and any of these conditions are met:
///  * Focus has changed to a different window.
///  * Focused window's state has changed (e.g. tiling -> floating).
///  * Focused window has moved to a different workspace.
fn windows_to_bring_to_front(
  focused_container: &Container,
  state: &WmState,
) -> anyhow::Result<Vec<WindowContainer>> {
  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  // Add focused workspace if there's been a focus change.
  let workspaces_to_reorder = state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .chain(
      state
        .pending_sync
        .needs_focus_update()
        .then_some(&focused_workspace),
    )
    .unique_by(|workspace| workspace.id());

  // Bring forward windows that match the focused state. Only do this for
  // tiling/floating windows.
  let windows_to_bring_to_front = workspaces_to_reorder
    .flat_map(|workspace| {
      let focused_descendant = workspace
        .descendant_focus_order()
        .next()
        .and_then(|container| container.as_window_container().ok());

      match focused_descendant {
        Some(focused_descendant) => workspace
          .descendants()
          .filter_map(|descendant| descendant.as_window_container().ok())
          .filter(|window| {
            let is_floating_or_tiling = matches!(
              window.state(),
              WindowState::Floating(_) | WindowState::Tiling
            );

            is_floating_or_tiling
              && window.state().is_same_state(&focused_descendant.state())
          })
          .collect(),
        None => vec![],
      }
    })
    .collect::<Vec<_>>();

  Ok(windows_to_bring_to_front)
}

/// Prepared deferred Win32 `DeferWindowPos` entry.
#[cfg(target_os = "windows")]
struct DeferredPosEntry {
  window: WindowContainer,
  z_order: WindowZOrder,
  rect: Rect,
  flags: SET_WINDOW_POS_FLAGS,
  needs_dpi_second_pass: bool,
  visibility_transition: Option<bool>,
}

#[allow(clippy::too_many_lines)]
fn redraw_containers(
  focused_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let windows_to_redraw = state.windows_to_redraw();
  let windows_to_bring_to_front =
    windows_to_bring_to_front(focused_container, state)?;

  let redraw_ids: HashSet<Uuid> =
    windows_to_redraw.iter().map(CommonGetters::id).collect();
  let bring_to_front_ids: HashSet<Uuid> = windows_to_bring_to_front
    .iter()
    .map(CommonGetters::id)
    .collect();

  // Map container ID -> focus rank in O(N) instead of O(N^2) linear scans.
  let focus_rank: HashMap<Uuid, usize> = state
    .root_container
    .descendant_focus_order()
    .enumerate()
    .map(|(idx, container)| (container.id(), idx))
    .collect();

  // Zero-flicker ordering: show/reposition incoming (visible) workspace
  // windows FIRST, and hide outgoing workspace windows LAST so the desktop
  // wallpaper never flashes during workspace switches.
  let windows_to_update = {
    let mut windows = windows_to_redraw
      .iter()
      .chain(&windows_to_bring_to_front)
      .unique_by(|window| window.id())
      .collect::<Vec<_>>();

    // Sort descending by focus rank inside each visibility bucket (because
    // we iterate in reverse when applying z-order, most-recently-focused
    // ends up updated last/on top). Actually, iterating forward with
    // visible windows first and reverse focus rank gives both zero-flicker
    // AND correct z-order stacking!
    windows.sort_by_key(|window| {
      let will_be_visible = window
        .workspace()
        .is_some_and(|workspace| workspace.is_displayed());
      let visibility_group = u8::from(!will_be_visible);
      let rank =
        focus_rank.get(&window.id()).copied().unwrap_or(usize::MAX);
      // Higher rank (less recently focused) first so the most recently
      // focused window is positioned last and lands on top.
      (visibility_group, std::cmp::Reverse(rank))
    });

    windows
  };

  // Only compute monitor hide corners when `PlaceInCorner` is active.
  let monitors_by_hide_corner: HashMap<Uuid, HideCorner> =
    if config.value.general.hide_method == HideMethod::PlaceInCorner {
      state
        .monitors_by_hide_corner()
        .into_iter()
        .map(|(monitor, corner)| (monitor.id(), corner))
        .collect()
    } else {
      HashMap::new()
    };

  #[cfg(target_os = "windows")]
  let mut deferred_entries: Vec<DeferredPosEntry> =
    Vec::with_capacity(windows_to_update.len());

  for window in windows_to_update {
    let window_id = window.id();
    let should_bring_to_front = bring_to_front_ids.contains(&window_id);
    let should_redraw = redraw_ids.contains(&window_id);

    let workspace =
      window.workspace().context("Window has no workspace.")?;

    let monitor = window.monitor().context("No monitor.")?;
    let hide_corner = monitors_by_hide_corner
      .get(&monitor.id())
      .copied()
      .unwrap_or(HideCorner::BottomRight);

    // Whether the window should be shown above all other windows.
    let z_order = match window.state() {
      WindowState::Floating(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      WindowState::Fullscreen(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      _ if should_bring_to_front => {
        let focused_descendant = workspace
          .descendant_focus_order()
          .next()
          .and_then(|container| container.as_window_container().ok());

        if let Some(focused_descendant) = focused_descendant {
          if window_id == focused_descendant.id() {
            WindowZOrder::Normal
          } else {
            WindowZOrder::AfterWindow(focused_descendant.native().id())
          }
        } else {
          WindowZOrder::Normal
        }
      }
      _ => WindowZOrder::Normal,
    };

    // Set the z-order of the window.
    //
    // NOTE: macOS doesn't have a robust public API for setting the z-order
    // of a window. See `NativeWindow::raise` for more details.
    #[cfg(target_os = "windows")]
    if should_bring_to_front && !should_redraw {
      tracing::info!("Updating window z-order: {window}");

      if let Err(err) = window.native().set_z_order(&z_order) {
        tracing::warn!("Failed to set window z-order: {}", err);
      }
    }

    // Skip updating the window's position if it only required a z-order
    // change.
    if !should_redraw {
      continue;
    }

    // Transition display state depending on whether window will be
    // shown or hidden.
    let prev_display_state = window.display_state();
    let next_display_state =
      match (&prev_display_state, workspace.is_displayed()) {
        (DisplayState::Hidden | DisplayState::Hiding, true) => {
          DisplayState::Showing
        }
        (DisplayState::Shown | DisplayState::Showing, false) => {
          DisplayState::Hiding
        }
        _ => prev_display_state,
      };
    window.set_display_state(next_display_state.clone());

    let is_visible = matches!(
      next_display_state,
      DisplayState::Showing | DisplayState::Shown
    );
    let is_visibility_transition = matches!(
      next_display_state,
      DisplayState::Showing | DisplayState::Hiding
    );

    #[cfg(target_os = "windows")]
    {
      match prepare_or_reposition_window_windows(
        window,
        hide_corner,
        z_order,
        is_visible,
        is_visibility_transition,
        config,
      ) {
        Ok(Some(entry)) => deferred_entries.push(entry),
        Ok(None) => {}
        Err(err) => {
          tracing::warn!("Failed to set window position: {}", err);
        }
      }
    }

    #[cfg(not(target_os = "windows"))]
    if let Err(err) =
      reposition_window(window, hide_corner, &z_order, is_visible, config)
    {
      tracing::warn!("Failed to set window position: {}", err);
    }

    // Whether the window is either transitioning to or from fullscreen.
    #[cfg(target_os = "windows")]
    {
      let is_transitioning_fullscreen =
        match (window.prev_state(), window.state()) {
          (Some(_), WindowState::Fullscreen(s)) if !s.maximized => true,
          (Some(WindowState::Fullscreen(_)), _) => true,
          _ => false,
        };

      if is_transitioning_fullscreen {
        if let Err(err) = window.native().mark_fullscreen(matches!(
          window.state(),
          WindowState::Fullscreen(_)
        )) {
          tracing::warn!("Failed to mark window as fullscreen: {}", err);
        }
      }
    }

    // Skip setting taskbar visibility if the window is hidden (has no
    // effect). Since cloaked windows are normally always visible in the
    // taskbar, we only need to set visibility if `show_all_in_taskbar` is
    // `false`.
    #[cfg(target_os = "windows")]
    if config.value.general.hide_method == HideMethod::Cloak
      && !config.value.general.show_all_in_taskbar
      && is_visibility_transition
    {
      if let Err(err) = window.native().set_taskbar_visibility(is_visible)
      {
        tracing::warn!("Failed to set taskbar visibility: {}", err);
      }
    }
  }

  // Commit all deferred window geometry/z-order changes in a single atomic
  // DWM batch via `BeginDeferWindowPos`/`DeferWindowPos`/`EndDeferWindowPos`.
  #[cfg(target_os = "windows")]
  if !deferred_entries.is_empty() {
    commit_deferred_window_positions(&deferred_entries, config);
  }

  Ok(())
}

/// Commits batched Win32 window position updates, handles cross-DPI second
/// passes, and applies visibility transitions (showing incoming windows
/// before hiding outgoing windows).
#[cfg(target_os = "windows")]
fn commit_deferred_window_positions(
  entries: &[DeferredPosEntry],
  config: &UserConfig,
) {
  let natives: Vec<wm_platform::NativeWindow> =
    entries.iter().map(|e| e.window.native().clone()).collect();

  let batch: Vec<_> = entries
    .iter()
    .zip(&natives)
    .map(|(entry, native)| {
      (native, &entry.z_order, &entry.rect, entry.flags)
    })
    .collect();

  if let Err(err) = defer_window_positions(&batch) {
    tracing::warn!("Batched defer_window_positions failed: {}", err);
  }

  // Second pass only for windows that actually crossed DPI boundaries,
  // then immediately clear `has_pending_dpi_adjustment` so future redraws
  // don't pay for redundant double `SetWindowPos` calls.
  let dpi_batch: Vec<_> = entries
    .iter()
    .zip(&natives)
    .filter(|(entry, _)| entry.needs_dpi_second_pass)
    .map(|(entry, native)| {
      entry.window.set_has_pending_dpi_adjustment(false);
      (native, &entry.z_order, &entry.rect, entry.flags)
    })
    .collect();

  if !dpi_batch.is_empty() {
    if let Err(err) = defer_window_positions(&dpi_batch) {
      tracing::warn!("Batched DPI second pass failed: {}", err);
    }
  }

  // Apply visibility transitions in two phases: show incoming windows
  // first, then hide outgoing windows so the desktop never flickers.
  let apply_visibility = |entry: &DeferredPosEntry, visible: bool| {
    let res = if config.value.general.hide_method == HideMethod::Cloak {
      entry.window.native().set_cloaked(!visible)
    } else if visible {
      entry.window.native().show()
    } else {
      entry.window.native().hide()
    };

    if let Err(err) = res {
      tracing::warn!("Failed to update window visibility: {}", err);
    }
  };

  for entry in entries {
    if entry.visibility_transition == Some(true) {
      apply_visibility(entry, true);
    }
  }

  for entry in entries {
    if entry.visibility_transition == Some(false) {
      apply_visibility(entry, false);
    }
  }
}

/// Prepares a window for batched Win32 repositioning or performs immediate
/// positioning for special cases (active drag, `PlaceInCorner`, minimized).
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_lines)]
fn prepare_or_reposition_window_windows(
  window: &WindowContainer,
  hide_corner: HideCorner,
  z_order: WindowZOrder,
  is_visible: bool,
  is_visibility_transition: bool,
  config: &UserConfig,
) -> anyhow::Result<Option<DeferredPosEntry>> {
  use wm_platform::{
    SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOCOPYBITS,
    SWP_NOSENDCHANGING, WS_MAXIMIZEBOX,
  };

  let rect = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);

  // For `HideMethod::PlaceInCorner`, reposition hidden windows to the
  // corner of the monitor.
  if config.value.general.hide_method == HideMethod::PlaceInCorner
    && !is_visible
  {
    const VISIBLE_SLIVER: i32 = 1;

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(None);
  }

  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
    return Ok(None);
  }

  // Query minimized/maximized state at most once per window.
  let is_minimized = window.native().is_minimized()?;
  let is_maximized = window.native().is_maximized()?;

  // Restore window if it's minimized/maximized and shouldn't be. This is
  // needed to be able to move and resize it.
  let should_restore = match &window.state() {
    WindowState::Fullscreen(fullscreen) => {
      !fullscreen.maximized && is_maximized
    }
    WindowState::Minimized => false,
    _ => is_minimized || is_maximized,
  };

  if should_restore {
    window.native().restore(Some(&rect))?;
  }

  let mut swp_flags = SWP_NOACTIVATE
    | SWP_NOCOPYBITS
    | SWP_NOSENDCHANGING
    | SWP_ASYNCWINDOWPOS;

  match &window.state() {
    WindowState::Minimized => {
      if !is_minimized {
        window.native().minimize()?;
      }

      if is_visibility_transition {
        if config.value.general.hide_method == HideMethod::Cloak {
          window.native().set_cloaked(!is_visible)?;
        } else if is_visible {
          window.native().show()?;
        } else {
          window.native().hide()?;
        }
      }

      Ok(None)
    }
    WindowState::Fullscreen(fullscreen)
      if fullscreen.maximized
        && window.native().has_window_style(WS_MAXIMIZEBOX) =>
    {
      if !is_maximized {
        window.native().maximize()?;
      }

      Ok(Some(DeferredPosEntry {
        window: window.clone(),
        z_order,
        rect,
        flags: swp_flags,
        needs_dpi_second_pass: false,
        visibility_transition: is_visibility_transition
          .then_some(is_visible),
      }))
    }
    _ => {
      let needs_dpi_second_pass = window.has_pending_dpi_adjustment();

      // Only send `SWP_FRAMECHANGED` when restoring from min/max or
      // adjusting across DPI boundaries; omitting it on normal moves and
      // resizes avoids triggering expensive non-client repaints in apps
      // like Chromium/Electron/WinUI.
      if should_restore || needs_dpi_second_pass {
        swp_flags |= SWP_FRAMECHANGED;
      }

      Ok(Some(DeferredPosEntry {
        window: window.clone(),
        z_order,
        rect,
        flags: swp_flags,
        needs_dpi_second_pass,
        visibility_transition: is_visibility_transition
          .then_some(is_visible),
      }))
    }
  }
}

#[cfg(not(target_os = "windows"))]
fn reposition_window(
  window: &WindowContainer,
  hide_corner: HideCorner,
  _z_order: &WindowZOrder,
  is_visible: bool,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let rect = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);

  // For `HideMethod::PlaceInCorner`, we need to reposition hidden windows
  // to the corner of the monitor.
  if config.value.general.hide_method == HideMethod::PlaceInCorner
    && !is_visible
  {
    const VISIBLE_SLIVER: i32 = 1;

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    // Even though the window size is unchanged, `NativeWindow::set_frame`
    // is used instead of `NativeWindow::reposition` because the latter
    // resulted in occasional incorrect positionings on macOS.
    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(());
  }

  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
  } else {
    window.native().set_frame(&rect)?;
  }

  Ok(())
}

fn jump_cursor(
  focused_container: Container,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let cursor_jump = &config.value.general.cursor_jump;

  let jump_target = match cursor_jump.trigger {
    CursorJumpTrigger::WindowFocus => Some(focused_container),
    CursorJumpTrigger::MonitorFocus => {
      let target_monitor =
        focused_container.monitor().context("No monitor.")?;

      let cursor_monitor = state
        .dispatcher
        .cursor_position()
        .ok()
        .and_then(|pos| state.monitor_at_point(&pos));

      // Jump to the target monitor if the cursor is not already on it.
      cursor_monitor
        .filter(|monitor| monitor.id() != target_monitor.id())
        .map(|_| target_monitor.into())
    }
  };

  if let Some(jump_target) = jump_target {
    let center = jump_target.to_rect()?.center_point();

    if let Err(err) = state.dispatcher.set_cursor_position(&center) {
      tracing::warn!("Failed to set cursor position: {}", err);
    }
  }

  Ok(())
}

#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn apply_window_effects(
  window: &WindowContainer,
  is_focused: bool,
  apply_all: bool,
  state: &WmState,
  config: &UserConfig,
) {
  #[cfg(target_os = "windows")]
  {
    let window_effects = &config.value.window_effects;
    let focused_cfg = &window_effects.focused_window;
    let other_cfg = &window_effects.other_windows;
    let effect_config = if is_focused { focused_cfg } else { other_cfg };

    // Apply per-window DWM transition suppression on full syncs.
    if apply_all && config.value.general.disable_window_transitions {
      let _ = window.native().set_transitions_disabled(true);
    }

    let has_binding_mode_border = is_focused
      && state
        .binding_modes
        .first()
        .and_then(|mode| mode.border_color.as_ref())
        .is_some();

    // Borders: always evaluate when enabled on either side or when a
    // binding mode defines a border color override.
    if focused_cfg.border.enabled
      || other_cfg.border.enabled
      || has_binding_mode_border
    {
      apply_border_effect(window, is_focused, effect_config, state);
    }

    // Caption color (Win11 title bar background).
    if (focused_cfg.caption_color.enabled
      || other_cfg.caption_color.enabled)
      && (apply_all
        || focused_cfg.caption_color != other_cfg.caption_color)
    {
      let color = effect_config
        .caption_color
        .enabled
        .then_some(&effect_config.caption_color.color);
      let _ = window.native().set_caption_color(color);
    }

    // Caption text color (Win11 title bar text).
    if (focused_cfg.text_color.enabled || other_cfg.text_color.enabled)
      && (apply_all || focused_cfg.text_color != other_cfg.text_color)
    {
      let color = effect_config
        .text_color
        .enabled
        .then_some(&effect_config.text_color.color);
      let _ = window.native().set_text_color(color);
    }

    // Immersive dark mode (Win10 1903+ / Win11 title bar theme).
    if (focused_cfg.dark_mode.enabled || other_cfg.dark_mode.enabled)
      && (apply_all || focused_cfg.dark_mode != other_cfg.dark_mode)
      && effect_config.dark_mode.enabled
    {
      let _ = window.native().set_dark_mode(effect_config.dark_mode.dark);
    }

    // System backdrop material (Win11 22621+ Mica / Acrylic / Tabbed).
    if (focused_cfg.backdrop.enabled || other_cfg.backdrop.enabled)
      && (apply_all || focused_cfg.backdrop != other_cfg.backdrop)
    {
      let style = if effect_config.backdrop.enabled {
        &effect_config.backdrop.style
      } else {
        &BackdropStyle::Auto
      };
      let _ = window.native().set_backdrop_style(style);
    }

    // Hide title bar: skip redundant style churn when focused & unfocused
    // configs match unless doing a full sync.
    if (focused_cfg.hide_title_bar.enabled
      || other_cfg.hide_title_bar.enabled)
      && (apply_all
        || focused_cfg.hide_title_bar != other_cfg.hide_title_bar)
    {
      apply_hide_title_bar_effect(window, effect_config);
    }

    // Corner style: skip redundant DWM calls when both sides match.
    if (focused_cfg.corner_style.enabled || other_cfg.corner_style.enabled)
      && (apply_all || focused_cfg.corner_style != other_cfg.corner_style)
    {
      apply_corner_effect(window, effect_config);
    }

    // Transparency: skip redundant layered-window churn when both sides
    // match.
    if (focused_cfg.transparency.enabled || other_cfg.transparency.enabled)
      && (apply_all || focused_cfg.transparency != other_cfg.transparency)
    {
      apply_transparency_effect(window, effect_config);
    }
  }
}

/// Desired Win11 border attribute for a window.
#[cfg(target_os = "windows")]
#[derive(Clone)]
enum ResolvedBorder {
  Color(Color),
  None,
  Default,
}

#[cfg(target_os = "windows")]
fn apply_border_effect(
  window: &WindowContainer,
  is_focused: bool,
  effect_config: &WindowEffectConfig,
  state: &WmState,
) {
  let binding_mode_color = is_focused
    .then(|| {
      state
        .binding_modes
        .first()
        .and_then(|mode| mode.border_color.clone())
    })
    .flatten();

  let is_single_tiling_window = effect_config.border.hide_on_single_window
    && matches!(window.state(), WindowState::Tiling)
    && window.workspace().is_some_and(|workspace| {
      workspace
        .descendants()
        .filter(Container::is_tiling_window)
        .take(2)
        .count()
        == 1
    });

  let resolved = if let Some(color) = binding_mode_color {
    ResolvedBorder::Color(color)
  } else if is_single_tiling_window {
    ResolvedBorder::None
  } else if effect_config.border.enabled {
    let color = if matches!(window.state(), WindowState::Floating(_)) {
      effect_config
        .border
        .floating_color
        .clone()
        .unwrap_or_else(|| effect_config.border.color.clone())
    } else {
      effect_config.border.color.clone()
    };
    ResolvedBorder::Color(color)
  } else {
    ResolvedBorder::Default
  };

  let apply = |native: &wm_platform::NativeWindow,
               border: &ResolvedBorder| {
    match border {
      ResolvedBorder::Color(color) => {
        let _ = native.set_border_color(Some(color));
      }
      ResolvedBorder::None => {
        let _ = native.set_border_none();
      }
      ResolvedBorder::Default => {
        let _ = native.set_border_color(None);
      }
    }
  };

  let native = window.native().clone();
  let handle = native.id().0;
  let generation = bump_border_generation(handle);

  apply(&native, &resolved);

  // Re-apply border color after a short delay to handle apps that
  // overwrite it on focus, canceling if a newer focus/effect update
  // superseded this generation.
  tokio::task::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    if is_latest_border_generation(handle, generation) && native.is_valid()
    {
      apply(&native, &resolved);
    }
  });
}

#[cfg(target_os = "windows")]
fn apply_hide_title_bar_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let _ = window
    .native()
    .set_title_bar_visibility(!effect_config.hide_title_bar.enabled);
}

#[cfg(target_os = "windows")]
fn apply_corner_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let corner_style = if effect_config.corner_style.enabled {
    &effect_config.corner_style.style
  } else {
    &CornerStyle::Default
  };

  let _ = window.native().set_corner_style(corner_style);
}

#[cfg(target_os = "windows")]
fn apply_transparency_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let transparency = if effect_config.transparency.enabled {
    &effect_config.transparency.opacity
  } else {
    // Reset the transparency to default.
    &OpacityValue::from_alpha(u8::MAX)
  };

  let _ = window.native().set_transparency(transparency);
}

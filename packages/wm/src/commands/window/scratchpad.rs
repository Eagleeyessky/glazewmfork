use anyhow::Context;
use tracing::info;
#[cfg(target_os = "windows")]
use wm_common::HideMethod;
use wm_common::{
  DisplayState, FloatingStateConfig, ScratchpadConfig, WindowState,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;

#[cfg(not(target_os = "windows"))]
use crate::traits::PositionGetters;
use crate::{
  commands::{
    container::{move_container_within_tree, set_focused_descendant},
    general::{cancel_window_animation, shell_exec},
    window::{
      set_window_position, set_window_size, update_window_state,
      WindowPositionTarget,
    },
  },
  models::{Container, WindowContainer},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Moves the focused window into the named scratchpad and hides it.
pub fn move_to_scratchpad(
  name: &str,
  subject_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Ok(window) = subject_container.as_window_container() else {
    return Ok(());
  };

  let scratchpad_cfg = find_scratchpad_config(name, config).cloned();
  let floating_cfg = FloatingStateConfig {
    centered: scratchpad_cfg.as_ref().map_or(
      config.value.window_behavior.state_defaults.floating.centered,
      |c| c.centered,
    ),
    shown_on_top: scratchpad_cfg.as_ref().map_or(
      config.value.window_behavior.state_defaults.floating.shown_on_top,
      |c| c.shown_on_top,
    ),
  };

  let window = update_window_state(
    window,
    WindowState::Floating(floating_cfg),
    state,
    config,
  )?;

  // Moving a sticky window into a scratchpad unpins it so workspace
  // switches do not keep relocating a tucked-away scratchpad.
  window.set_is_sticky(false);
  state.sticky_windows.remove(&window.id());

  // If this scratchpad name previously held a different hidden window,
  // restore it cleanly before rebinding the name so it is never orphaned
  // permanently hidden in `state.hidden_scratchpads`. Only uncloak/show
  // immediately if it belongs to a currently displayed workspace.
  if let Some(&prev_id) = state.scratchpads.get(name) {
    if prev_id != window.id() && state.hidden_scratchpads.remove(&prev_id)
    {
      if let Some(prev_window) = state
        .container_by_id(prev_id)
        .and_then(|c| c.as_window_container().ok())
      {
        let on_displayed_ws = prev_window
          .workspace()
          .is_some_and(|ws| ws.is_displayed());
        if on_displayed_ws {
          prev_window.set_display_state(DisplayState::Shown);
          #[cfg(target_os = "windows")]
          {
            if config.value.general.hide_method == HideMethod::Cloak {
              let _ = prev_window.native().set_cloaked(false);
              let _ = prev_window.native().set_taskbar_visibility(true);
            } else {
              let _ = prev_window.native().show();
            }
          }
          #[cfg(not(target_os = "windows"))]
          {
            if let Ok(rect) = prev_window.to_rect() {
              let _ = prev_window.native().set_frame(&rect);
            }
          }
          state.pending_sync.queue_container_to_redraw(prev_window);
        }
      }
    }
  }

  state.scratchpads.insert(name.to_string(), window.id());
  hide_scratchpad_window(&window, state, config);

  info!("Moved window into scratchpad '{name}': {window}");
  Ok(())
}

/// Toggles visibility of a named dropdown scratchpad window on the focused
/// workspace, launching its configured command if no matching window exists.
pub fn toggle_scratchpad(
  name: &str,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let scratchpad_cfg = find_scratchpad_config(name, config).cloned();

  // Resolve existing scratchpad window by registered ID, or claim a
  // matching managed window from `scratchpad_cfg.match_window`.
  let existing_window = state
    .scratchpads
    .get(name)
    .copied()
    .and_then(|id| state.container_by_id(id))
    .and_then(|c| c.as_window_container().ok())
    .or_else(|| {
      let cfg = scratchpad_cfg.as_ref()?;
      find_matching_window(cfg, state)
    });

  let Some(window) = existing_window else {
    // Launch the configured scratchpad command if present.
    if let Some(cmd) = scratchpad_cfg.and_then(|c| c.command) {
      info!("Launching scratchpad '{name}' via '{cmd}'.");
      shell_exec(&cmd, false, state)?;
    } else {
      info!("No window or launch command found for scratchpad '{name}'.");
    }
    return Ok(());
  };

  state.scratchpads.insert(name.to_string(), window.id());

  let focused_workspace = state
    .focused_container()
    .and_then(|c| c.workspace())
    .context("No focused workspace.")?;

  let is_hidden = state.hidden_scratchpads.contains(&window.id());
  let is_on_focused_workspace = window
    .workspace()
    .is_some_and(|w| w.id() == focused_workspace.id());

  if !is_hidden && is_on_focused_workspace {
    // Convert tiling windows to floating before hiding so hiding a newly
    // claimed tiling window never leaves a cloaked blank hole in the
    // tiling layout.
    let window = if matches!(window.state(), WindowState::Floating(_)) {
      window
    } else {
      let floating_cfg = FloatingStateConfig {
        centered: scratchpad_cfg.as_ref().map_or(
          config.value.window_behavior.state_defaults.floating.centered,
          |c| c.centered,
        ),
        shown_on_top: scratchpad_cfg.as_ref().map_or(
          config.value.window_behavior.state_defaults.floating.shown_on_top,
          |c| c.shown_on_top,
        ),
      };
      update_window_state(
        window,
        WindowState::Floating(floating_cfg),
        state,
        config,
      )?
    };
    state.scratchpads.insert(name.to_string(), window.id());
    hide_scratchpad_window(&window, state, config);
    info!("Hid scratchpad '{name}': {window}");
  } else {
    show_scratchpad_window(
      window,
      &focused_workspace,
      scratchpad_cfg.as_ref(),
      state,
      config,
    )?;
    info!("Shown scratchpad '{name}'.");
  }

  Ok(())
}

/// Hides a scratchpad window and shifts focus back to a visible window or
/// workspace.
fn hide_scratchpad_window(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) {
  state.hidden_scratchpads.insert(window.id());
  cancel_window_animation(window.native().id());

  // Shift focus away from the scratchpad if it is currently focused,
  // skipping minimized windows and arming the OS focus-override guard.
  if state
    .focused_container()
    .is_some_and(|focused| focused.id() == window.id())
  {
    if let Some(workspace) = window.workspace() {
      let fallback = workspace
        .descendant_focus_order()
        .find(|c| {
          c.id() != window.id()
            && !state.hidden_scratchpads.contains(&c.id())
            && c
              .as_window_container()
              .is_ok_and(|w| w.state() != WindowState::Minimized)
        })
        .unwrap_or_else(|| workspace.clone().into());

      set_focused_descendant(&fallback, None);
      state.pending_sync.queue_focus_change();
      state.unmanaged_or_minimized_timestamp =
        Some(std::time::Instant::now());
    }
  }

  // Transition `display_state` before hiding so `handle_window_hidden`
  // recognizes the transition under `Hide` / `PlaceInCorner` and never
  // unmanages the scratchpad window.
  #[cfg(target_os = "windows")]
  {
    if config.value.general.hide_method == HideMethod::Cloak {
      window.set_display_state(DisplayState::Hidden);
      let _ = window.native().set_cloaked(true);
      let _ = window.native().set_taskbar_visibility(false);
    } else {
      window.set_display_state(DisplayState::Hiding);
      let _ = window.native().hide();
    }
  }
  #[cfg(not(target_os = "windows"))]
  {
    let _ = config;
    window.set_display_state(DisplayState::Hidden);
    let _ = window.native().minimize();
  }

  state.pending_sync.queue_focused_effect_update();
}

/// Moves a scratchpad window onto `focused_workspace` as floating, shows
/// and focuses it.
fn show_scratchpad_window(
  window: WindowContainer,
  focused_workspace: &crate::models::Workspace,
  scratchpad_cfg: Option<&ScratchpadConfig>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  state.hidden_scratchpads.remove(&window.id());

  let centered = scratchpad_cfg.map_or(
    config.value.window_behavior.state_defaults.floating.centered,
    |c| c.centered,
  );
  let shown_on_top = scratchpad_cfg.map_or(
    config.value.window_behavior.state_defaults.floating.shown_on_top,
    |c| c.shown_on_top,
  );

  let window = update_window_state(
    window,
    WindowState::Floating(FloatingStateConfig {
      centered,
      shown_on_top,
    }),
    state,
    config,
  )?;

  if window
    .workspace()
    .is_none_or(|w| w.id() != focused_workspace.id())
  {
    move_container_within_tree(
      &window.clone().into(),
      &focused_workspace.clone().into(),
      focused_workspace.child_count(),
      state,
    )?;
    window.set_has_pending_dpi_adjustment(true);
  }

  if let Some(cfg) = scratchpad_cfg {
    if cfg.width.is_some() || cfg.height.is_some() {
      set_window_size(
        window.clone(),
        cfg.width.clone(),
        cfg.height.clone(),
        state,
      )?;
    }
  }

  if centered {
    set_window_position(
      window.clone(),
      &WindowPositionTarget::Centered,
      state,
    )?;
  }

  // Mark `DisplayState::Shown` directly after unhiding/uncloaking so
  // `platform_sync` doesn't duplicate the visibility call and
  // `PlaceInCorner` never gets stuck in `DisplayState::Showing`.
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
  #[cfg(not(target_os = "windows"))]
  {
    let _ = window.native().focus();
    if let Ok(rect) = window.to_rect() {
      let _ = window.native().set_frame(&rect);
    }
  }

  set_focused_descendant(&window.clone().into(), None);
  state
    .pending_sync
    .queue_container_to_redraw(window)
    .queue_workspace_to_reorder(focused_workspace.clone())
    .queue_focus_change()
    .queue_focused_effect_update();

  Ok(())
}

/// Finds a configured `ScratchpadConfig` by name.
fn find_scratchpad_config<'a>(
  name: &str,
  config: &'a UserConfig,
) -> Option<&'a ScratchpadConfig> {
  config
    .value
    .scratchpads
    .iter()
    .find(|cfg| cfg.name == name)
}

/// Finds an existing managed window matching a `ScratchpadConfig`'s criteria.
fn find_matching_window(
  cfg: &ScratchpadConfig,
  state: &WmState,
) -> Option<WindowContainer> {
  if cfg.match_window.is_empty() {
    return None;
  }

  state.windows().into_iter().find(|window| {
    let props = window.native_properties();
    cfg.match_window.iter().any(|m| {
      let proc_ok = m
        .window_process
        .as_ref()
        .is_none_or(|mt| mt.is_match(&props.process_name));
      let title_ok = m
        .window_title
        .as_ref()
        .is_none_or(|mt| mt.is_match(&props.title));
      let class_ok = {
        #[cfg(target_os = "windows")]
        {
          m.window_class
            .as_ref()
            .is_none_or(|mt| mt.is_match(&props.class_name))
        }
        #[cfg(not(target_os = "windows"))]
        {
          m.window_class.is_none()
        }
      };

      proc_ok && title_ok && class_ok
    })
  })
}

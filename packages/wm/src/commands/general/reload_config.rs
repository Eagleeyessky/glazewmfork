use anyhow::Context;
use tracing::{info, warn};
#[cfg(target_os = "windows")]
use wm_common::{HideMethod, ParsedConfig};
use wm_common::{WindowRuleEvent, WmEvent};
#[cfg(target_os = "windows")]
use wm_platform::{
  BackdropStyle, CornerStyle, NativeWindowWindowsExt, OpacityValue,
};

use crate::{
  commands::{
    container::enforce_master_ratio, window::run_window_rules,
    workspace::sort_workspaces,
  },
  traits::{CommonGetters, TilingSizeGetters, WindowGetters},
  user_config::UserConfig,
  wm::WindowManager,
  wm_state::WmState,
};

pub fn reload_config(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  info!("Config reloaded.");

  // Keep reference to old config for comparison.
  #[cfg(target_os = "windows")]
  let old_config = config.value.clone();

  // Re-evaluate user config file and set its values in state.
  config.reload()?;

  // Clear per-window overrides before re-evaluating window rules so
  // deleted `set-transparency` / `set-title-bar-visibility` rules revert.
  state.window_effect_overrides.clear();

  // Re-run window rules on all active visible windows (skip hidden
  // scratchpads so rules don't re-tile tucked-away scratchpads).
  for window in state.windows() {
    if state.hidden_scratchpads.contains(&window.id()) {
      continue;
    }
    window.set_done_window_rules(Vec::new());
    run_window_rules(window, &WindowRuleEvent::Manage, state, config)?;
  }

  update_workspace_configs(state, config)?;

  update_container_gaps(state, config);

  #[cfg(target_os = "windows")]
  update_window_effects(&old_config, state, config);

  // Ensure all non-scratchpad windows are properly unhidden/uncloaked when
  // `hide_method` is changed.
  #[cfg(target_os = "windows")]
  if old_config.general.hide_method != config.value.general.hide_method {
    for window in state.windows() {
      if state.hidden_scratchpads.contains(&window.id()) {
        continue;
      }

      match config.value.general.hide_method {
        HideMethod::Cloak => {
          let _ = window.native().show();
        }
        HideMethod::Hide | HideMethod::PlaceInCorner => {
          if old_config.general.hide_method == HideMethod::Cloak {
            let _ = window.native().set_cloaked(false);
            let _ = window.native().set_taskbar_visibility(true);
          } else if old_config.general.hide_method == HideMethod::Hide
            && config.value.general.hide_method
              == HideMethod::PlaceInCorner
          {
            let _ = window.native().show();
          }
        }
      }
    }
  }

  // Ensure all windows are shown in taskbar when `show_all_in_taskbar` is
  // changed.
  #[cfg(target_os = "windows")]
  if old_config.general.show_all_in_taskbar
    != config.value.general.show_all_in_taskbar
    && config.value.general.show_all_in_taskbar
  {
    for window in state.windows() {
      let _ = window.native().set_taskbar_visibility(true);
    }
  }

  // Reset per-window DWM transition suppression when disabled in config.
  #[cfg(target_os = "windows")]
  if old_config.general.disable_window_transitions
    && !config.value.general.disable_window_transitions
  {
    for window in state.windows() {
      let _ = window.native().set_transitions_disabled(false);
    }
  }

  // Clear active binding modes and notify subscribers.
  if !state.binding_modes.is_empty() {
    state.binding_modes = Vec::new();
    state.emit_event(WmEvent::BindingModesChanged {
      new_binding_modes: Vec::new(),
    });
  }

  // Redraw full container tree.
  state
    .pending_sync
    .queue_container_to_redraw(state.root_container.clone());

  // Emit the updated config.
  state.emit_event(WmEvent::UserConfigChanged {
    config_path: config
      .path
      .to_str()
      .context("Invalid config path.")?
      .to_string(),
    config_string: config.value_str.clone(),
    parsed_config: Box::new(config.value.clone()),
  });

  // Run config reload commands.
  WindowManager::run_commands(
    &config.value.general.config_reload_commands.clone(),
    state.focused_container().context("No focused container.")?,
    state,
    config,
  )?;

  Ok(())
}

/// Update configs of active workspaces.
fn update_workspace_configs(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspaces = state.workspaces();

  for workspace in &workspaces {
    let monitor = workspace.monitor().context("No monitor.")?;

    let workspace_config = config
      .value
      .workspaces
      .iter()
      .find(|config| config.name == workspace.config().name)
      .or_else(|| {
        // When the workspace config is not found, the current name of the
        // workspace has been removed. So, we reassign the first suitable
        // workspace config to the workspace.
        config
          .workspace_config_for_monitor(&monitor, &workspaces)
          .or_else(|| config.next_inactive_workspace_config(&workspaces))
      });

    match workspace_config {
      None => {
        warn!(
          "Unable to update workspace config. No available workspace configs."
        );
      }
      Some(workspace_config) => {
        if *workspace_config != workspace.config() {
          workspace.set_config(workspace_config.clone());

          sort_workspaces(&monitor, config)?;

          state.emit_event(WmEvent::WorkspaceUpdated {
            updated_workspace: workspace.to_dto()?,
          });
        }
        enforce_master_ratio(workspace, config);
      }
    }
  }

  Ok(())
}

/// Updates outer gap of workspaces and inner gaps of tiling containers,
/// honoring per-workspace gap overrides.
fn update_container_gaps(state: &mut WmState, config: &UserConfig) {
  for workspace in state.workspaces() {
    let effective_gaps = workspace.effective_gaps(&config.value.gaps);
    workspace.set_gaps_config(effective_gaps.clone());

    for container in workspace
      .descendants()
      .filter_map(|container| container.as_tiling_container().ok())
    {
      container.set_gaps_config(effective_gaps.clone());
    }
  }
}

#[cfg(target_os = "windows")]
fn update_window_effects(
  old_config: &ParsedConfig,
  state: &mut WmState,
  config: &UserConfig,
) {
  let window_effects = &config.value.window_effects;
  let old_window_effects = &old_config.window_effects;

  let windows = state.windows();

  let reset_border = !window_effects.focused_window.border.enabled
    && !window_effects.other_windows.border.enabled
    && (old_window_effects.focused_window.border.enabled
      || old_window_effects.other_windows.border.enabled);

  let reset_caption_color =
    !window_effects.focused_window.caption_color.enabled
      && !window_effects.other_windows.caption_color.enabled
      && (old_window_effects.focused_window.caption_color.enabled
        || old_window_effects.other_windows.caption_color.enabled);

  let reset_text_color = !window_effects.focused_window.text_color.enabled
    && !window_effects.other_windows.text_color.enabled
    && (old_window_effects.focused_window.text_color.enabled
      || old_window_effects.other_windows.text_color.enabled);

  let reset_dark_mode = !window_effects.focused_window.dark_mode.enabled
    && !window_effects.other_windows.dark_mode.enabled
    && (old_window_effects.focused_window.dark_mode.enabled
      || old_window_effects.other_windows.dark_mode.enabled);

  let reset_backdrop = !window_effects.focused_window.backdrop.enabled
    && !window_effects.other_windows.backdrop.enabled
    && (old_window_effects.focused_window.backdrop.enabled
      || old_window_effects.other_windows.backdrop.enabled);

  let reset_corner_style =
    !window_effects.focused_window.corner_style.enabled
      && !window_effects.other_windows.corner_style.enabled
      && (old_window_effects.focused_window.corner_style.enabled
        || old_window_effects.other_windows.corner_style.enabled);

  let reset_title_bar =
    !window_effects.focused_window.hide_title_bar.enabled
      && !window_effects.other_windows.hide_title_bar.enabled
      && (old_window_effects.focused_window.hide_title_bar.enabled
        || old_window_effects.other_windows.hide_title_bar.enabled);

  let reset_transparency =
    !window_effects.focused_window.transparency.enabled
      && !window_effects.other_windows.transparency.enabled
      && (old_window_effects.focused_window.transparency.enabled
        || old_window_effects.other_windows.transparency.enabled);

  for window in &windows {
    let native = window.native();
    if reset_border {
      let _ = native.set_border_color(None);
    }
    if reset_caption_color {
      let _ = native.set_caption_color(None);
    }
    if reset_text_color {
      let _ = native.set_text_color(None);
    }
    if reset_dark_mode {
      let _ = native.set_dark_mode(false);
    }
    if reset_backdrop {
      let _ = native.set_backdrop_style(&BackdropStyle::Auto);
    }
    if reset_corner_style {
      let _ = native.set_corner_style(&CornerStyle::Default);
    }
    if reset_title_bar
      && state.title_bar_hidden_windows.remove(&native.id())
    {
      let _ = native.set_title_bar_visibility(true);
    }
    if reset_transparency {
      let _ = native.set_transparency(&OpacityValue::from_alpha(u8::MAX));
    }
  }

  state.pending_sync.queue_all_effects_update();
}

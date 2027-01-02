use anyhow::Context;
use tracing::{info, warn};
#[cfg(target_os = "windows")]
use wm_common::{
  DisplayState, HideMethod, ParsedConfig, SubscribableEvent,
};
use wm_common::{TilingDirection, TilingLayout, WindowRuleEvent, WmEvent};
#[cfg(target_os = "windows")]
use wm_platform::{
  BackdropStyle, CornerStyle, NativeWindowWindowsExt, OpacityValue,
};

use crate::{
  commands::{
    container::{balance_sizes, enforce_master_ratio},
    window::run_window_rules,
    workspace::{
      flatten_all_splits_in_workspace, reorganize_as_master_stack,
      sort_workspaces,
    },
  },
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  user_config::UserConfig,
  wm::WindowManager,
  wm_state::WmState,
};

#[allow(clippy::too_many_lines)]
pub fn reload_config(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  info!("Config reloaded.");

  // Keep reference to old config for comparison.
  let old_global_layout = config.value.window_behavior.layout;
  let old_global_master_ratio = config.value.window_behavior.master_ratio;
  #[cfg(target_os = "windows")]
  let old_config = config.value.clone();

  // Re-evaluate user config file and set its values in state.
  config.reload()?;

  // Snapshot previous per-window effect overrides before clearing so any
  // deleted `set-transparency` / `set-title-bar-visibility` rules revert
  // cleanly on the OS window even when global defaults are disabled.
  let prev_overrides = std::mem::take(&mut state.window_effect_overrides);

  // Re-run window rules on all active non-scratchpad, non-sticky windows
  // (preserve existing overrides on skipped scratchpad/sticky windows).
  let scratchpad_ids: std::collections::HashSet<uuid::Uuid> =
    state.scratchpads.values().copied().collect();
  for window in state.windows() {
    let win_id = window.id();
    if state.hidden_scratchpads.contains(&win_id)
      || state.sticky_windows.contains(&win_id)
      || scratchpad_ids.contains(&win_id)
    {
      let native_id = window.native().id();
      if let Some(ov) = prev_overrides.get(&native_id) {
        state.window_effect_overrides.insert(native_id, ov.clone());
      }
      continue;
    }
    window.set_done_window_rules(Vec::new());
    run_window_rules(window, &WindowRuleEvent::Manage, state, config)?;
  }

  // Revert OS title-bar / transparency overrides on windows whose rules
  // were removed from the reloaded config.
  #[cfg(target_os = "windows")]
  for window in state.windows() {
    let native_id = window.native().id();
    let Some(old_ov) = prev_overrides.get(&native_id) else {
      continue;
    };
    let new_ov = state.window_effect_overrides.get(&native_id);
    if old_ov.title_bar_visible == Some(false)
      && new_ov.and_then(|o| o.title_bar_visible) != Some(false)
      && !config
        .value
        .window_effects
        .focused_window
        .hide_title_bar
        .enabled
      && !config
        .value
        .window_effects
        .other_windows
        .hide_title_bar
        .enabled
      && state.title_bar_hidden_windows.remove(&native_id)
    {
      let _ = window.native().set_title_bar_visibility(true);
      window.set_is_title_bar_hidden(false);
      let _ =
        state.emit_event_lazy(&SubscribableEvent::WindowUpdated, || {
          Ok(WmEvent::WindowUpdated {
            updated_window: window.to_dto()?,
          })
        });
    }
    if old_ov.transparency.is_some()
      && new_ov.and_then(|o| o.transparency.as_ref()).is_none()
      && !config
        .value
        .window_effects
        .focused_window
        .transparency
        .enabled
      && !config
        .value
        .window_effects
        .other_windows
        .transparency
        .enabled
    {
      let prev_layered = window.native().is_wm_layered();
      let _ = window
        .native()
        .set_transparency(&OpacityValue::from_alpha(u8::MAX));
      if window.native().is_wm_layered() != prev_layered {
        let _ =
          state.emit_event_lazy(&SubscribableEvent::WindowUpdated, || {
            Ok(WmEvent::WindowUpdated {
              updated_window: window.to_dto()?,
            })
          });
      }
    }
  }

  update_workspace_configs(
    old_global_layout,
    old_global_master_ratio,
    state,
    config,
  )?;

  update_container_gaps(state, config);

  #[cfg(target_os = "windows")]
  update_window_effects(&old_config, state, config);

  // When `hide_method` changes, undo the previous hide method cleanly AND
  // reset hidden windows' `display_state` to `Shown` so `platform_sync`
  // immediately re-hides non-displayed workspace windows under the NEW
  // `hide_method` instead of dumping them onto the active desktop. Hidden
  // scratchpads are migrated directly to the new hide method so they are
  // never stranded permanently invisible.
  #[cfg(target_os = "windows")]
  if old_config.general.hide_method != config.value.general.hide_method {
    for window in state.windows() {
      if state.hidden_scratchpads.contains(&window.id()) {
        // Undo the old hide mechanism first.
        if old_config.general.hide_method == HideMethod::Cloak {
          let _ = window.native().set_cloaked(false);
          let _ = window.native().set_taskbar_visibility(true);
        } else {
          let _ = window.native().show();
        }
        // Immediately re-hide using the new hide mechanism.
        if config.value.general.hide_method == HideMethod::Cloak {
          window.set_display_state(DisplayState::Hidden);
          let _ = window.native().set_cloaked(true);
          let _ = window.native().set_taskbar_visibility(false);
        } else {
          window.set_display_state(DisplayState::Hiding);
          let _ = window.native().hide();
        }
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

      if window.workspace().is_some_and(|ws| !ws.is_displayed()) {
        window.set_display_state(DisplayState::Shown);
      }
    }
  }

  // Ensure all visible/non-scratchpad windows are shown in taskbar when
  // `show_all_in_taskbar` is enabled (never expose tucked-away
  // scratchpads).
  #[cfg(target_os = "windows")]
  if old_config.general.show_all_in_taskbar
    != config.value.general.show_all_in_taskbar
    && config.value.general.show_all_in_taskbar
  {
    for window in state.windows() {
      if state.hidden_scratchpads.contains(&window.id()) {
        continue;
      }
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
  old_global_layout: TilingLayout,
  old_global_master_ratio: f32,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspaces = state.workspaces();
  let new_global_layout = config.value.window_behavior.layout;
  let new_global_ratio = config.value.window_behavior.master_ratio;
  let global_layout_changed = old_global_layout != new_global_layout;
  let global_ratio_changed =
    (old_global_master_ratio - new_global_ratio).abs() > f32::EPSILON;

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

    workspace.set_default_layout(new_global_layout);
    workspace.set_default_master_ratio(new_global_ratio);
    workspace.set_default_scrolling_column_width(
      config.value.window_behavior.scrolling_column_width,
    );
    let tb = &config.value.window_effects.tab_bar;
    workspace.set_tab_bar_metrics(tb.enabled, tb.height_px, tb.gap_px);

    match workspace_config {
      None => {
        warn!(
          "Unable to update workspace config. No available workspace configs."
        );
      }
      Some(workspace_config) => {
        let prev_ws_config = workspace.config();
        let prev_effective_layout =
          workspace.effective_layout(old_global_layout);
        let ws_layout_changed =
          prev_ws_config.layout != workspace_config.layout;
        let ws_ratio_changed =
          prev_ws_config.master_ratio != workspace_config.master_ratio;

        if ws_layout_changed || global_layout_changed {
          workspace.clear_active_layout();
          workspace.set_prev_layout_before_monocle(None);
          workspace.set_prev_layout_before_tabbed(None);
        }
        if ws_ratio_changed || global_ratio_changed {
          workspace.clear_active_master_ratio();
        }

        let config_changed = *workspace_config != prev_ws_config;
        if config_changed {
          workspace.set_config(workspace_config.clone());
          sort_workspaces(&monitor, config)?;
        }

        let next_effective_layout =
          workspace.effective_layout(new_global_layout);
        if next_effective_layout != prev_effective_layout {
          match next_effective_layout {
            TilingLayout::Columns => {
              workspace.set_tiling_direction(TilingDirection::Horizontal);
              let _ = flatten_all_splits_in_workspace(workspace);
              let _ = balance_sizes(&workspace.clone().into(), state);
            }
            TilingLayout::MasterStack => {
              workspace.set_tiling_direction(
                workspace.preferred_master_direction(),
              );
              let _ = reorganize_as_master_stack(workspace, config);
            }
            TilingLayout::Manual
            | TilingLayout::Dwindle
            | TilingLayout::CenteredMaster
            | TilingLayout::Grid
            | TilingLayout::Scrolling
            | TilingLayout::Tabbed
            | TilingLayout::Monocle => {}
          }
          state
            .pending_sync
            .queue_workspace_to_reorder(workspace.clone());
        }

        enforce_master_ratio(workspace, config);

        if config_changed
          || next_effective_layout != prev_effective_layout
          || ws_ratio_changed
          || global_ratio_changed
        {
          state.emit_event(WmEvent::WorkspaceUpdated {
            updated_workspace: workspace.to_dto()?,
          });
        }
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
      window.set_is_title_bar_hidden(false);
      let _ =
        state.emit_event_lazy(&SubscribableEvent::WindowUpdated, || {
          Ok(WmEvent::WindowUpdated {
            updated_window: window.to_dto()?,
          })
        });
    }
    if reset_transparency {
      let prev_layered = native.is_wm_layered();
      let _ = native.set_transparency(&OpacityValue::from_alpha(u8::MAX));
      if native.is_wm_layered() != prev_layered {
        let _ =
          state.emit_event_lazy(&SubscribableEvent::WindowUpdated, || {
            Ok(WmEvent::WindowUpdated {
              updated_window: window.to_dto()?,
            })
          });
      }
    }
  }

  state.pending_sync.queue_all_effects_update();
}

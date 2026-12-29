use std::{collections::HashMap, env, fs, path::PathBuf};

use anyhow::{Context, Result};
use wm_common::{
  InvokeCommand, KeybindingConfig, MatchType, ParsedConfig,
  WindowMatchConfig, WindowRuleConfig, WindowRuleEvent, WorkspaceConfig,
};

use crate::{
  models::{Monitor, WindowContainer, Workspace},
  traits::{CommonGetters, WindowGetters},
};

/// Resource string for the sample config file.
const SAMPLE_CONFIG: &str =
  include_str!("../../../resources/assets/sample-config.yaml");

#[derive(Debug)]
pub struct UserConfig {
  /// Path to the user config file.
  pub path: PathBuf,

  /// Parsed user config value.
  pub value: ParsedConfig,

  /// Unparsed user config string.
  pub value_str: String,

  /// Hashmap of window rule event types (e.g. `WindowRuleEvent::Manage`)
  /// and the corresponding window rules of that type.
  window_rules_by_event: HashMap<WindowRuleEvent, Vec<WindowRuleConfig>>,
}

impl UserConfig {
  /// Creates an instance of `UserConfig`. Reads and validates the user
  /// config from the given path.
  ///
  /// Creates a new config file from sample if it doesn't exist.
  pub fn new(config_path: Option<PathBuf>) -> anyhow::Result<Self> {
    let default_config_path = home::home_dir()
      .context("Unable to get home directory.")?
      .join(".glzr/glazewm/config.yaml");

    let config_path = config_path
      .or_else(|| env::var("GLAZEWM_CONFIG_PATH").ok().map(PathBuf::from))
      .unwrap_or(default_config_path);

    let (config_value, config_str) = Self::read(&config_path)?;

    let window_rules_by_event = Self::window_rules_by_event(&config_value);

    Ok(Self {
      path: config_path,
      value: config_value,
      value_str: config_str,
      window_rules_by_event,
    })
  }

  /// Reads and validates the user config from the given path.
  ///
  /// Creates a new config file from sample if it doesn't exist.
  fn read(
    config_path: &PathBuf,
  ) -> anyhow::Result<(ParsedConfig, String)> {
    if !config_path.exists() {
      Self::create_sample(config_path)?;
    }

    let config_str = fs::read_to_string(config_path)
      .context("Unable to read config file.")?;

    // TODO: Improve error formatting of serde_yaml errors. Something
    // similar to https://github.com/AlexanderThaller/format_serde_error
    let config_value: ParsedConfig = serde_yaml::from_str(&config_str)?;

    for warning in Self::validate(&config_value) {
      tracing::warn!("Config validation warning: {warning}");
    }

    Ok((config_value, config_str))
  }

  /// Validates parsed configuration semantics and returns actionable
  /// warning messages (non-fatal so partial configs still start).
  #[must_use]
  pub fn validate(config: &ParsedConfig) -> Vec<String> {
    let mut warnings = Vec::new();

    if config.workspaces.is_empty() {
      warnings.push("`workspaces` list is empty.".to_string());
    }

    let mut seen_workspaces = std::collections::HashSet::new();
    for ws in &config.workspaces {
      if !seen_workspaces.insert(ws.name.as_str()) {
        warnings
          .push(format!("Duplicate workspace name '{}' in config.", ws.name));
      }
      if let Some(ratio) = ws.master_ratio {
        if !ratio.is_finite() || !(0.1..=0.9).contains(&ratio) {
          warnings.push(format!(
            "Workspace '{}' has `master_ratio` {ratio} outside 0.1..=0.9.",
            ws.name
          ));
        }
      }
    }

    let global_ratio = config.window_behavior.master_ratio;
    if !global_ratio.is_finite() || !(0.1..=0.9).contains(&global_ratio) {
      warnings.push(format!(
        "`window_behavior.master_ratio` ({global_ratio}) is outside 0.1..=0.9."
      ));
    }

    if config.animations.duration_ms > 2000 {
      warnings.push(format!(
        "`animations.duration_ms` ({}) exceeds 2000ms and will be clamped.",
        config.animations.duration_ms
      ));
    }

    let mut seen_scratchpads = std::collections::HashSet::new();
    for sp in &config.scratchpads {
      if !seen_scratchpads.insert(sp.name.as_str()) {
        warnings
          .push(format!("Duplicate scratchpad name '{}' in config.", sp.name));
      }
      Self::validate_match_list(&sp.match_window, &mut warnings);
    }

    for rule in &config.window_rules {
      Self::validate_match_list(&rule.match_window, &mut warnings);
    }

    warnings
  }

  fn validate_match_list(
    matches: &[WindowMatchConfig],
    warnings: &mut Vec<String>,
  ) {
    let check = |field: &str, m: &Option<MatchType>, out: &mut Vec<String>| {
      if let Some(match_type) = m {
        if let Err(err) = match_type.validate_regex() {
          out.push(format!("Invalid regex in `{field}`: {err}"));
        }
      }
    };

    for m in matches {
      check("window_process", &m.window_process, warnings);
      check("window_class", &m.window_class, warnings);
      check("window_title", &m.window_title, warnings);
    }
  }

  /// Initializes a new config file from the sample config resource.
  fn create_sample(config_path: &PathBuf) -> Result<()> {
    let parent_dir =
      config_path.parent().context("Invalid config path.")?;

    fs::create_dir_all(parent_dir).with_context(|| {
      format!("Unable to create directory {}.", config_path.display())
    })?;

    fs::write(config_path, SAMPLE_CONFIG).with_context(|| {
      format!("Unable to write to {}.", config_path.display())
    })?;

    Ok(())
  }

  pub fn reload(&mut self) -> anyhow::Result<()> {
    let (config_value, config_str) = Self::read(&self.path)?;

    self.window_rules_by_event =
      Self::window_rules_by_event(&config_value);
    self.value = config_value;
    self.value_str = config_str;

    Ok(())
  }

  #[allow(clippy::too_many_lines)]
  fn default_window_rules(
    config_value: &ParsedConfig,
  ) -> Vec<WindowRuleConfig> {
    let mut window_rules = Vec::new();

    let floating_defaults =
      &config_value.window_behavior.state_defaults.floating;

    // Default float rules.
    window_rules.push(WindowRuleConfig {
      commands: vec![InvokeCommand::SetFloating {
        centered: Some(floating_defaults.centered),
        shown_on_top: Some(floating_defaults.shown_on_top),
        x_pos: None,
        y_pos: None,
        width: None,
        height: None,
      }],
      match_window: vec![
        WindowMatchConfig {
          window_class: Some(MatchType::Equals { equals:
          // W10/W11 system dialog shown when moving and deleting files.
          "OperationStatusWindow".to_string(),
        }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_class: Some(MatchType::Equals { equals:
          // W10/W11 system dialogs (e.g. File Explorer save/open dialog).
          "#32770".to_string(),
        }),
          ..WindowMatchConfig::default()
        },
      ],
      on: vec![WindowRuleEvent::Manage],
      run_once: true,
    });

    // Default ignore rules (built-in Windows compatibility preset).
    window_rules.push(WindowRuleConfig {
      commands: vec![InvokeCommand::Ignore],
      match_window: vec![
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "SearchApp".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "SearchHost".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "ShellExperienceHost".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            // W10/11 start menu.
            equals: "StartMenuExperienceHost".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            // W10/11 screen snipping tool.
            equals: "ScreenClippingHost".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            // W11 lock screen.
            equals: "LockApp".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            // Xbox Game Bar overlay.
            equals: "GameBar".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            // Status bars: Zebar and YASB.
            equals: "zebar".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "yasb".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          // Browser Picture-in-Picture popups.
          window_title: Some(MatchType::Regex {
            regex: "[Pp]icture.in.[Pp]icture".to_string(),
          }),
          window_class: Some(MatchType::Regex {
            regex: "Chrome_WidgetWin_1|MozillaDialogClass".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          // PowerToys Peek, PowerAccent, ColorPicker, CropAndLock.
          window_process: Some(MatchType::Equals {
            equals: "PowerToys".to_string(),
          }),
          window_title: Some(MatchType::Regex {
            regex: ".*? - Peek|Color Picker|Crop And Lock".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "PowerToys".to_string(),
          }),
          window_class: Some(MatchType::Regex {
            regex: r"HwndWrapper\[PowerToys\.PowerAccent.*?\]".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          // Microsoft Office splash/helper windows (non-main).
          window_process: Some(MatchType::Equals {
            equals: "EXCEL".to_string(),
          }),
          window_class: Some(MatchType::NotRegex {
            not_regex: "XLMAIN".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "WINWORD".to_string(),
          }),
          window_class: Some(MatchType::NotRegex {
            not_regex: "OpusApp".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          window_process: Some(MatchType::Equals {
            equals: "POWERPNT".to_string(),
          }),
          window_class: Some(MatchType::NotRegex {
            not_regex: "PPTFrameClass".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          // Steam small notification / overlay popups.
          window_process: Some(MatchType::Equals {
            equals: "steamwebhelper".to_string(),
          }),
          window_title: Some(MatchType::Equals {
            equals: "notificationtoasts".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
        WindowMatchConfig {
          // Discord updater splash.
          window_process: Some(MatchType::Equals {
            equals: "Update".to_string(),
          }),
          window_title: Some(MatchType::Equals {
            equals: "Discord Updater".to_string(),
          }),
          ..WindowMatchConfig::default()
        },
      ],
      on: vec![WindowRuleEvent::Manage],
      run_once: true,
    });

    window_rules
  }

  fn window_rules_by_event(
    config_value: &ParsedConfig,
  ) -> HashMap<WindowRuleEvent, Vec<WindowRuleConfig>> {
    let mut window_rules_by_event = HashMap::new();

    // Combine user-defined window rules with the built-in compatibility
    // ruleset (unless disabled via `general.use_default_window_rules`).
    let default_window_rules = if config_value.general.use_default_window_rules
    {
      Self::default_window_rules(config_value)
    } else {
      Vec::new()
    };
    let all_window_rules = config_value
      .window_rules
      .iter()
      .chain(default_window_rules.iter());

    for window_rule in all_window_rules {
      for event_type in &window_rule.on {
        window_rules_by_event
          .entry(event_type.clone())
          .or_insert_with(Vec::new)
          .push(window_rule.clone());
      }
    }

    window_rules_by_event
  }

  /// Window rules that should be applied to the window when the given
  /// event occurs.
  pub fn pending_window_rules(
    &self,
    window: &WindowContainer,
    event: &WindowRuleEvent,
  ) -> Vec<WindowRuleConfig> {
    let Some(rules_for_event) = self.window_rules_by_event.get(event)
    else {
      return Vec::new();
    };

    let props = window.native_properties();
    let done_rules = window.done_window_rules();

    rules_for_event
      .iter()
      .filter(|rule| {
        // Skip if window has already ran the rule.
        if done_rules.contains(rule) {
          return false;
        }

        // Check if the window matches the rule.
        rule.match_window.iter().any(|match_config| {
          let is_process_match = match_config
            .window_process
            .as_ref()
            .is_none_or(|match_type| {
              // TODO: Temp fix for matching Zebar on both platforms with
              // the same process name. Consider using lowercase for every
              // `equals` match type.
              if props.process_name == "Zebar" {
                match_type.is_match("Zebar")
                  || match_type.is_match("zebar")
              } else {
                match_type.is_match(&props.process_name)
              }
            });

          let is_class_match = {
            #[cfg(target_os = "windows")]
            {
              match_config.window_class.as_ref().is_none_or(|match_type| {
                match_type.is_match(&props.class_name)
              })
            }
            #[cfg(not(target_os = "windows"))]
            {
              match_config.window_class.is_none()
            }
          };

          let is_title_match = match_config
            .window_title
            .as_ref()
            .is_none_or(|match_type| match_type.is_match(&props.title));

          is_process_match && is_class_match && is_title_match
        })
      })
      .cloned()
      .collect()
  }

  pub fn inactive_workspace_configs(
    &self,
    active_workspaces: &[Workspace],
  ) -> Vec<&WorkspaceConfig> {
    self
      .value
      .workspaces
      .iter()
      .filter(|config| {
        !active_workspaces
          .iter()
          .any(|workspace| workspace.config().name == config.name)
      })
      .collect()
  }

  pub fn workspace_config_for_monitor(
    &self,
    monitor: &Monitor,
    active_workspaces: &[Workspace],
  ) -> Option<&WorkspaceConfig> {
    let inactive_configs =
      self.inactive_workspace_configs(active_workspaces);

    inactive_configs.into_iter().find(|&config| {
      config
        .bind_to_monitor
        .as_ref()
        .is_some_and(|monitor_index| {
          monitor.index() == *monitor_index as usize
        })
    })
  }

  /// Gets the first inactive workspace config, prioritizing configs that
  /// don't have a monitor binding.
  pub fn next_inactive_workspace_config(
    &self,
    active_workspaces: &[Workspace],
  ) -> Option<&WorkspaceConfig> {
    let inactive_configs =
      self.inactive_workspace_configs(active_workspaces);

    inactive_configs
      .iter()
      .find(|config| config.bind_to_monitor.is_none())
      .or(inactive_configs.first())
      .copied()
  }

  pub fn workspace_config_index(
    &self,
    workspace_name: &str,
  ) -> Option<usize> {
    self
      .value
      .workspaces
      .iter()
      .position(|config| config.name == workspace_name)
  }

  pub fn sort_workspaces(&self, workspaces: &mut [Workspace]) {
    workspaces.sort_by_key(|workspace| {
      self.workspace_config_index(&workspace.config().name)
    });
  }

  /// Keybinding configs that should be active for the current binding mode
  /// and pause state.
  ///
  /// When paused, only the configs with `InvokeCommand::WmTogglePause` are
  /// returned so that unpausing remains possible.
  pub fn active_keybinding_configs(
    &self,
    binding_modes: &[wm_common::BindingModeConfig],
    is_paused: bool,
  ) -> impl Iterator<Item = KeybindingConfig> {
    let source_configs = if let Some(first_mode) = binding_modes.first() {
      &first_mode.keybindings
    } else {
      &self.value.keybindings
    }
    .clone();

    source_configs.into_iter().filter(move |kb| {
      if is_paused {
        kb.commands
          .contains(&wm_common::InvokeCommand::WmTogglePause)
      } else {
        true
      }
    })
  }
}

#[cfg(test)]
mod tests {
  use wm_platform::BackdropStyle;

  use super::*;

  #[test]
  fn sample_config_parses_cleanly() {
    let parsed: ParsedConfig =
      serde_yaml::from_str(SAMPLE_CONFIG).unwrap();
    assert!(!parsed.general.disable_window_transitions);
    assert!(parsed.window_effects.focused_window.border.enabled);
    assert_eq!(
      parsed.window_effects.focused_window.backdrop.style,
      BackdropStyle::Mica
    );
    assert!(
      parsed
        .window_effects
        .other_windows
        .transparency
        .opacity
        .to_alpha()
        > 0
    );
    assert!(parsed
      .binding_modes
      .iter()
      .any(|mode| mode.name == "resize" && mode.border_color.is_some()));
  }

  #[test]
  fn minimal_legacy_config_deserializes_with_defaults() {
    let parsed: ParsedConfig = serde_yaml::from_str("{}").unwrap();
    assert!(!parsed.general.disable_window_transitions);
    assert!(!parsed.window_effects.focused_window.caption_color.enabled);
    assert!(!parsed.window_effects.focused_window.backdrop.enabled);
    assert!(!parsed.animations.enabled);
    assert!(parsed.window_effects.drag_preview.enabled);
    assert_eq!(parsed.window_behavior.layout, wm_common::TilingLayout::Manual);
    assert_eq!(parsed.scratchpads.len(), 0);
  }

  #[test]
  fn sprint_c_config_fields_and_workspace_gap_overrides_parse() {
    let yaml = r"
animations:
  enabled: true
  duration_ms: 180
  easing: 'spring'
  max_fps: 120
window_behavior:
  layout: 'master_stack'
  master_ratio: 0.62
window_effects:
  focused_window:
    border:
      enabled: true
      use_overlay: true
      width_px: 4
      corner_radius_px: 10
      offset_px: 1
      color: '#8dbcff'
      gradient_color: '#cba6f7'
      gradient_angle_deg: 135.0
workspaces:
  - name: '1'
    layout: 'dwindle'
    default_tiling_direction: 'vertical'
    gaps:
      inner_gap: '8px'
scratchpads:
  - name: 'term'
    command: 'wt'
    match:
      - window_process: { equals: 'WindowsTerminal' }
    width: '70%'
    height: '60%'
  - name: 'notes'
    match_window:
      - window_process: { equals: 'Obsidian' }
";
    let parsed: ParsedConfig = serde_yaml::from_str(yaml).unwrap();
    assert!(parsed.animations.enabled);
    assert_eq!(parsed.animations.duration_ms, 180);
    assert_eq!(parsed.animations.easing, wm_common::AnimationEasing::Spring);
    assert_eq!(
      parsed.window_behavior.layout,
      wm_common::TilingLayout::MasterStack
    );
    assert!(parsed.window_effects.focused_window.border.use_overlay);
    assert_eq!(parsed.window_effects.focused_window.border.width_px, 4);
    assert!(parsed.window_effects.focused_window.border.gradient_color.is_some());
    assert_eq!(parsed.scratchpads.len(), 2);
    assert_eq!(parsed.scratchpads[0].name, "term");
    assert_eq!(parsed.scratchpads[0].match_window.len(), 1);
    assert_eq!(parsed.scratchpads[1].name, "notes");
    assert_eq!(parsed.scratchpads[1].match_window.len(), 1);

    let resolved_gaps = parsed.workspaces[0]
      .gaps
      .as_ref()
      .unwrap()
      .resolve(&parsed.gaps);
    assert_eq!(resolved_gaps.inner_gap.amount, 8.0);
    assert_eq!(resolved_gaps.outer_gap, parsed.gaps.outer_gap);
  }

  #[test]
  fn validator_flags_duplicates_bad_regex_and_out_of_range_values() {
    let yaml = r"
animations:
  duration_ms: 5000
window_behavior:
  master_ratio: 1.5
workspaces:
  - name: '1'
  - name: '1'
scratchpads:
  - name: 'term'
    match:
      - window_title: { regex: '[unclosed' }
  - name: 'term'
";
    let parsed: ParsedConfig = serde_yaml::from_str(yaml).unwrap();
    let warnings = UserConfig::validate(&parsed);
    assert!(warnings.iter().any(|w| w.contains("Duplicate workspace")));
    assert!(warnings.iter().any(|w| w.contains("Duplicate scratchpad")));
    assert!(warnings.iter().any(|w| w.contains("Invalid regex")));
    assert!(warnings.iter().any(|w| w.contains("master_ratio")));
    assert!(warnings.iter().any(|w| w.contains("duration_ms")));
  }
}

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

    let window_rules_by_event =
      Self::window_rules_by_event(&config_value, config_path.parent());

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

    for warning in wm_common::validate_parsed_config(
      &config_value,
      config_path.parent(),
    ) {
      tracing::warn!("Config validation warning: {warning}");
    }

    Ok((config_value, config_str))
  }

  /// Validates parsed configuration semantics and returns actionable
  /// warning messages (non-fatal so partial configs still start).
  #[cfg(test)]
  #[must_use]
  pub fn validate(config: &ParsedConfig) -> Vec<String> {
    wm_common::validate_parsed_config(config, None)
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
      Self::window_rules_by_event(&config_value, self.path.parent());
    self.value = config_value;
    self.value_str = config_str;

    Ok(())
  }

  #[allow(clippy::too_many_lines)]
  fn default_window_rules(
    config_value: &ParsedConfig,
  ) -> Vec<WindowRuleConfig> {
    let match_proc = |p: &str| WindowMatchConfig {
      window_process: Some(MatchType::Equals {
        equals: p.to_string(),
      }),
      ..WindowMatchConfig::default()
    };
    let match_class = |c: &str| WindowMatchConfig {
      window_class: Some(MatchType::Equals {
        equals: c.to_string(),
      }),
      ..WindowMatchConfig::default()
    };
    let match_proc_class = |p: &str, c: &str| WindowMatchConfig {
      window_process: Some(MatchType::Equals {
        equals: p.to_string(),
      }),
      window_class: Some(MatchType::Equals {
        equals: c.to_string(),
      }),
      ..WindowMatchConfig::default()
    };
    let match_proc_not_class_re =
      |p: &str, not_re: &str| WindowMatchConfig {
        window_process: Some(MatchType::Equals {
          equals: p.to_string(),
        }),
        window_class: Some(MatchType::NotRegex {
          not_regex: not_re.to_string(),
        }),
        ..WindowMatchConfig::default()
      };
    let match_proc_title_re =
      |p: &str, title_re: &str| WindowMatchConfig {
        window_process: Some(MatchType::Equals {
          equals: p.to_string(),
        }),
        window_title: Some(MatchType::Regex {
          regex: title_re.to_string(),
        }),
        ..WindowMatchConfig::default()
      };

    let mut window_rules = Vec::new();
    let floating_defaults =
      &config_value.window_behavior.state_defaults.floating;

    // ── Built-in Float Rules (~45 curated Windows dialogs, tools &
    // popouts) ─
    let mut float_matches = vec![
      // Windows system dialogs & utilities.
      match_class("OperationStatusWindow"),
      match_class("#32770"),
      match_proc("CalculatorApp"),
      match_proc("SnippingTool"),
      match_proc("QuickAssist"),
      match_proc("CredentialUIBroker"),
      match_proc("msiexec"),
      match_proc("SystemPropertiesAdvanced"),
      match_proc("SystemPropertiesPerformance"),
      match_proc("control"),
      match_proc("Taskmgr"),
      // Browser Picture-in-Picture popups (strictly anchored title).
      WindowMatchConfig {
        window_title: Some(MatchType::Regex {
          regex: "^[Pp]icture[- ]in[- ][Pp]icture$".to_string(),
        }),
        window_class: Some(MatchType::Regex {
          regex: "Chrome_WidgetWin_1|MozillaDialogClass".to_string(),
        }),
        ..WindowMatchConfig::default()
      },
      // JetBrains IDE modal/tool dialogs (IntelliJ, PyCharm, Rider, RustRover,
      // CLion, GoLand, WebStorm, DataGrip, Android Studio).
      match_class("SunAwtDialog"),
      // Password managers & authenticator popups.
      match_proc("1Password"),
      match_proc("Bitwarden"),
      match_proc("KeePassXC"),
      match_proc("Proton Pass"),
      // Compact utilities, archivers, screenshot & hardware monitors.
      match_proc("7zFM"),
      match_proc("WinRAR"),
      match_proc("TeraCopy"),
      match_proc("ShareX"),
      match_proc("Greenshot"),
      match_proc("ScreenToGif"),
      match_proc("flameshot"),
      match_proc("qView"),
      match_proc("QuickLook"),
      match_proc("HWiNFO64"),
      match_proc("MSIAfterburner"),
      match_proc("RTSS"),
      match_proc("cpuz"),
      match_proc("GPU-Z"),
      match_proc("DiskInfo64"),
      match_proc("rufus"),
      match_proc("WizTree64"),
      // Communication call/popout mini-windows.
      match_proc_title_re("Zoom", "^(Zoom|Settings|Meeting Controls|Select a window)"),
      match_proc_title_re("ms-teams", "^(Meeting compact view|Call in progress)"),
      match_proc_title_re("Discord", "^(Discord Popout|Discord Updater)"),
      match_proc_title_re("slack", "^Huddle"),
      // Gaming launchers & Steam secondary dialogs.
      match_proc_title_re(
        "steamwebhelper",
        "^(Friends List|Steam Settings|Special Offers|Properties -|Add Non-Steam)",
      ),
      match_proc("EpicGamesLauncher"),
      match_proc("Battle.net"),
      match_proc("RiotClientUx"),
      match_proc("EADesktop"),
      match_proc("upc"),
      match_proc("GalaxyClient"),
      // Creative tool popups.
      match_proc_title_re("blender", "^(Blender Preferences|Blender Render)"),
    ];
    float_matches.push(match_proc_class("explorer", "TaskManagerWindow"));

    window_rules.push(WindowRuleConfig {
      commands: vec![InvokeCommand::SetFloating {
        centered: Some(floating_defaults.centered),
        shown_on_top: Some(floating_defaults.shown_on_top),
        x_pos: None,
        y_pos: None,
        width: None,
        height: None,
      }],
      match_window: float_matches,
      on: vec![WindowRuleEvent::Manage],
      run_once: true,
    });

    // ── Built-in Ignore Rules (~60 curated OS shells, bars, overlays &
    // splashes) ─
    let mut ignore_matches = vec![
      // Windows 10/11 Shell, Start Menu, Search, Widgets, IME & Lock Screen.
      match_proc("SearchApp"),
      match_proc("SearchHost"),
      match_proc("ShellExperienceHost"),
      match_proc("StartMenuExperienceHost"),
      match_proc("ScreenClippingHost"),
      match_proc("LockApp"),
      match_proc("TextInputHost"),
      match_proc("Widgets"),
      match_proc("ShellHost"),
      match_proc("CrossDeviceResume"),
      match_proc("UserOOBEBroker"),
      match_proc("CloudExperienceHostBroker"),
      // Status bars, docks, flyouts & desktop widget engines.
      match_proc("zebar"),
      match_proc("yasb"),
      match_proc("komorebi-bar"),
      match_proc("Rainmeter"),
      match_proc("TranslucentTB"),
      match_proc("RoundedTB"),
      match_proc("Windhawk"),
      match_proc("EarTrumpet"),
      match_proc("ModernFlyoutsHost"),
      match_proc("FluentFlyout"),
      match_proc("Monitorian"),
      match_proc("Twinkle Tray"),
      match_proc("TrafficMonitor"),
      match_proc("Nexus"),
      match_proc("Dock_64"),
      match_proc("wallpaper32"),
      match_proc("wallpaper64"),
      match_proc("Lively"),
      // Launchers, clipboard popups & command palettes.
      match_proc("Flow.Launcher"),
      match_proc("Keypirinha"),
      match_proc("Listary"),
      match_proc("ueli"),
      match_proc("Raycast"),
      match_proc("Ditto"),
      match_proc("CopyQ"),
      match_proc("EverythingToolbar"),
      match_proc("AltSnap"),
      WindowMatchConfig {
        // PowerToys auxiliary UI processes (`Peek`, `ColorPicker`,
        // `CropAndLock`, `PowerAccent`, `PowerLauncher`, `CommandPalette`).
        window_process: Some(MatchType::Regex {
          regex: r"^PowerToys\.(Peek|ColorPicker|CropAndLock|PowerAccent|PowerLauncher|CommandPalette)".to_string(),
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
      // Gaming & GPU overlays / capture HUDs.
      match_proc("GameBar"),
      match_proc("NVIDIA Share"),
      match_proc("NVIDIA Overlay"),
      match_proc("NVDisplay.Container"),
      match_proc("Overwolf"),
      match_proc("Medal"),
      match_proc("SteelSeriesGG"),
      match_proc("lghub_agent"),
      // Steam toast popups & Discord/Electron Squirrel updaters.
      match_proc_title_re("steamwebhelper", "^notificationtoasts"),
      match_proc_title_re("Update", "^Discord Updater$"),
      match_proc_title_re("Update", "^Updating "),
      // Microsoft Office splash/helper windows (preserving `#32770` dialogs).
      match_proc_not_class_re("EXCEL", "XLMAIN|#32770"),
      match_proc_not_class_re("WINWORD", "OpusApp|#32770"),
      match_proc_not_class_re("POWERPNT", "PPTFrameClass|#32770"),
      match_proc_not_class_re("OUTLOOK", "rctrl_renwnd32|#32770"),
      match_proc_not_class_re("ONENOTE", "Framework::CFrame|#32770"),
      // IDE, engine & creative splash screens.
      match_proc_title_re("devenv", "^Microsoft Visual Studio$"),
      match_proc_class("Unity", "UnitySplashWindow"),
      match_proc_class("UnrealEditor", "UnrealSplashWindow"),
      match_proc_title_re("Resolve", "^DaVinci Resolve$"),
    ];

    // JetBrains splash screens (borderless `SunAwtWindow` splash before
    // `SunAwtFrame` opens).
    for jb_proc in [
      "idea64",
      "pycharm64",
      "clion64",
      "rider64",
      "rustrover64",
      "goland64",
      "webstorm64",
      "datagrip64",
      "studio64",
    ] {
      ignore_matches.push(match_proc_class(jb_proc, "SunAwtWindow"));
    }

    window_rules.push(WindowRuleConfig {
      commands: vec![InvokeCommand::Ignore],
      match_window: ignore_matches,
      on: vec![WindowRuleEvent::Manage],
      run_once: true,
    });

    window_rules
  }

  fn window_rules_by_event(
    config_value: &ParsedConfig,
    config_dir: Option<&std::path::Path>,
  ) -> HashMap<WindowRuleEvent, Vec<WindowRuleConfig>> {
    let mut window_rules_by_event = HashMap::new();

    // Load external YAML rule packs declared in `include_rules`.
    let (included_rules, _) =
      wm_common::load_included_rules(config_value, config_dir);

    // Combine user-defined window rules, external `include_rules` packs,
    // and the built-in 100+ Windows compatibility ruleset (unless disabled
    // via `general.use_default_window_rules`).
    let default_window_rules =
      if config_value.general.use_default_window_rules {
        Self::default_window_rules(config_value)
      } else {
        Vec::new()
      };
    // Apply built-in defaults first, then external `include_rules` packs,
    // then user-defined `window_rules` last so user rules always win.
    let all_window_rules = default_window_rules
      .iter()
      .chain(included_rules.iter())
      .chain(config_value.window_rules.iter());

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

  /// Keybinding configs that should be active for the current binding
  /// mode, pause state, and Game Mode / input passthrough state.
  ///
  /// When paused, only configs with `InvokeCommand::WmTogglePause` are
  /// returned so unpausing remains possible. When Game Mode / passthrough
  /// is active, only `WmTogglePause` and `WmToggleGameMode` remain active
  /// so all application/game shortcuts pass straight through.
  pub fn active_keybinding_configs(
    &self,
    binding_modes: &[wm_common::BindingModeConfig],
    is_paused: bool,
    is_passthrough: bool,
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
      } else if is_passthrough {
        kb.commands
          .contains(&wm_common::InvokeCommand::WmTogglePause)
          || kb
            .commands
            .contains(&wm_common::InvokeCommand::WmToggleGameMode)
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
    assert_eq!(
      parsed.window_behavior.layout,
      wm_common::TilingLayout::Manual
    );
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
    assert_eq!(
      parsed.animations.easing,
      wm_common::AnimationEasing::Spring
    );
    assert_eq!(
      parsed.window_behavior.layout,
      wm_common::TilingLayout::MasterStack
    );
    assert!(parsed.window_effects.focused_window.border.use_overlay);
    assert_eq!(parsed.window_effects.focused_window.border.width_px, 4);
    assert!(parsed
      .window_effects
      .focused_window
      .border
      .gradient_color
      .is_some());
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
  enabled: true
  duration_ms: 0
window_behavior:
  master_ratio: 1.5
window_effects:
  focused_window:
    border:
      use_overlay: true
      width_px: 0
      glow_intensity: 2.5
workspaces:
  - name: '1'
  - name: '1'
keybindings:
  - commands: ['wm-enable-binding-mode --name missing_mode']
    bindings: ['alt+r']
  - commands: ['wm-exit']
    bindings: ['alt+r']
window_rules:
  - commands: ['ignore']
    match:
      - {}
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
    assert!(warnings.iter().any(|w| w.contains("width_px")));
    assert!(warnings.iter().any(|w| w.contains("glow_intensity")));
    assert!(warnings.iter().any(|w| w.contains("Duplicate keybinding")));
    assert!(warnings.iter().any(|w| w.contains("missing_mode")));
    assert!(warnings.iter().any(|w| w.contains("Empty `match`")));

    // Sample config itself must pass validation with zero warnings.
    let sample: ParsedConfig =
      serde_yaml::from_str(SAMPLE_CONFIG).unwrap();
    let sample_warnings = UserConfig::validate(&sample);
    assert!(
      sample_warnings.is_empty(),
      "Sample config produced validation warnings: {sample_warnings:?}"
    );
  }

  #[test]
  fn built_in_app_rules_match_powertoys_steam_pip_and_office_accurately() {
    let parsed: ParsedConfig = serde_yaml::from_str("{}").unwrap();
    let rules = UserConfig::default_window_rules(&parsed);
    let float_rule = &rules[0];
    let ignore_rule = &rules[1];

    let matches_rule = |rule: &WindowRuleConfig,
                        proc_name: &str,
                        class_name: &str,
                        title: &str| {
      rule.match_window.iter().any(|m| {
        m.window_process
          .as_ref()
          .is_none_or(|mt| mt.is_match(proc_name))
          && m
            .window_class
            .as_ref()
            .is_none_or(|mt| mt.is_match(class_name))
          && m.window_title.as_ref().is_none_or(|mt| mt.is_match(title))
      })
    };

    // PowerToys auxiliary processes are ignored.
    assert!(matches_rule(
      ignore_rule,
      "PowerToys.Peek.UI",
      "WinUIDesktopWin32WindowClass",
      "photo.png - Peek"
    ));
    assert!(matches_rule(
      ignore_rule,
      "PowerToys.ColorPickerUI",
      "HwndWrapper",
      "Color Picker"
    ));

    // Steam numbered notification toasts are ignored.
    assert!(matches_rule(
      ignore_rule,
      "steamwebhelper",
      "SDL_app",
      "notificationtoasts_3_desktop"
    ));

    // True PiP popup floats (is NOT ignored), while normal Chrome tabs
    // mentioning "Picture-in-Picture" are neither ignored nor floated.
    assert!(matches_rule(
      float_rule,
      "chrome",
      "Chrome_WidgetWin_1",
      "Picture-in-Picture"
    ));
    assert!(!matches_rule(
      ignore_rule,
      "chrome",
      "Chrome_WidgetWin_1",
      "Picture-in-Picture"
    ));
    assert!(!matches_rule(
      float_rule,
      "chrome",
      "Chrome_WidgetWin_1",
      "MDN Picture-in-Picture API - Google Chrome"
    ));
    assert!(!matches_rule(
      ignore_rule,
      "chrome",
      "Chrome_WidgetWin_1",
      "MDN Picture-in-Picture API - Google Chrome"
    ));

    // Excel `#32770` Save dialog floats and is NOT ignored.
    assert!(matches_rule(float_rule, "EXCEL", "#32770", "Save As"));
    assert!(!matches_rule(ignore_rule, "EXCEL", "#32770", "Save As"));

    // v3.14 expanded ruleset: 100+ curated compatibility matches covering
    // JetBrains dialogs/splashes, password managers, launchers, and
    // overlays.
    let total_matches: usize =
      rules.iter().map(|r| r.match_window.len()).sum();
    assert!(
      total_matches >= 100,
      "Expected 100+ built-in app rules, found {total_matches}"
    );
    assert!(matches_rule(
      float_rule,
      "rustrover64",
      "SunAwtDialog",
      "Settings"
    ));
    assert!(matches_rule(
      ignore_rule,
      "rustrover64",
      "SunAwtWindow",
      "splash"
    ));
    assert!(matches_rule(
      float_rule,
      "1Password",
      "Chrome_WidgetWin_1",
      "1Password"
    ));
    assert!(matches_rule(
      ignore_rule,
      "Flow.Launcher",
      "HwndWrapper",
      "Flow.Launcher"
    ));
    assert!(matches_rule(
      ignore_rule,
      "NVIDIA Overlay",
      "CEF-OSC-WIDGET",
      "NVIDIA"
    ));
  }
}

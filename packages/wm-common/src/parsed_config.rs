use std::{
  collections::HashMap,
  sync::{OnceLock, RwLock},
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use wm_platform::{
  BackdropStyle, Color, CornerStyle, Key, Keybinding, LengthValue,
  OpacityValue, RectDelta,
};

use crate::{app_command::InvokeCommand, TilingDirection};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct ParsedConfig {
  pub animations: AnimationsConfig,
  pub binding_modes: Vec<BindingModeConfig>,
  pub gaps: GapsConfig,
  pub general: GeneralConfig,
  /// Optional paths to external YAML window-rule packs (relative to
  /// `config.yaml`, `~/...`, or absolute). Each file may contain either a
  /// YAML sequence of window rules or a mapping with a `window_rules`
  /// key.
  pub include_rules: Vec<String>,
  pub keybindings: Vec<KeybindingConfig>,
  pub scratchpads: Vec<ScratchpadConfig>,
  pub window_behavior: WindowBehaviorConfig,
  pub window_effects: WindowEffectsConfig,
  pub window_rules: Vec<WindowRuleConfig>,
  pub workspaces: Vec<WorkspaceConfig>,
}

/// Smooth window tiling animation configuration.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct AnimationsConfig {
  /// Whether to smoothly animate tiled window geometry changes.
  pub enabled: bool,

  /// Animation duration in milliseconds.
  pub duration_ms: u32,

  /// Easing curve applied to geometry interpolation.
  pub easing: AnimationEasing,

  /// Maximum target frames per second for animation pacing.
  pub max_fps: u32,
}

impl Default for AnimationsConfig {
  fn default() -> Self {
    Self {
      enabled: false,
      duration_ms: 140,
      easing: AnimationEasing::EaseOutCubic,
      max_fps: 0,
    }
  }
}

/// Interpolation easing curve for smooth tiling animations.
#[derive(
  Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum AnimationEasing {
  Linear,
  #[default]
  EaseOutCubic,
  EaseOutExpo,
  Spring,
}

/// Named dropdown scratchpad window definition.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct ScratchpadConfig {
  /// Unique name referenced by `toggle-scratchpad` /
  /// `move-to-scratchpad`.
  pub name: String,

  /// Optional match criteria to claim an existing managed window.
  #[serde(rename = "match", alias = "match_window", default)]
  pub match_window: Vec<WindowMatchConfig>,

  /// Optional shell command to launch if no matching window is open.
  #[serde(default)]
  pub command: Option<String>,

  /// Optional floating width when shown (e.g. `'70%'` or `'1000px'`).
  #[serde(default)]
  pub width: Option<LengthValue>,

  /// Optional floating height when shown (e.g. `'60%'` or `'650px'`).
  #[serde(default)]
  pub height: Option<LengthValue>,

  /// Whether to center the scratchpad on the active workspace when shown.
  #[serde(default = "default_bool::<true>")]
  pub centered: bool,

  /// Whether to show the scratchpad always on top while active.
  #[serde(default = "default_bool::<true>")]
  pub shown_on_top: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct BindingModeConfig {
  /// Name of the binding mode.
  pub name: String,

  /// Display name of the binding mode.
  #[serde(default)]
  pub display_name: Option<String>,

  /// Optional border color override applied to the focused window while
  /// this binding mode is active (Windows 11).
  #[serde(default)]
  pub border_color: Option<Color>,

  /// Keybindings that will be active when the binding mode is active.
  #[serde(default)]
  pub keybindings: Vec<KeybindingConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct GapsConfig {
  /// Whether to scale the gaps with the DPI of the monitor.
  pub scale_with_dpi: bool,

  /// Gap between adjacent windows.
  pub inner_gap: LengthValue,

  /// Gap between windows and the screen edge.
  pub outer_gap: RectDelta,

  /// Gap between window and the screen edge if there is only one window
  /// in the workspace
  pub single_window_outer_gap: Option<RectDelta>,
}

impl Default for GapsConfig {
  fn default() -> Self {
    GapsConfig {
      scale_with_dpi: true,
      inner_gap: LengthValue::from_px(0),
      outer_gap: RectDelta::new(
        LengthValue::from_px(0),
        LengthValue::from_px(0),
        LengthValue::from_px(0),
        LengthValue::from_px(0),
      ),
      single_window_outer_gap: None,
    }
  }
}

/// Partial per-workspace override for `GapsConfig`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct GapsConfigOverride {
  pub scale_with_dpi: Option<bool>,
  pub inner_gap: Option<LengthValue>,
  pub outer_gap: Option<RectDelta>,
  pub single_window_outer_gap: Option<RectDelta>,
}

impl GapsConfigOverride {
  /// Resolves this override on top of a base `GapsConfig`.
  #[must_use]
  pub fn resolve(&self, base: &GapsConfig) -> GapsConfig {
    GapsConfig {
      scale_with_dpi: self.scale_with_dpi.unwrap_or(base.scale_with_dpi),
      inner_gap: self
        .inner_gap
        .clone()
        .unwrap_or_else(|| base.inner_gap.clone()),
      outer_gap: self
        .outer_gap
        .clone()
        .unwrap_or_else(|| base.outer_gap.clone()),
      single_window_outer_gap: self
        .single_window_outer_gap
        .clone()
        .or_else(|| base.single_window_outer_gap.clone()),
    }
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
#[allow(clippy::struct_excessive_bools)]
pub struct GeneralConfig {
  /// Config for automatically moving the cursor.
  pub cursor_jump: CursorJumpConfig,

  /// Whether to automatically focus windows underneath the cursor.
  pub focus_follows_cursor: bool,

  /// Whether to switch back and forth between the previously focused
  /// workspace when focusing the current workspace.
  pub toggle_workspace_on_refocus: bool,

  /// Commands to run when the WM has started (e.g. to run a script or
  /// launch another application).
  pub startup_commands: Vec<InvokeCommand>,

  /// Commands to run just before the WM is shutdown.
  pub shutdown_commands: Vec<InvokeCommand>,

  /// Commands to run after the WM config has reloaded.
  pub config_reload_commands: Vec<InvokeCommand>,

  /// How windows should be hidden when switching workspaces.
  #[serde(deserialize_with = "deserialize_hide_method")]
  pub hide_method: HideMethod,

  /// Affects which windows get shown in the native Windows taskbar.
  pub show_all_in_taskbar: bool,

  /// Suppresses per-window DWM transition animations on managed windows
  /// without modifying the global Windows animation setting.
  pub disable_window_transitions: bool,

  /// Hyprland/Astur-style modifier + mouse drag/resize anywhere on a
  /// window (Windows-only).
  pub mouse_controls: MouseControlsConfig,

  /// Whether to include the built-in Windows application compatibility
  /// ruleset (`PowerToys`, dialogs, `PiP`, Steam/Discord/Office popups,
  /// etc.).
  pub use_default_window_rules: bool,

  /// Whether to automatically hot-reload `config.yaml` when saved on
  /// disk.
  pub auto_reload_config: bool,

  /// Automatic Game Mode and per-application keybinding/input passthrough
  /// (suppresses WM hotkeys, overlays, and mouse hooks for fullscreen
  /// games, RDP, Moonlight/Parsec, or VMs).
  pub game_mode: GameModeConfig,
}

/// Automatic Game Mode and per-application keybinding/input passthrough
/// configuration.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct GameModeConfig {
  /// Whether automatic Game Mode / per-app passthrough is enabled.
  pub enabled: bool,

  /// Automatically engage passthrough when Windows reports an exclusive
  /// fullscreen Direct3D/Vulkan app (`SHQueryUserNotificationState`) or
  /// when a managed window in `Fullscreen` state is focused.
  pub auto_pause_on_fullscreen: bool,

  /// Hide focus/unfocused border overlays and native tab bars while Game
  /// Mode / passthrough is active.
  pub suppress_overlays: bool,

  /// Suppress `focus_follows_cursor` while Game Mode / passthrough is
  /// active.
  pub suppress_focus_follows_cursor: bool,

  /// Suppress modifier+mouse drag/resize (`mouse_controls`) while Game
  /// Mode / passthrough is active.
  pub suppress_mouse_controls: bool,

  /// Case-insensitive process names (with or without `.exe`, e.g.
  /// `["mstsc", "moonlight", "parsec", "vmware"]`) for which WM
  /// keybindings and configured mouse/overlay hooks automatically pass
  /// straight through when focused.
  pub passthrough_processes: Vec<String>,
}

impl Default for GameModeConfig {
  fn default() -> Self {
    Self {
      enabled: false,
      auto_pause_on_fullscreen: true,
      suppress_overlays: true,
      suppress_focus_follows_cursor: true,
      suppress_mouse_controls: true,
      passthrough_processes: Vec::new(),
    }
  }
}

impl GameModeConfig {
  /// Returns `true` if `process_name` matches any configured entry in
  /// `passthrough_processes` (case-insensitive, stripping optional
  /// `.exe`).
  #[must_use]
  pub fn matches_process(&self, process_name: &str) -> bool {
    fn normalize(raw: &str) -> &str {
      let trimmed = raw.trim();
      trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed)
    }
    let target = normalize(process_name);
    if target.is_empty() {
      return false;
    }
    self.passthrough_processes.iter().any(|entry| {
      let candidate = normalize(entry);
      !candidate.is_empty() && candidate.eq_ignore_ascii_case(target)
    })
  }
}

/// Modifier key required for Hyprland/Astur-style anywhere move/resize.
#[derive(
  Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MouseControlModifier {
  #[default]
  Alt,
  Win,
  CtrlAlt,
  AltShift,
}

/// Hyprland/Astur-style modifier + LMB move / RMB resize anywhere on a
/// window.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct MouseControlsConfig {
  /// Whether modifier + LMB/RMB anywhere drag/resize is enabled.
  pub enabled: bool,

  /// Modifier key held while pressing left (move) or right (resize) mouse
  /// button (`alt`, `win`, `ctrl_alt`, or `alt_shift`).
  pub modifier: MouseControlModifier,
}

impl Default for GeneralConfig {
  fn default() -> Self {
    GeneralConfig {
      cursor_jump: CursorJumpConfig::default(),
      focus_follows_cursor: false,
      toggle_workspace_on_refocus: true,
      startup_commands: vec![],
      shutdown_commands: vec![],
      config_reload_commands: vec![],
      hide_method: {
        #[cfg(target_os = "macos")]
        {
          HideMethod::PlaceInCorner
        }
        #[cfg(not(target_os = "macos"))]
        {
          HideMethod::Cloak
        }
      },
      show_all_in_taskbar: false,
      disable_window_transitions: false,
      mouse_controls: MouseControlsConfig::default(),
      use_default_window_rules: true,
      auto_reload_config: true,
      game_mode: GameModeConfig::default(),
    }
  }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct CursorJumpConfig {
  /// Whether to automatically move the cursor on the specified trigger.
  pub enabled: bool,

  /// Trigger for cursor jump.
  pub trigger: CursorJumpTrigger,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorJumpTrigger {
  #[default]
  MonitorFocus,
  WindowFocus,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HideMethod {
  Hide,
  #[default]
  Cloak,
  PlaceInCorner,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct KeybindingConfig {
  /// Keyboard shortcut to trigger the keybinding.
  #[serde(
    deserialize_with = "deserialize_bindings",
    serialize_with = "serialize_bindings"
  )]
  pub bindings: Vec<Keybinding>,

  /// WM commands to run when the keybinding is triggered.
  pub commands: Vec<InvokeCommand>,
}

/// Automatic tiling layout strategy for a workspace.
#[derive(
  Clone,
  Copy,
  Debug,
  Default,
  Deserialize,
  Eq,
  PartialEq,
  Serialize,
  clap::ValueEnum,
)]
#[clap(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum TilingLayout {
  /// Standard manual split direction (i3-style).
  #[default]
  Manual,

  /// Automatically splits along the focused window's longer dimension
  /// (Hyprland/bspwm dwindle spiral).
  Dwindle,

  /// Keeps slot 0 as the master pane and stacks additional windows in a
  /// perpendicular secondary container.
  MasterStack,

  /// Three-column ultrawide layout: keeps slot 0 centered as the master
  /// pane (`master_ratio`) flanked by balanced left and right stacks when
  /// 3+ windows are open.
  CenteredMaster,

  /// Arranges tiling windows side-by-side in balanced columns (ideal for
  /// ultrawide monitors).
  Columns,

  /// Balanced `NxM` grid layout whose final row expands to fill 100% of
  /// the workspace width (zero dead corner space).
  Grid,

  /// Niri-style horizontal scrolling strip: keeps
  /// `scrolling_column_width` columns visible inside the workspace
  /// viewport, smoothly scrolling the focused column into view while
  /// hiding off-viewport columns so they never bleed onto adjacent
  /// monitors.
  Scrolling,

  /// Stacks all tiling windows in the workspace behind a native glass
  /// tab bar at the top of the workspace while preserving underlying
  /// split proportions intact.
  Tabbed,

  /// Maximizes the focused tiling window to fill 100% of the workspace
  /// area while preserving the underlying split tree intact.
  Monocle,
}

impl TilingLayout {
  /// Returns the next layout in the standard cycle order
  /// (`Manual -> Dwindle -> MasterStack -> CenteredMaster -> Columns ->
  /// Grid -> Scrolling -> Tabbed -> Monocle -> Manual`).
  #[must_use]
  pub const fn next(self) -> Self {
    match self {
      Self::Manual => Self::Dwindle,
      Self::Dwindle => Self::MasterStack,
      Self::MasterStack => Self::CenteredMaster,
      Self::CenteredMaster => Self::Columns,
      Self::Columns => Self::Grid,
      Self::Grid => Self::Scrolling,
      Self::Scrolling => Self::Tabbed,
      Self::Tabbed => Self::Monocle,
      Self::Monocle => Self::Manual,
    }
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct WindowBehaviorConfig {
  /// New windows are created in this state whenever possible.
  pub initial_state: InitialWindowState,

  /// Automatic tiling layout strategy (`manual`, `dwindle`,
  /// `master_stack`, `centered_master`, `columns`, `grid`, `scrolling`,
  /// `tabbed`, or `monocle`).
  pub layout: TilingLayout,

  /// Proportion (`0.1..=0.9`) allocated to the master pane in
  /// `master_stack` and `centered_master` layouts.
  pub master_ratio: f32,

  /// Target column width fraction (`0.2..=1.0`, e.g. `0.5` = 2 columns,
  /// `0.33` = 3 columns) in `scrolling` layout.
  pub scrolling_column_width: f32,

  /// Sets the default options for when a new window is created. This also
  /// changes the defaults for when the state change commands, like
  /// `set_floating`, are used without any flags.
  pub state_defaults: WindowStateDefaultsConfig,
}

impl Default for WindowBehaviorConfig {
  fn default() -> Self {
    Self {
      initial_state: InitialWindowState::default(),
      layout: TilingLayout::Manual,
      master_ratio: 0.55,
      scrolling_column_width: 0.5,
      state_defaults: WindowStateDefaultsConfig::default(),
    }
  }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InitialWindowState {
  #[default]
  Tiling,
  Floating,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct WindowStateDefaultsConfig {
  pub floating: FloatingStateConfig,
  pub fullscreen: FullscreenStateConfig,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct FloatingStateConfig {
  /// Whether to center new floating windows.
  pub centered: bool,

  /// Whether to show floating windows as always on top.
  pub shown_on_top: bool,
}

impl Default for FloatingStateConfig {
  fn default() -> Self {
    FloatingStateConfig {
      centered: true,
      shown_on_top: false,
    }
  }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct FullscreenStateConfig {
  /// Whether to prefer fullscreen windows to be maximized.
  pub maximized: bool,

  /// Whether to show fullscreen windows as always on top.
  pub shown_on_top: bool,
}

impl Default for FullscreenStateConfig {
  fn default() -> Self {
    FullscreenStateConfig {
      maximized: true,
      shown_on_top: false,
    }
  }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct WindowEffectsConfig {
  /// Visual effects to apply to the focused window.
  pub focused_window: WindowEffectConfig,

  /// Visual effects to apply to non-focused windows.
  pub other_windows: WindowEffectConfig,

  /// Interactive translucent drop-zone preview shown while dragging a
  /// tiling window.
  pub drag_preview: DragPreviewConfig,

  /// Native clickable glassmorphic tab bar rendered at the top of
  /// workspaces in `tabbed` layout (Windows-only).
  pub tab_bar: TabBarConfig,
}

/// Visual styling for the native clickable `tabbed` workspace tab bar.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct TabBarConfig {
  /// Whether to display the native tab bar on `tabbed` workspaces.
  pub enabled: bool,

  /// Logical height of the tab bar in pixels (scaled by monitor DPI).
  pub height_px: u32,

  /// Logical gap in pixels between the tab bar and tiled window content.
  pub gap_px: u32,

  /// Corner radius of the tab bar and individual tab pills in pixels.
  pub corner_radius_px: u32,

  /// Background color of the outer tab bar container.
  pub background_color: Color,

  /// Background color of the active tab pill.
  pub active_tab_color: Color,

  /// Background color of inactive tab pills.
  pub inactive_tab_color: Color,

  /// Background color of a hovered inactive tab pill.
  pub hover_tab_color: Color,

  /// Text color of the active tab label.
  pub active_text_color: Color,

  /// Text color of inactive tab labels.
  pub inactive_text_color: Color,

  /// Bottom accent indicator color on the active tab pill.
  pub accent_color: Color,

  /// Font family used to render tab labels (e.g. `"Segoe UI"`).
  pub font_family: String,

  /// Logical font size in pixels (scaled by monitor DPI).
  pub font_size_px: u32,
}

impl Default for TabBarConfig {
  fn default() -> Self {
    Self {
      enabled: true,
      height_px: 30,
      gap_px: 4,
      corner_radius_px: 8,
      background_color: Color {
        r: 24,
        g: 24,
        b: 37,
        a: 224,
      },
      active_tab_color: Color {
        r: 49,
        g: 50,
        b: 68,
        a: 245,
      },
      inactive_tab_color: Color {
        r: 30,
        g: 30,
        b: 46,
        a: 190,
      },
      hover_tab_color: Color {
        r: 69,
        g: 71,
        b: 90,
        a: 225,
      },
      active_text_color: Color {
        r: 205,
        g: 214,
        b: 244,
        a: 255,
      },
      inactive_text_color: Color {
        r: 166,
        g: 173,
        b: 200,
        a: 220,
      },
      accent_color: Color {
        r: 137,
        g: 180,
        b: 250,
        a: 255,
      },
      font_family: "Segoe UI".to_string(),
      font_size_px: 13,
    }
  }
}

/// Visual styling for the interactive drag drop-zone preview overlay.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct DragPreviewConfig {
  /// Whether to render the drop-zone preview overlay during tiling drags.
  pub enabled: bool,

  /// Fill color of the preview zone (alpha channel controls
  /// translucency).
  pub fill_color: Color,

  /// Outline border color of the preview zone.
  pub border_color: Color,

  /// Optional secondary gradient border color for the preview zone.
  pub gradient_color: Option<Color>,

  /// Outline border width in pixels.
  pub border_width: u32,

  /// Corner radius in pixels.
  pub corner_radius: u32,

  /// Soft outer bloom radius in pixels (`0` disables glow).
  pub glow_radius: u32,
}

impl Default for DragPreviewConfig {
  fn default() -> Self {
    Self {
      enabled: true,
      fill_color: Color {
        r: 141,
        g: 188,
        b: 255,
        a: 56,
      },
      border_color: Color {
        r: 141,
        g: 188,
        b: 255,
        a: 220,
      },
      gradient_color: None,
      border_width: 2,
      corner_radius: 10,
      glow_radius: 8,
    }
  }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct WindowEffectConfig {
  /// Config for optionally applying a colored border.
  pub border: BorderEffectConfig,

  /// Config for optionally tinting the window's title bar caption.
  pub caption_color: CaptionColorEffectConfig,

  /// Config for optionally coloring the window's title bar text.
  pub text_color: TextColorEffectConfig,

  /// Config for optionally enforcing dark or light title bars.
  pub dark_mode: DarkModeEffectConfig,

  /// Config for optionally applying a Windows 11 system backdrop material
  /// (e.g. Mica, Acrylic, Tabbed).
  pub backdrop: BackdropEffectConfig,

  /// Config for optionally hiding the title bar.
  pub hide_title_bar: HideTitleBarEffectConfig,

  /// Config for optionally changing the corner style.
  pub corner_style: CornerEffectConfig,

  /// Config for optionally applying transparency.
  pub transparency: TransparencyEffectConfig,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct BorderEffectConfig {
  /// Whether to enable the effect.
  pub enabled: bool,

  /// Color of the window border.
  pub color: Color,

  /// Optional distinct border color for floating windows.
  pub floating_color: Option<Color>,

  /// Optional distinct border color when the workspace is in `monocle`
  /// layout (Komorebi-style state indicator).
  pub monocle_color: Option<Color>,

  /// Optional distinct border color for sticky windows pinned across all
  /// workspaces.
  pub sticky_color: Option<Color>,

  /// Smart borders: hide the border when only a single tiling window is
  /// present on the workspace.
  pub hide_on_single_window: bool,

  /// Render a custom layered overlay border instead of the native 1px
  /// Windows 11 DWM border. Unlocks configurable thickness, corner
  /// radius, gradients, soft outer glow, Windows 10 support, and
  /// borderless app compatibility.
  pub use_overlay: bool,

  /// Border stroke thickness in pixels when `use_overlay` is enabled.
  pub width_px: u32,

  /// Corner radius in pixels when `use_overlay` is enabled.
  pub corner_radius_px: u32,

  /// Pixel offset relative to the window frame (positive expands outward,
  /// negative insets) when `use_overlay` is enabled.
  pub offset_px: i32,

  /// Optional secondary color for a smooth 2-stop (or 3-stop with
  /// `gradient_mid_color`) linear gradient border when `use_overlay` is
  /// enabled.
  pub gradient_color: Option<Color>,

  /// Optional middle color stop for a rich 3-stop aurora/prismatic
  /// gradient (`color -> gradient_mid_color -> gradient_color`) when
  /// `use_overlay` and `gradient_color` are set.
  pub gradient_mid_color: Option<Color>,

  /// Gradient angle in degrees when `gradient_color` is set.
  pub gradient_angle_deg: f32,

  /// Optional continuous gradient rotation speed in degrees per second
  /// (`0.0` disables rotation; e.g. `45.0` rotates smoothly every 8 s).
  pub gradient_rotation_speed_deg_per_sec: f32,

  /// Optional Hyprland-style soft outer glow radius in pixels around the
  /// border ring when `use_overlay` is enabled (`0` disables glow).
  pub glow_radius_px: u32,

  /// Peak opacity multiplier (`0.0..=1.0`) for the soft outer glow halo.
  pub glow_intensity: f32,

  /// Optional gentle sinusoidal glow breathing frequency in Hz (`0.0`
  /// disables pulsing; e.g. `0.35` breathes smoothly every ~2.8 s).
  pub glow_pulse_speed_hz: f32,

  /// When `use_overlay` is enabled, track each window's real OS DWM frame
  /// (`DWMWA_EXTENDED_FRAME_BOUNDS`) so apps with minimum-size
  /// constraints or custom DPI scaling always get pixel-accurate borders.
  pub track_native_frame: bool,
}

impl Default for BorderEffectConfig {
  fn default() -> Self {
    BorderEffectConfig {
      enabled: false,
      color: Color {
        r: 140,
        g: 190,
        b: 255,
        a: 255,
      },
      floating_color: None,
      monocle_color: None,
      sticky_color: None,
      hide_on_single_window: false,
      use_overlay: false,
      width_px: 3,
      corner_radius_px: 10,
      offset_px: 0,
      gradient_color: None,
      gradient_mid_color: None,
      gradient_angle_deg: 45.0,
      gradient_rotation_speed_deg_per_sec: 0.0,
      glow_radius_px: 0,
      glow_intensity: 0.45,
      glow_pulse_speed_hz: 0.0,
      track_native_frame: true,
    }
  }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct CaptionColorEffectConfig {
  /// Whether to enable the effect.
  pub enabled: bool,

  /// Color of the window title bar caption.
  pub color: Color,
}

impl Default for CaptionColorEffectConfig {
  fn default() -> Self {
    CaptionColorEffectConfig {
      enabled: false,
      color: Color {
        r: 30,
        g: 30,
        b: 46,
        a: 255,
      },
    }
  }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct TextColorEffectConfig {
  /// Whether to enable the effect.
  pub enabled: bool,

  /// Color of the window title bar text.
  pub color: Color,
}

impl Default for TextColorEffectConfig {
  fn default() -> Self {
    TextColorEffectConfig {
      enabled: false,
      color: Color {
        r: 205,
        g: 214,
        b: 244,
        a: 255,
      },
    }
  }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct DarkModeEffectConfig {
  /// Whether to enable the effect.
  pub enabled: bool,

  /// Whether to use dark mode (`true`) or light mode (`false`).
  pub dark: bool,
}

impl Default for DarkModeEffectConfig {
  fn default() -> Self {
    DarkModeEffectConfig {
      enabled: false,
      dark: true,
    }
  }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct BackdropEffectConfig {
  /// Whether to enable the effect.
  pub enabled: bool,

  /// System backdrop material style (`auto`, `none`, `mica`, `acrylic`,
  /// `tabbed`).
  pub style: BackdropStyle,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct HideTitleBarEffectConfig {
  /// Whether to enable the effect.
  pub enabled: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct CornerEffectConfig {
  /// Whether to enable the effect.
  pub enabled: bool,

  /// Style of the window corners.
  pub style: CornerStyle,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct TransparencyEffectConfig {
  /// Whether to enable the effect.
  pub enabled: bool,

  /// The opacity to apply.
  pub opacity: OpacityValue,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct WindowRuleConfig {
  pub commands: Vec<InvokeCommand>,

  #[serde(rename = "match")]
  pub match_window: Vec<WindowMatchConfig>,

  #[serde(default = "default_window_rule_on")]
  pub on: Vec<WindowRuleEvent>,

  #[serde(default = "default_bool::<true>")]
  pub run_once: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all(serialize = "camelCase"))]
pub struct WindowMatchConfig {
  pub window_process: Option<MatchType>,
  pub window_class: Option<MatchType>,
  pub window_title: Option<MatchType>,
}

/// Due to limitations in `serde_yaml`, we need to use an untagged enum
/// instead of a regular enum for serialization. Using a regular enum
/// causes issues with flow-style objects in YAML.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum MatchType {
  Equals { equals: String },
  Includes { includes: String },
  Regex { regex: String },
  NotEquals { not_equals: String },
  NotRegex { not_regex: String },
}

impl MatchType {
  /// Validates any regex pattern in this `MatchType`, returning an error
  /// message if the regex fails to compile.
  pub fn validate_regex(&self) -> Result<(), String> {
    match self {
      MatchType::Regex { regex }
      | MatchType::NotRegex { not_regex: regex } => {
        Regex::new(regex).map(|_| ()).map_err(|err| err.to_string())
      }
      MatchType::Equals { .. }
      | MatchType::Includes { .. }
      | MatchType::NotEquals { .. } => Ok(()),
    }
  }

  /// Whether the given value is a match for the match type.
  ///
  /// Compiled regular expressions are cached in-memory so frequent window
  /// events (e.g. title changes) avoid recompiling patterns on every
  /// check.
  #[must_use]
  pub fn is_match(&self, value: &str) -> bool {
    match self {
      MatchType::Equals { equals } => value == equals,
      MatchType::Includes { includes } => value.contains(includes),
      MatchType::Regex { regex } => {
        Self::with_cached_regex(regex, |re| re.is_match(value))
      }
      MatchType::NotEquals { not_equals } => value != not_equals,
      MatchType::NotRegex { not_regex } => {
        Self::with_cached_regex(not_regex, |re| !re.is_match(value))
      }
    }
  }

  /// Evaluates `predicate` against a cached compiled `Regex`, compiling
  /// and inserting on cache miss. Returns `false` if the pattern is
  /// invalid.
  fn with_cached_regex<F>(pattern: &str, predicate: F) -> bool
  where
    F: FnOnce(&Regex) -> bool,
  {
    const MAX_CACHE_ENTRIES: usize = 1024;
    static REGEX_CACHE: OnceLock<RwLock<HashMap<String, Option<Regex>>>> =
      OnceLock::new();

    let cache = REGEX_CACHE.get_or_init(|| RwLock::new(HashMap::new()));

    // Fast path: read lock hit.
    if let Ok(guard) = cache.read() {
      if let Some(entry) = guard.get(pattern) {
        return entry.as_ref().is_some_and(predicate);
      }
    }

    // Cache miss: compile once outside the write lock.
    let compiled = Regex::new(pattern).ok();
    let matched = compiled.as_ref().is_some_and(predicate);

    if let Ok(mut guard) = cache.write() {
      if guard.len() >= MAX_CACHE_ENTRIES {
        guard.clear();
      }
      guard.insert(pattern.to_string(), compiled);
    }

    matched
  }
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowRuleEvent {
  /// When a window receives native focus.
  Focus,

  /// When a window is initially managed.
  Manage,

  /// When the title of a window changes.
  TitleChange,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all(serialize = "camelCase"))]
pub struct WorkspaceConfig {
  pub name: String,

  #[serde(default)]
  pub display_name: Option<String>,

  #[serde(default)]
  pub bind_to_monitor: Option<u32>,

  #[serde(default = "default_bool::<false>")]
  pub keep_alive: bool,

  /// Optional per-workspace tiling layout override.
  #[serde(default)]
  pub layout: Option<TilingLayout>,

  /// Optional per-workspace master pane ratio override (`master_stack` /
  /// `centered_master`).
  #[serde(default)]
  pub master_ratio: Option<f32>,

  /// Optional per-workspace column width fraction override (`scrolling`).
  #[serde(default)]
  pub scrolling_column_width: Option<f32>,

  /// Optional default tiling direction when activating this workspace.
  #[serde(default)]
  pub default_tiling_direction: Option<TilingDirection>,

  /// Optional per-workspace gaps override.
  #[serde(default)]
  pub gaps: Option<GapsConfigOverride>,
}

/// Helper function for setting a default value for a boolean field.
const fn default_bool<const V: bool>() -> bool {
  V
}

/// Helper function for setting a default value for window rule events.
fn default_window_rule_on() -> Vec<WindowRuleEvent> {
  vec![WindowRuleEvent::Manage, WindowRuleEvent::TitleChange]
}

/// Helper function for serializing a vector of keybindings.
///
/// Returns a vector of strings (e.g. `["cmd+shift+a", "ctrl+shift+b"]`).
fn serialize_bindings<S>(
  bindings: &[Keybinding],
  serializer: S,
) -> Result<S::Ok, S::Error>
where
  S: serde::Serializer,
{
  let binding_strings: Vec<String> = bindings
    .iter()
    .map(|binding| {
      binding
        .keys()
        .iter()
        .map(|key| key.to_string().to_lowercase())
        .collect::<Vec<_>>()
        .join("+")
    })
    .collect();

  binding_strings.serialize(serializer)
}

/// Helper function for deserializing a vector of strings into keybindings.
///
/// Returns a vector of [`Keybinding`].
fn deserialize_bindings<'de, D>(
  deserializer: D,
) -> Result<Vec<Keybinding>, D::Error>
where
  D: serde::de::Deserializer<'de>,
{
  let s: Vec<&str> = serde::de::Deserialize::deserialize(deserializer)?;
  s.iter()
    .map(|keybinding_str| {
      let keys: Vec<Key> = keybinding_str
        .split('+')
        .map(|key| {
          key.trim().parse().or_else(|_| Key::try_from_literal(key))
        })
        .collect::<Result<Vec<Key>, _>>()
        .map_err(serde::de::Error::custom)?;

      Keybinding::new(keys).map_err(serde::de::Error::custom)
    })
    .collect()
}

/// Helper function for deserializing [`HideMethod`].
///
/// On macOS, [`HideMethod::Hide`] and [`HideMethod::Cloak`] are not valid
/// and are automatically converted to [`HideMethod::PlaceInCorner`].
fn deserialize_hide_method<'de, D>(
  deserializer: D,
) -> Result<HideMethod, D::Error>
where
  D: serde::de::Deserializer<'de>,
{
  // LINT: The deserialized value is ignored on macOS, but we still want
  // to produce an error for invalid values.
  #[allow(unused_variables)]
  let method = HideMethod::deserialize(deserializer)?;

  #[cfg(target_os = "macos")]
  {
    Ok(HideMethod::PlaceInCorner)
  }

  #[cfg(not(target_os = "macos"))]
  {
    Ok(method)
  }
}

/// Optional wrapper shape for external YAML rule-pack files that use a
/// top-level `window_rules:` key instead of a bare sequence.
#[derive(Deserialize)]
struct IncludedRulesDocument {
  #[serde(default)]
  window_rules: Vec<WindowRuleConfig>,
}

/// Resolves an `include_rules` path (supporting `~/` home expansion and
/// paths relative to `config_dir`).
#[must_use]
pub fn resolve_include_path(
  raw_path: &str,
  config_dir: Option<&std::path::Path>,
) -> std::path::PathBuf {
  let trimmed = raw_path.trim();
  if let Some(rest) = trimmed
    .strip_prefix("~/")
    .or_else(|| trimmed.strip_prefix(r"~\"))
  {
    if let Some(home_dir) = home::home_dir() {
      return home_dir.join(rest);
    }
  }

  let path = std::path::PathBuf::from(trimmed);
  if path.is_relative() {
    if let Some(dir) = config_dir {
      return dir.join(path);
    }
  }
  path
}

/// Loads all external YAML window-rule packs referenced in
/// `config.include_rules`.
///
/// Returns `(loaded_rules, non_fatal_warnings)` so a missing or malformed
/// external rule pack never prevents the WM from starting.
#[must_use]
pub fn load_included_rules(
  config: &ParsedConfig,
  config_dir: Option<&std::path::Path>,
) -> (Vec<WindowRuleConfig>, Vec<String>) {
  let mut loaded = Vec::new();
  let mut warnings = Vec::new();

  for raw_path in &config.include_rules {
    if raw_path.trim().is_empty() {
      continue;
    }
    let resolved = resolve_include_path(raw_path, config_dir);
    let content = match std::fs::read_to_string(&resolved) {
      Ok(text) => text,
      Err(err) => {
        warnings.push(format!(
          "`include_rules` entry '{raw_path}' ({}) could not be read: {err}",
          resolved.display()
        ));
        continue;
      }
    };

    if let Ok(rules) =
      serde_yaml::from_str::<Vec<WindowRuleConfig>>(&content)
    {
      loaded.extend(rules);
    } else if let Ok(doc) =
      serde_yaml::from_str::<IncludedRulesDocument>(&content)
    {
      loaded.extend(doc.window_rules);
    } else {
      warnings.push(format!(
        "`include_rules` entry '{raw_path}' ({}) is not a valid YAML list of window rules or `window_rules:` mapping.",
        resolved.display()
      ));
    }
  }

  (loaded, warnings)
}

/// Validates parsed configuration semantics and returns actionable warning
/// messages (shared between `glazewm` startup/reload and `glazewm
/// validate-config` / `glazewm doctor`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn validate_parsed_config(
  config: &ParsedConfig,
  config_dir: Option<&std::path::Path>,
) -> Vec<String> {
  let mut warnings = Vec::new();

  if config.workspaces.is_empty() {
    warnings.push("`workspaces` list is empty.".to_string());
  }

  let mut seen_workspaces = std::collections::HashSet::new();
  for ws in &config.workspaces {
    if !seen_workspaces.insert(ws.name.as_str()) {
      warnings.push(format!(
        "Duplicate workspace name '{}' in config.",
        ws.name
      ));
    }
    if let Some(ratio) = ws.master_ratio {
      if !ratio.is_finite() || !(0.1..=0.9).contains(&ratio) {
        warnings.push(format!(
          "Workspace '{}' has `master_ratio` {ratio} outside 0.1..=0.9.",
          ws.name
        ));
      }
    }
    if let Some(width) = ws.scrolling_column_width {
      if !width.is_finite() || !(0.2..=1.0).contains(&width) {
        warnings.push(format!(
          "Workspace '{}' has `scrolling_column_width` {width} outside 0.2..=1.0.",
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

  let global_scroll_w = config.window_behavior.scrolling_column_width;
  if !global_scroll_w.is_finite()
    || !(0.2..=1.0).contains(&global_scroll_w)
  {
    warnings.push(format!(
      "`window_behavior.scrolling_column_width` ({global_scroll_w}) is outside 0.2..=1.0."
    ));
  }

  if config.animations.enabled && config.animations.duration_ms == 0 {
    warnings.push(
      "`animations.enabled` is true while `animations.duration_ms` is 0."
        .to_string(),
    );
  }

  if config.animations.duration_ms > 2000 {
    warnings.push(format!(
      "`animations.duration_ms` ({}) exceeds 2000ms and will be clamped.",
      config.animations.duration_ms
    ));
  }

  let focused_border = &config.window_effects.focused_window.border;
  if focused_border.use_overlay && focused_border.width_px == 0 {
    warnings.push(
      "`window_effects.focused_window.border.width_px` is 0 while `use_overlay` is enabled."
        .to_string(),
    );
  }
  if !focused_border.glow_intensity.is_finite()
    || !(0.0..=1.0).contains(&focused_border.glow_intensity)
  {
    warnings.push(format!(
      "`window_effects.focused_window.border.glow_intensity` ({}) must be finite and within 0.0..=1.0.",
      focused_border.glow_intensity
    ));
  }
  if !focused_border.gradient_angle_deg.is_finite() {
    warnings.push(
      "`window_effects.focused_window.border.gradient_angle_deg` must be finite."
        .to_string(),
    );
  }
  if !focused_border
    .gradient_rotation_speed_deg_per_sec
    .is_finite()
  {
    warnings.push(
      "`window_effects.focused_window.border.gradient_rotation_speed_deg_per_sec` must be finite."
        .to_string(),
    );
  }

  let defined_modes: std::collections::HashSet<&str> = config
    .binding_modes
    .iter()
    .map(|mode| mode.name.as_str())
    .collect();

  validate_keybindings_list(
    "keybindings",
    &config.keybindings,
    &defined_modes,
    &mut warnings,
  );
  for mode in &config.binding_modes {
    validate_keybindings_list(
      &format!("binding_modes['{}']", mode.name),
      &mode.keybindings,
      &defined_modes,
      &mut warnings,
    );
  }

  let mut seen_scratchpads = std::collections::HashSet::new();
  for sp in &config.scratchpads {
    if !seen_scratchpads.insert(sp.name.as_str()) {
      warnings.push(format!(
        "Duplicate scratchpad name '{}' in config.",
        sp.name
      ));
    }
    validate_window_match_list(&sp.match_window, &mut warnings);
  }

  for rule in &config.window_rules {
    validate_window_match_list(&rule.match_window, &mut warnings);
  }

  if config_dir.is_some() && !config.include_rules.is_empty() {
    let (included_rules, include_warnings) =
      load_included_rules(config, config_dir);
    warnings.extend(include_warnings);
    for rule in &included_rules {
      validate_window_match_list(&rule.match_window, &mut warnings);
    }
  }

  warnings
}

fn validate_keybindings_list(
  scope: &str,
  keybindings: &[KeybindingConfig],
  defined_modes: &std::collections::HashSet<&str>,
  warnings: &mut Vec<String>,
) {
  let mut seen_bindings = Vec::new();
  for kb in keybindings {
    for binding in &kb.bindings {
      if seen_bindings.contains(&binding) {
        warnings
          .push(format!("Duplicate keybinding '{binding:?}' in {scope}."));
      } else {
        seen_bindings.push(binding);
      }
    }
    for cmd in &kb.commands {
      if let InvokeCommand::WmEnableBindingMode { name } = cmd {
        if !defined_modes.contains(name.as_str()) {
          warnings.push(format!(
            "Keybinding in {scope} references undefined binding mode '{name}'."
          ));
        }
      }
    }
  }
}

fn validate_window_match_list(
  matches: &[WindowMatchConfig],
  warnings: &mut Vec<String>,
) {
  let check =
    |field: &str, m: &Option<MatchType>, out: &mut Vec<String>| {
      if let Some(match_type) = m {
        if let Err(err) = match_type.validate_regex() {
          out.push(format!("Invalid regex in `{field}`: {err}"));
        }
      }
    };

  for m in matches {
    if m.window_process.is_none()
      && m.window_class.is_none()
      && m.window_title.is_none()
    {
      warnings.push(
        "Empty `match` entry with no `window_process`, `window_class`, or `window_title` will match every window."
          .to_string(),
      );
    }
    check("window_process", &m.window_process, warnings);
    check("window_class", &m.window_class, warnings);
    check("window_title", &m.window_title, warnings);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn match_type_caches_regex_and_handles_invalid_patterns() {
    let re = MatchType::Regex {
      regex: "^[Pp]icture.in.[Pp]icture$".to_string(),
    };
    assert!(re.is_match("Picture-in-Picture"));
    assert!(re.is_match("picture in picture"));
    assert!(!re.is_match("Browser"));

    let not_re = MatchType::NotRegex {
      not_regex: "^XLMAIN$".to_string(),
    };
    assert!(!not_re.is_match("XLMAIN"));
    assert!(not_re.is_match("Dialog"));

    let invalid = MatchType::Regex {
      regex: "[unclosed".to_string(),
    };
    assert!(!invalid.is_match("anything"));
  }

  #[test]
  fn parsed_config_defaults_remain_backwards_compatible() {
    let cfg = ParsedConfig::default();
    assert!(!cfg.general.disable_window_transitions);
    assert!(!cfg.window_effects.focused_window.caption_color.enabled);
    assert!(!cfg.window_effects.focused_window.text_color.enabled);
    assert!(!cfg.window_effects.focused_window.dark_mode.enabled);
    assert!(!cfg.window_effects.focused_window.backdrop.enabled);
    assert_eq!(
      cfg.window_effects.focused_window.backdrop.style,
      BackdropStyle::Auto
    );
    assert!(
      !cfg
        .window_effects
        .focused_window
        .border
        .hide_on_single_window
    );
    assert!(cfg
      .window_effects
      .focused_window
      .border
      .floating_color
      .is_none());
    assert!(!cfg.general.game_mode.enabled);
    assert!(
      (cfg.window_behavior.scrolling_column_width - 0.5).abs() < 1e-6
    );
  }

  #[test]
  fn game_mode_matches_process_case_insensitively_with_optional_exe() {
    let gm = GameModeConfig {
      enabled: true,
      passthrough_processes: vec![
        "mstsc.exe".to_string(),
        "Moonlight".to_string(),
        "  ".to_string(),
      ],
      ..GameModeConfig::default()
    };

    assert!(gm.matches_process("mstsc"));
    assert!(gm.matches_process("MSTSC.EXE"));
    assert!(gm.matches_process("moonlight.exe"));
    assert!(!gm.matches_process("chrome"));
    assert!(!gm.matches_process(""));
  }

  #[test]
  fn tiling_layout_cycle_covers_all_nine_layouts() {
    let mut cur = TilingLayout::Manual;
    let mut visited = Vec::new();
    for _ in 0..9 {
      visited.push(cur);
      cur = cur.next();
    }
    assert_eq!(cur, TilingLayout::Manual);
    assert_eq!(visited.len(), 9);
    assert!(visited.contains(&TilingLayout::CenteredMaster));
    assert!(visited.contains(&TilingLayout::Grid));
    assert!(visited.contains(&TilingLayout::Scrolling));
  }

  #[test]
  fn validate_parsed_config_catches_invalid_scrolling_and_rotation_values()
  {
    let mut cfg = ParsedConfig::default();
    cfg.window_behavior.scrolling_column_width = 0.05;
    cfg
      .window_effects
      .focused_window
      .border
      .gradient_rotation_speed_deg_per_sec = f32::NAN;

    let warnings = validate_parsed_config(&cfg, None);
    assert!(warnings
      .iter()
      .any(|w| w.contains("scrolling_column_width")));
    assert!(warnings
      .iter()
      .any(|w| w.contains("gradient_rotation_speed_deg_per_sec")));
  }

  #[test]
  fn bundled_presets_parse_with_zero_warnings() {
    for (name, yaml) in [
      (
        "aurora-animated",
        include_str!("../../../resources/presets/aurora-animated.yaml"),
      ),
      (
        "hyprland-preset",
        include_str!("../../../resources/presets/hyprland-preset.yaml"),
      ),
      (
        "ultrawide-preset",
        include_str!("../../../resources/presets/ultrawide-preset.yaml"),
      ),
      (
        "minimal-fast-preset",
        include_str!(
          "../../../resources/presets/minimal-fast-preset.yaml"
        ),
      ),
    ] {
      let parsed: ParsedConfig = serde_yaml::from_str(yaml)
        .unwrap_or_else(|err| {
          panic!("preset {name} failed to parse: {err}")
        });
      let warnings = validate_parsed_config(&parsed, None);
      assert!(
        warnings.is_empty(),
        "preset {name} produced validation warnings: {warnings:?}"
      );
    }
  }
}

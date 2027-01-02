<div align="center">

  <br>
  <img src="./resources/assets/logo.svg" width="210" alt="GlazeWM logo" />
  <br>

# GlazeWM Fork (`v3.14`)

**A high-performance, visually modern tiling window manager for Windows (and macOS) — built in Rust.**

9 Built-In Layouts • Stateful Spring Physics • Animated Glow/Gradient Borders • Clickable Native Tab Bar • Hyprland Mouse Controls • Automatic Game Mode • 100+ Built-In App Rules • Zero-Lock Hot-Reload

[Features](#-highlights-over-upstream-glazewm) •
[Installation](#-installation) •
[Layouts](#-built-in-tiling-layouts) •
[Presets & Schema](#-curated-presets--json-schema) •
[CLI & Diagnostics](#-cli--diagnostics) •
[Configuration](#%EF%B8%8F-configuration-highlights)

![Demo video](./resources/assets/demo.webp)

</div>

---

## 🌟 Highlights Over Upstream GlazeWM

- **9 Built-In Tiling Layouts**: `manual`, `dwindle` (BSP spiral), `master_stack`, **`centered_master`** (3-column ultrawide), `columns`, **`grid`** (balanced NxM with full-width final row), **`scrolling`** (Niri-style horizontal strip with multi-monitor cloak protection), **`tabbed`** (native clickable + scroll-wheel glassmorphic Win32 tab bar), and `monocle`.
- **Analytical Framerate-Independent Spring Physics**: Closed-form damped harmonic oscillator across window tiling, focus-border glides, and drag previews — velocity-preserving on mid-flight retargets, 60–360 Hz smooth, and unconditionally stable across UAC/DWM stalls.
- **Custom Multi-Window Overlay Borders & Full Win11 DWM Suite**:
  - Configurable `width_px`, `corner_radius_px`, `offset_px`, 2-stop linear `gradient_color` + **continuous animated gradient rotation** (`gradient_rotation_speed_deg_per_sec`), Hyprland-style soft outer bloom glow (`glow_radius_px`, `glow_intensity`), and pixel-accurate `DWMWA_EXTENDED_FRAME_BOUNDS` frame tracking.
  - State-coded borders (`floating_color`, `monocle_color`, `sticky_color`, binding-mode `border_color`), `hide_on_single_window` smart borders, plus Win11 `backdrop` (`mica`/`acrylic`/`tabbed`), `caption_color`, `text_color`, `dark_mode`, `corner_style`, `hide_title_bar`, and `transparency`.
- **Hyprland-Style Mouse Controls**: Hold `alt` / `win` / `ctrl_alt` / `alt_shift` + **Left-Click** anywhere on a window to drag/swap (with translucent drop-zone previews) or **Right-Click** anywhere to resize from the nearest edge/corner — with a ~5 ns idle fast path and 125 Hz drag throttling safe for 1–8 kHz gaming mice.
- **Automatic Game Mode & Per-App Input Passthrough**: Detects exclusive Direct3D/Vulkan fullscreen games (`SHQueryUserNotificationState`), fullscreen managed windows, and allowlisted processes (`mstsc`, `moonlight`, `parsec`, `vmware`, etc.) — automatically passing through hotkeys, hiding overlays, and suspending mouse hooks until you Alt+Tab away.
- **Dropdown Scratchpads & Sticky Windows**: Named `toggle-scratchpad` / `move-to-scratchpad` windows with auto-launch, plus `toggle-sticky` pinned windows that follow across workspace switches.
- **100+ Built-In Windows App Rules + External `include_rules` Packs**: Out-of-the-box compatibility for Windows 10/11 Shell, PowerToys, JetBrains IDEs, Adobe/Blender, Discord/Slack/Teams/Zoom, 1Password/Bitwarden, Flow Launcher/Everything/ShareX/Rainmeter/Zebar/YASB/Windhawk, Steam/Epic/Battle.net/Riot/NVIDIA overlays, and Browser Picture-in-Picture.
- **Zero-Lock Hot-Reload, Diagnostics & Native Rust Setup Installer**: Debounced atomic-save-safe config watcher, `glazewm validate-config`, `glazewm doctor`, `glazewm inspect-window`, JSON Schema autocomplete, and a single-file Rust Windows installer with optional **Elevated (UIPI) Task Scheduler** launch.

---

## 📦 Installation

### Native Windows Setup Installer (Recommended)
Download `glazewm-v3.14.0-setup.exe` from [Releases](https://github.com/Eagleeyessky/glazewmfork/releases):
- Gracefully exits any running `glazewm.exe` via IPC before upgrading (restoring all hidden windows cleanly).
- Installs `glazewm.exe`, `glazewm-cli.exe` (added to User `PATH` as `glazewm`, preserving `REG_EXPAND_SZ`), `glazewm-watcher.exe`, Start Menu shortcut, and Windows Installed Apps uninstaller.
- **Optional Elevated (Admin/UIPI) Mode**: Pass `--elevated` (or accept the prompt when running Setup as Administrator) to register a battery-safe Task Scheduler logon task so GlazeWM can tile elevated apps (Task Manager, Admin Terminal, installers) without UAC prompts.

```powershell
# Silent install with elevated UIPI Task Scheduler launch:
.\glazewm-v3.14.0-setup.exe --silent --elevated

# Silent uninstall (preserves ~/.glzr/glazewm/config.yaml):
.\glazewm-v3.14.0-setup.exe --silent --uninstall
```

### Build From Source
```powershell
git clone https://github.com/Eagleeyessky/glazewmfork.git
cd glazewmfork
cargo build --release --workspace
```

---

## 🧩 Built-In Tiling Layouts

Cycle with `cycle-layout`, switch directly with `set-layout --layout <name>`, or toggle overlays with `toggle-tabbed` / `toggle-monocle`:

| Layout | Config Value | Best For |
| :--- | :--- | :--- |
| **Manual** | `manual` | Classic i3-style explicit horizontal/vertical splits |
| **Dwindle** | `dwindle` | Hyprland/bspwm automatic golden-ratio spiral splits |
| **Master-Stack** | `master_stack` | Primary pane (`master_ratio`) + perpendicular stack (`promote-master`) |
| **Centered Master** | `centered_master` | Ultrawide 21:9/32:9 — centered master flanked by left & right stacks |
| **Columns** | `columns` | Balanced side-by-side vertical columns |
| **Grid** | `grid` | Balanced NxM grid with full-width final row (zero empty corner) |
| **Scrolling** | `scrolling` | Niri-style horizontal strip (`scrolling_column_width`, auto-cloaks off-viewport columns for zero monitor bleed) |
| **Tabbed** | `tabbed` | Workspace-wide native clickable & scroll-wheel glassmorphic tab bar |
| **Monocle** | `monocle` | Full-workspace focus mode preserving underlying split proportions |

---

## 🎨 Curated Presets & JSON Schema

Ready-to-use presets live in [`resources/presets/`](./resources/presets):
- [`hyprland-preset.yaml`](./resources/presets/hyprland-preset.yaml) — Spring physics, animated gradient + glow borders, Alt+LMB/RMB mouse controls, Dwindle, scratchpad, Auto Game Mode.
- [`ultrawide-preset.yaml`](./resources/presets/ultrawide-preset.yaml) — `centered_master`, `scrolling`, `grid`, and `tabbed` workspace presets with smart borders.
- [`minimal-fast-preset.yaml`](./resources/presets/minimal-fast-preset.yaml) — Zero-animation, crisp native DWM border setup for maximum snappiness.

Enable full autocomplete & hover docs in VS Code / JetBrains by adding this line to the top of your `config.yaml`:
```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/Eagleeyessky/glazewmfork/main/resources/schema/glazewm.schema.json
```

---

## 🛠️ CLI & Diagnostics

```powershell
# Validate config.yaml syntax, include_rules packs, regexes & semantics offline:
glazewm validate-config

# Run full local diagnostics (config, live IPC, monitor/window counts, UIPI privilege level):
glazewm doctor

# Inspect the currently focused window & print ready-to-paste YAML float/ignore/passthrough rules:
glazewm inspect-window

# Runtime layout & Game Mode commands:
glazewm command set-layout --layout scrolling
glazewm command set-layout --layout centered_master
glazewm command toggle-tabbed
glazewm command wm-toggle-game-mode
```

---

## ⚙️ Configuration Highlights

```yaml
general:
  auto_reload_config: true
  use_default_window_rules: true   # 100+ built-in Windows compatibility rules
  mouse_controls:
    enabled: true
    modifier: 'alt'                # alt | win | ctrl_alt | alt_shift
  game_mode:
    enabled: true
    auto_pause_on_fullscreen: true # SHQueryUserNotificationState + fullscreen windows
    suppress_overlays: true
    suppress_focus_follows_cursor: true
    suppress_mouse_controls: true
    passthrough_processes: ['mstsc', 'moonlight', 'parsecd', 'vmware']

animations:
  enabled: true
  duration_ms: 160
  easing: 'spring'                 # linear | ease_out_cubic | ease_out_expo | spring

window_behavior:
  layout: 'centered_master'        # manual | dwindle | master_stack | centered_master | columns | grid | scrolling | tabbed | monocle
  master_ratio: 0.55
  scrolling_column_width: 0.50

include_rules:
  - './my-custom-rules.yaml'       # External YAML rule packs

window_effects:
  focused_window:
    border:
      enabled: true
      use_overlay: true
      color: '#89b4fa'
      gradient_color: '#cba6f7'
      gradient_angle_deg: 45
      gradient_rotation_speed_deg_per_sec: 45
      glow_radius_px: 10
      glow_intensity: 0.45
      track_native_frame: true
```

---

## 📄 License

Licensed under [GPL-3.0](./LICENSE.md). Based on [glzr-io/glazewm](https://github.com/glzr-io/glazewm).

use std::{
  collections::{HashMap, HashSet},
  sync::{
    atomic::{AtomicU32, Ordering},
    Arc,
  },
  time::Instant,
};

use anyhow::Context;
use tokio::sync::mpsc::{self};
use tracing::warn;
use uuid::Uuid;
use wm_common::{
  BindingModeConfig, HideCorner, SubscribableEvent, WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::{
  BackdropStyle, CornerStyle, NativeWindowWindowsExt, OpacityValue,
};
use wm_platform::{
  Direction, Dispatcher, Display, NativeWindow, OverlayWindow, Point,
  Rect, WindowId,
};

use crate::{
  commands::{
    container::{enforce_master_ratio, set_focused_descendant},
    general::platform_sync,
    monitor::{add_monitor, move_bounded_workspaces_to_new_monitor},
    window::{manage_window, unmanage_window},
    workspace::reorganize_as_master_stack,
  },
  models::{
    Container, Monitor, NativeMonitorProperties, RootContainer,
    WindowContainer, Workspace, WorkspaceTarget,
  },
  pending_sync::PendingSync,
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
  user_config::UserConfig,
};

/// Target edge or corner for modifier + mouse interactive resizing.
#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResizeEdge {
  Left,
  Right,
  Top,
  TopLeft,
  TopRight,
  Bottom,
  BottomLeft,
  BottomRight,
}

/// Active modifier + mouse interactive window control mode.
#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseControlMode {
  Move,
  Resize(ResizeEdge),
}

/// Active modifier + mouse drag or resize session initiated by
/// `MouseControlsHook`.
#[cfg(target_os = "windows")]
#[derive(Clone, Debug)]
pub struct ActiveMouseControl {
  pub window_id: Uuid,
  pub mode: MouseControlMode,
  pub start_cursor: Point,
  pub start_frame: Rect,
  pub total_border_delta: wm_platform::RectDelta,
}

/// Per-window visual effect overrides set via explicit commands
/// (`set-title-bar-visibility`, `set-transparency`), persisted across
/// focus changes until the window is unmanaged, ignored, or config is
/// reloaded.
#[derive(Clone, Debug, Default)]
pub struct WindowEffectOverrides {
  #[cfg(target_os = "windows")]
  pub title_bar_visible: Option<bool>,
  #[cfg(target_os = "windows")]
  pub transparency: Option<OpacityValue>,
}

#[allow(clippy::struct_excessive_bools)]
#[cfg_attr(
  not(target_os = "windows"),
  allow(clippy::zero_sized_map_values)
)]
pub struct WmState {
  /// Root node of the container tree. Monitors are the children of the
  /// root node, followed by workspaces, then split containers/windows.
  pub root_container: RootContainer,

  pub dispatcher: Dispatcher,

  pub pending_sync: PendingSync,

  /// Click-through layered overlay used for custom focus borders (Win10 +
  /// Win11, configurable width/radius/offset/gradient).
  pub border_overlay: OverlayWindow,

  /// Pooled click-through layered overlays (with per-overlay epoch
  /// tokens) for non-focused window borders when
  /// `other_windows.border.use_overlay` is enabled.
  pub unfocused_border_overlays:
    HashMap<WindowId, (OverlayWindow, Arc<std::sync::atomic::AtomicU64>)>,

  /// Native clickable glass tab bar overlays indexed by workspace ID for
  /// workspaces in `Tabbed` layout.
  pub tab_bar_overlays: HashMap<Uuid, wm_platform::TabBarOverlay>,

  /// Click-through topmost layered overlay used to preview tiling drop
  /// zones during interactive window drags.
  pub drag_preview_overlay: OverlayWindow,

  /// Last committed screen rect per native window handle, used as the
  /// starting frame for smooth tiling animations.
  pub last_rendered_rects: HashMap<WindowId, Rect>,

  /// Per-window drift guard `(expected_frame, last_observed_frame,
  /// window_start, attempts)` used to snap self-moving tiling windows
  /// (e.g. Electron/Explorer restoring saved geometry after launch) back
  /// into their tile without fighting `WM_GETMINMAXINFO` minimum sizes.
  pub retile_drift_guard: HashMap<WindowId, (Rect, Rect, Instant, u8)>,

  /// Named dropdown scratchpad bindings (`scratchpad_name ->
  /// container_id`).
  pub scratchpads: HashMap<String, Uuid>,

  /// Container IDs of scratchpad windows that are currently hidden.
  pub hidden_scratchpads: HashSet<Uuid>,

  /// Container IDs of sticky windows pinned across workspace switches on
  /// their monitor.
  pub sticky_windows: HashSet<Uuid>,

  /// Container IDs of windows created while paused whose `Manage` window
  /// rules were deferred until unpause.
  pub pending_manage_rule_windows: HashSet<Uuid>,

  /// Active modifier + mouse drag/resize session (Windows-only).
  #[cfg(target_os = "windows")]
  pub active_mouse_control: Option<ActiveMouseControl>,

  /// Per-window visual effect overrides preserved across focus changes.
  pub window_effect_overrides: HashMap<WindowId, WindowEffectOverrides>,

  /// Native window handles that have already received their initial full
  /// pass of uniform window effects (`corner_style`, `backdrop`,
  /// `dark_mode`, `disable_window_transitions`, etc.).
  pub initialized_effect_windows: HashSet<WindowId>,

  /// Native window handles whose title bar was hidden by `GlazeWM`, so it
  /// can be restored cleanly on `ignore` or WM shutdown without adding
  /// title bars to natively borderless apps.
  pub title_bar_hidden_windows: HashSet<WindowId>,

  /// Tracks whether the previous effects pass applied a binding-mode
  /// border color override, ensuring it is cleanly cleared when leaving
  /// the mode even if base borders are disabled.
  pub had_binding_mode_border: bool,

  /// Name of the most recently focused workspace.
  ///
  /// Used for the `general.toggle_workspace_on_refocus` option on
  /// workspace focus.
  pub recent_workspace_name: Option<String>,

  /// The previously focused window that had focus effects applied.
  ///
  /// Used to efficiently update window effects by only removing focus
  /// effects from the previous window rather than all windows when focus
  /// changes.
  pub prev_effects_window: Option<WindowContainer>,

  /// Time since a previously focused window was unmanaged or minimized.
  ///
  /// Used to decide whether to override incoming focus events.
  pub unmanaged_or_minimized_timestamp: Option<Instant>,

  /// Configs of currently enabled binding modes.
  pub binding_modes: Vec<BindingModeConfig>,

  /// Windows that the WM should ignore. Windows can be added via the
  /// `ignore` command.
  pub ignored_windows: Vec<NativeWindow>,

  /// Whether the WM is paused.
  pub is_paused: bool,

  /// Whether manual Game Mode / keybinding passthrough has been toggled
  /// on via `wm-toggle-game-mode`.
  pub is_game_mode_manual: bool,

  /// Whether Game Mode / per-app keybinding passthrough is currently
  /// active (either manually toggled or auto-engaged by a fullscreen game
  /// / allowlisted passthrough process).
  pub is_passthrough_active: bool,

  /// Whether the OS focused window is the same as the WM focused window.
  pub is_focus_synced: bool,

  /// Whether the WM is currently evaluating `Manage` window rules for a
  /// newly discovered window (suppresses OS focus stealing if a rule
  /// immediately ignores the popup/launcher).
  pub is_managing_window: bool,

  /// Whether the initial state has been populated.
  has_initialized: bool,

  /// Sender for emitting WM-related events.
  event_tx: mpsc::UnboundedSender<WmEvent>,

  /// Shared bitmask of `SubscribableEvent` types with active IPC
  /// subscribers (enables zero-cost lazy DTO skipping when unsubscribed).
  subscribed_event_mask: Option<Arc<AtomicU32>>,

  /// Sender for gracefully shutting down the WM.
  exit_tx: mpsc::UnboundedSender<()>,
}

impl WmState {
  #[cfg_attr(
    not(target_os = "windows"),
    allow(clippy::zero_sized_map_values)
  )]
  pub fn new(
    dispatcher: Dispatcher,
    event_tx: mpsc::UnboundedSender<WmEvent>,
    exit_tx: mpsc::UnboundedSender<()>,
  ) -> Self {
    let border_overlay = OverlayWindow::new(false, dispatcher.clone());
    // Non-topmost so `OverlayZOrder::Below(dragged_window)` places the
    // drop-zone preview cleanly underneath the window being dragged.
    let drag_preview_overlay =
      OverlayWindow::new(false, dispatcher.clone());

    Self {
      root_container: RootContainer::new(),
      dispatcher,
      pending_sync: PendingSync::default(),
      border_overlay,
      unfocused_border_overlays: HashMap::new(),
      tab_bar_overlays: HashMap::new(),
      drag_preview_overlay,
      last_rendered_rects: HashMap::new(),
      retile_drift_guard: HashMap::new(),
      scratchpads: HashMap::new(),
      hidden_scratchpads: HashSet::new(),
      sticky_windows: HashSet::new(),
      pending_manage_rule_windows: HashSet::new(),
      #[cfg(target_os = "windows")]
      active_mouse_control: None,
      window_effect_overrides: HashMap::new(),
      initialized_effect_windows: HashSet::new(),
      title_bar_hidden_windows: HashSet::new(),
      had_binding_mode_border: false,
      prev_effects_window: None,
      recent_workspace_name: None,
      unmanaged_or_minimized_timestamp: None,
      binding_modes: Vec::new(),
      ignored_windows: Vec::new(),
      is_paused: false,
      is_game_mode_manual: false,
      is_passthrough_active: false,
      is_focus_synced: false,
      is_managing_window: false,
      has_initialized: false,
      event_tx,
      subscribed_event_mask: None,
      exit_tx,
    }
  }

  /// Attaches the live IPC subscribed-event bitmask so high-frequency
  /// events skip recursive `to_dto()` serialization when unsubscribed.
  pub fn set_subscribed_event_mask(&mut self, mask: Arc<AtomicU32>) {
    self.subscribed_event_mask = Some(mask);
  }

  /// Populates the initial WM state by creating containers for all
  /// existing windows and monitors.
  pub fn populate(
    &mut self,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    // Get the originally focused window when the WM was started.
    let focused_window = self.dispatcher.focused_window().ok();

    // Create a monitor, and consequently a workspace, for each detected
    // native monitor.
    for native_display in self.dispatcher.sorted_displays()? {
      if let Ok(native_properties) =
        NativeMonitorProperties::try_from(&native_display)
      {
        let monitor =
          add_monitor(native_display, native_properties, self)?;
        move_bounded_workspaces_to_new_monitor(&monitor, self, config)?;
      }
    }

    // Manage windows in reverse z-order (bottom to top). This helps to
    // preserve the original stacking order.
    for native_window in
      self.dispatcher.visible_windows()?.into_iter().rev()
    {
      let nearest_workspace = self
        .nearest_monitor(&native_window)
        .and_then(|m| m.displayed_workspace());

      if let Some(workspace) = nearest_workspace {
        manage_window(
          native_window,
          Some(workspace.into()),
          self,
          config,
        )?;
      }
    }

    let container_to_focus = focused_window
      .and_then(|focused_window| {
        self.window_from_native(&focused_window).map(Into::into)
      })
      .or_else(|| self.windows().pop().map(Into::into))
      .or_else(|| self.workspaces().pop().map(Into::into))
      .context("Failed to get container to focus.")?;

    set_focused_descendant(&container_to_focus, None);
    self.is_focus_synced = true;

    self
      .pending_sync
      .queue_focus_change()
      .queue_all_effects_update();

    for workspace in self.workspaces() {
      workspace.set_default_layout(config.value.window_behavior.layout);
      workspace.set_default_master_ratio(
        config.value.window_behavior.master_ratio,
      );
      let layout =
        workspace.effective_layout(config.value.window_behavior.layout);

      if layout == wm_common::TilingLayout::MasterStack {
        workspace
          .set_tiling_direction(workspace.preferred_master_direction());
        let _ = reorganize_as_master_stack(&workspace, config);
        enforce_master_ratio(&workspace, config);
      } else if layout == wm_common::TilingLayout::Columns {
        workspace
          .set_tiling_direction(wm_common::TilingDirection::Horizontal);
      }

      self
        .pending_sync
        .queue_container_to_redraw(workspace.clone())
        .queue_workspace_to_reorder(workspace);
    }

    platform_sync(self, config)?;
    self.has_initialized = true;

    Ok(())
  }

  pub fn monitors(&self) -> Vec<Monitor> {
    self.root_container.monitors()
  }

  pub fn workspaces(&self) -> Vec<Workspace> {
    self
      .monitors()
      .iter()
      .flat_map(Monitor::workspaces)
      .collect()
  }

  /// Gets workspaces sorted by their position in the user config.
  pub fn sorted_workspaces(&self, config: &UserConfig) -> Vec<Workspace> {
    let mut workspaces = self.workspaces();
    config.sort_workspaces(&mut workspaces);
    workspaces
  }

  pub fn windows(&self) -> Vec<WindowContainer> {
    self
      .root_container
      .descendants()
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the monitor that encompasses the largest portion of a given
  /// window.
  ///
  /// Defaults to the first monitor if the nearest monitor is invalid.
  pub fn nearest_monitor(
    &self,
    native_window: &NativeWindow,
  ) -> Option<Monitor> {
    self
      .monitor_from_native(
        &self.dispatcher.nearest_display(native_window).ok()?,
      )
      .or(self.monitors().first().cloned())
  }

  /// Gets monitor that corresponds to the given `Display`.
  pub fn monitor_from_native(
    &self,
    native_display: &Display,
  ) -> Option<Monitor> {
    self
      .monitors()
      .into_iter()
      .find(|monitor| monitor.native() == *native_display)
  }

  /// Gets the closest monitor in a given direction.
  ///
  /// Uses i3wm's algorithm for finding best guess.
  pub fn monitor_in_direction(
    &self,
    origin_monitor: &Monitor,
    direction: &Direction,
  ) -> anyhow::Result<Option<Monitor>> {
    let origin_rect = origin_monitor.native_properties().bounds;

    // Create a tuple of monitors and their rect.
    let monitors_with_rect = self
      .monitors()
      .into_iter()
      .map(|monitor| {
        let rect = monitor.native_properties().bounds;
        anyhow::Ok((monitor, rect))
      })
      .try_collect::<Vec<_>>()?;

    let closest_monitor = monitors_with_rect
      .into_iter()
      .filter(|(_, rect)| match direction {
        Direction::Right => {
          rect.x() > origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Left => {
          rect.x() < origin_rect.x() && rect.y_overlap(&origin_rect) > 0
        }
        Direction::Down => {
          rect.y() > origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
        Direction::Up => {
          rect.y() < origin_rect.y() && rect.x_overlap(&origin_rect) > 0
        }
      })
      .min_by(|(_, rect_a), (_, rect_b)| match direction {
        Direction::Right => rect_a.x().cmp(&rect_b.x()),
        Direction::Left => rect_b.x().cmp(&rect_a.x()),
        Direction::Down => rect_a.y().cmp(&rect_b.y()),
        Direction::Up => rect_b.y().cmp(&rect_a.y()),
      })
      .map(|(monitor, _)| monitor);

    Ok(closest_monitor)
  }

  /// Determines the preferred hide corner for each monitor. Used for
  /// [`HideMethod::PlaceInCorner`].
  ///
  /// The corner is chosen by simulating a 400x400 window frame in the
  /// bottom-left and bottom-right of the monitor's working area, then
  /// picking the side that overlaps the least with other monitors'
  /// working areas (ties favor bottom-right).
  pub fn monitors_by_hide_corner(&self) -> Vec<(Monitor, HideCorner)> {
    const TEST_FRAME_SIZE: i32 = 400;
    const VISIBLE_SLIVER: i32 = 1;

    let monitors = self.monitors();
    let working_areas = monitors
      .iter()
      .map(|monitor| monitor.native_properties().working_area)
      .collect::<Vec<_>>();

    monitors
      .into_iter()
      .enumerate()
      .map(|(idx, monitor)| {
        let monitor_rect = &working_areas[idx];
        let test_frame_y = monitor_rect.bottom - TEST_FRAME_SIZE;

        let left_test_frame = Rect::from_xy(
          monitor_rect.left - TEST_FRAME_SIZE + VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let right_test_frame = Rect::from_xy(
          monitor_rect.right - VISIBLE_SLIVER,
          test_frame_y,
          TEST_FRAME_SIZE,
          TEST_FRAME_SIZE,
        );

        let overlap_area = |test_frame: &Rect| -> i32 {
          working_areas
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != idx)
            .map(|(_, rect)| test_frame.intersection_area(rect))
            .sum()
        };

        let left_overlap = overlap_area(&left_test_frame);
        let right_overlap = overlap_area(&right_test_frame);

        let corner = if left_overlap < right_overlap {
          HideCorner::BottomLeft
        } else {
          HideCorner::BottomRight
        };

        (monitor, corner)
      })
      .collect()
  }

  /// Gets window that corresponds to the given `NativeWindow` using a
  /// zero-allocation DFS walk.
  pub fn window_from_native(
    &self,
    native_window: &NativeWindow,
  ) -> Option<WindowContainer> {
    self
      .root_container
      .find_window_by_native_id(native_window.id())
  }

  /// Zero-allocation check for whether any managed window currently has
  /// an active interactive drag.
  #[cfg(target_os = "windows")]
  #[must_use]
  pub fn has_active_drag(&self) -> bool {
    self.root_container.has_active_drag_descendant()
  }

  pub fn workspace_by_name(
    &self,
    workspace_name: &str,
  ) -> Option<Workspace> {
    self
      .workspaces()
      .into_iter()
      .find(|workspace| workspace.config().name == workspace_name)
  }

  /// Gets a workspace and its name by the given target.
  ///
  /// Returns a tuple of the workspace name and the `Workspace` instance
  /// if active.
  #[allow(clippy::too_many_lines)]
  pub fn workspace_by_target(
    &self,
    origin_workspace: &Workspace,
    target: WorkspaceTarget,
    config: &UserConfig,
  ) -> anyhow::Result<(Option<String>, Option<Workspace>)> {
    let (name, workspace) = match target {
      WorkspaceTarget::Name(name) => {
        #[allow(clippy::match_bool)]
        match origin_workspace.config().name == name {
          false => (Some(name.clone()), self.workspace_by_name(&name)),
          // Toggle the workspace if it's already focused.
          true if config.value.general.toggle_workspace_on_refocus => (
            self.recent_workspace_name.clone(),
            self
              .recent_workspace_name
              .as_ref()
              .and_then(|name| self.workspace_by_name(name)),
          ),
          true => (None, None),
        }
      }
      WorkspaceTarget::Recent => (
        self.recent_workspace_name.clone(),
        self
          .recent_workspace_name
          .as_ref()
          .and_then(|name| self.workspace_by_name(name)),
      ),
      WorkspaceTarget::NextActive => {
        let active_workspaces = self.sorted_workspaces(config);
        let origin_index = active_workspaces
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of given workspace.")?;

        let next_active_workspace = active_workspaces
          .get(origin_index + 1)
          .or_else(|| active_workspaces.first());

        (
          next_active_workspace.map(|workspace| workspace.config().name),
          next_active_workspace.cloned(),
        )
      }
      WorkspaceTarget::PreviousActive => {
        let active_workspaces = self.sorted_workspaces(config);
        let origin_index = active_workspaces
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of given workspace.")?;

        let prev_active_workspace = active_workspaces.get(
          origin_index
            .checked_sub(1)
            .unwrap_or(active_workspaces.len() - 1),
        );

        (
          prev_active_workspace.map(|workspace| workspace.config().name),
          prev_active_workspace.cloned(),
        )
      }
      WorkspaceTarget::NextActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor = monitor.workspaces();
        config.sort_workspaces(&mut workspace_in_monitor);

        let origin_index = workspace_in_monitor
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of give workspace")?;

        let next_active_workspace_in_monitor = workspace_in_monitor
          .get(origin_index + 1)
          .or_else(|| workspace_in_monitor.first());

        (
          next_active_workspace_in_monitor
            .map(|workspace| workspace.config().name),
          next_active_workspace_in_monitor.cloned(),
        )
      }
      WorkspaceTarget::PreviousActiveInMonitor => {
        let monitor = origin_workspace
          .monitor()
          .context("No monitor in workspace")?;

        let mut workspace_in_monitor = monitor.workspaces();
        config.sort_workspaces(&mut workspace_in_monitor);

        let origin_index = workspace_in_monitor
          .iter()
          .position(|workspace| workspace.id() == origin_workspace.id())
          .context("Failed to get index of give workspace")?;

        let prev_active_workspace_in_monitor = workspace_in_monitor.get(
          origin_index
            .checked_sub(1)
            .unwrap_or(workspace_in_monitor.len() - 1),
        );

        (
          prev_active_workspace_in_monitor
            .map(|workspace| workspace.config().name),
          prev_active_workspace_in_monitor.cloned(),
        )
      }
      WorkspaceTarget::Next => {
        let workspaces = &config.value.workspaces;
        let origin_name = origin_workspace.config().name.clone();
        if let Some(origin_index) = workspaces
          .iter()
          .position(|workspace| workspace.name == origin_name)
        {
          let next_workspace_config = workspaces
            .get(origin_index + 1)
            .or_else(|| workspaces.first());

          let next_workspace_name =
            next_workspace_config.map(|config| config.name.clone());

          let next_workspace = next_workspace_name
            .as_ref()
            .and_then(|name| self.workspace_by_name(name));

          (next_workspace_name, next_workspace)
        } else {
          // Renamed runtime workspace: fall back gracefully to sorted
          // active workspaces rather than erroring.
          let active = self.sorted_workspaces(config);
          let next = active
            .iter()
            .position(|w| w.id() == origin_workspace.id())
            .and_then(|idx| active.get(idx + 1).or_else(|| active.first()))
            .cloned();
          (next.as_ref().map(|w| w.config().name), next)
        }
      }
      WorkspaceTarget::Previous => {
        let workspaces = &config.value.workspaces;
        let origin_name = origin_workspace.config().name.clone();
        if let Some(origin_index) = workspaces
          .iter()
          .position(|workspace| workspace.name == origin_name)
        {
          let previous_workspace_config = workspaces.get(
            origin_index.checked_sub(1).unwrap_or(workspaces.len() - 1),
          );

          let previous_workspace_name =
            previous_workspace_config.map(|config| config.name.clone());

          let previous_workspace = previous_workspace_name
            .as_ref()
            .and_then(|name| self.workspace_by_name(name));

          (previous_workspace_name, previous_workspace)
        } else {
          let active = self.sorted_workspaces(config);
          let prev = active
            .iter()
            .position(|w| w.id() == origin_workspace.id())
            .and_then(|idx| {
              active.get(idx.checked_sub(1).unwrap_or(active.len() - 1))
            })
            .cloned();
          (prev.as_ref().map(|w| w.config().name), prev)
        }
      }

      WorkspaceTarget::Direction(direction) => {
        let origin_monitor =
          origin_workspace.monitor().context("No focused monitor.")?;

        let target_workspace = self
          .monitor_in_direction(&origin_monitor, &direction)?
          .and_then(|monitor| monitor.displayed_workspace());

        (
          target_workspace
            .as_ref()
            .map(|workspace| workspace.config().name),
          target_workspace,
        )
      }
    };

    Ok((name, workspace))
  }

  /// Gets windows that should be redrawn.
  ///
  /// When redrawing after a command that changes a window's type (e.g.
  /// tiling -> floating), the original detached window might still be
  /// queued for a redraw and should be filtered out.
  pub fn windows_to_redraw(&self) -> Vec<WindowContainer> {
    self
      .pending_sync
      .containers_to_redraw()
      .values()
      .flat_map(CommonGetters::self_and_descendants)
      .filter(|container| !container.is_detached())
      .filter_map(|container| container.try_into().ok())
      .collect()
  }

  /// Gets the currently focused container in O(depth) with zero heap
  /// allocations, skipping hidden scratchpads so hiding a sole scratchpad
  /// cleanly resolves to the workspace instead of resurrecting it.
  ///
  /// Minimized windows are intentionally NOT skipped here so explicit
  /// restore commands (`wm-cycle-focus --omit-minimized=false` and
  /// `focus --container-id <minimized_id>`) continue to work cleanly.
  pub fn focused_container(&self) -> Option<Container> {
    self.root_container.first_focused_descendant_skipping(&|c| {
      self.hidden_scratchpads.contains(&c.id())
    })
  }

  /// Lazily constructs and emits a `WmEvent` ONLY if the WM is
  /// initialized, unpaused, AND at least one IPC subscriber is listening
  /// for `event_type` — skipping recursive `to_dto()` tree serialization
  /// on unsubscribed hot paths (e.g. `WindowTitleChanged`,
  /// `FocusChanged`).
  pub fn emit_event_lazy<F>(
    &self,
    event_type: &SubscribableEvent,
    build: F,
  ) -> anyhow::Result<()>
  where
    F: FnOnce() -> anyhow::Result<WmEvent>,
  {
    if !self.has_initialized || self.is_paused {
      return Ok(());
    }

    if let Some(mask) = &self.subscribed_event_mask {
      let bit = crate::ipc_server::subscribable_event_bit(event_type);
      if (mask.load(Ordering::Acquire) & bit) == 0 {
        return Ok(());
      }
    }

    let event = build()?;
    self.emit_event(event);
    Ok(())
  }

  /// Emits a WM event through an MSPC channel.
  ///
  /// Does not emit events while the WM is paused or populating initial
  /// state. This is to prevent events (e.g. workspace activation events)
  /// from being emitted via IPC server before the initial state is
  /// prepared.
  pub fn emit_event(&self, event: WmEvent) {
    if self.has_initialized
      && (!self.is_paused || matches!(event, WmEvent::PauseChanged { .. }))
    {
      if let Err(err) = self.event_tx.send(event) {
        warn!("Failed to send event: {}", err);
      }
    }
  }

  /// Evaluates whether Game Mode / per-app keybinding passthrough should
  /// be active for the currently focused native window, updating
  /// `self.is_passthrough_active` and hiding/restoring overlays on
  /// transitions.
  ///
  /// Returns `true` if `is_passthrough_active` changed state.
  pub fn evaluate_passthrough(
    &mut self,
    focused_native: Option<&NativeWindow>,
    config: &UserConfig,
  ) -> bool {
    let gm = &config.value.general.game_mode;
    let next_active = if self.is_game_mode_manual {
      true
    } else if !gm.enabled {
      false
    } else {
      let process_matched = focused_native
        .and_then(|w| w.process_name().ok())
        .is_some_and(|name| gm.matches_process(&name));

      // Only auto-engage Game Mode on true OS exclusive Direct3D/Vulkan
      // fullscreen (`QUNS_RUNNING_D3D_FULL_SCREEN`), never on regular
      // managed `WindowState::Fullscreen` apps (like browsers or IDEs),
      // so WM hotkeys (`alt+f`, `alt+t`, workspace switches) keep working.
      let fullscreen_matched = gm.auto_pause_on_fullscreen
        && wm_platform::is_user_notification_fullscreen();

      process_matched || fullscreen_matched
    };

    if next_active == self.is_passthrough_active {
      return false;
    }

    self.is_passthrough_active = next_active;
    tracing::info!(
      "Game Mode / input passthrough {}.",
      if next_active { "engaged" } else { "disengaged" }
    );

    if next_active && gm.suppress_overlays {
      crate::commands::general::clear_border_overlay_follower();
      crate::commands::general::clear_drag_preview_animation();
      self.border_overlay.hide();
      self.drag_preview_overlay.hide();
      for (overlay, epoch) in self.unfocused_border_overlays.values() {
        epoch.fetch_add(1, Ordering::AcqRel);
        overlay.hide();
      }
      for tab_bar in self.tab_bar_overlays.values() {
        tab_bar.hide();
      }
    } else if !next_active {
      self
        .pending_sync
        .queue_focused_effect_update()
        .queue_tab_bar_update();
    }

    true
  }

  /// Starts graceful shutdown via an MSPC channel.
  pub fn emit_exit(&self) -> anyhow::Result<()> {
    self.exit_tx.send(())?;
    Ok(())
  }

  pub fn container_by_id(&self, id: Uuid) -> Option<Container> {
    self.root_container.find_descendant_by_id(id)
  }

  /// Gets container to focus after the given window is unmanaged,
  /// minimized, or moved to another workspace.
  pub fn focus_target_after_removal(
    &self,
    removed_window: &WindowContainer,
  ) -> Option<Container> {
    // If the removed window is not focused, no need to change focus.
    if self.focused_container() != Some(removed_window.clone().into()) {
      return None;
    }

    // Get descendant focus order excluding the removed container and any
    // hidden scratchpad windows.
    let workspace = removed_window.workspace()?;
    let descendant_focus_order = workspace
      .descendant_focus_order()
      .filter(|descendant| {
        descendant.id() != removed_window.id()
          && !self.hidden_scratchpads.contains(&descendant.id())
      })
      .collect::<Vec<_>>();

    // Get focus target that matches the removed window type. This applies
    // for windows that aren't in a minimized state.
    let focus_target_of_type = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|descendant| {
        matches!(
          (descendant.state(), removed_window.state()),
          (WindowState::Tiling, WindowState::Tiling)
            | (WindowState::Floating(_), WindowState::Floating(_))
            | (WindowState::Fullscreen(_), WindowState::Fullscreen(_))
        )
      })
      .map(Into::into);

    if focus_target_of_type.is_some() {
      return focus_target_of_type;
    }

    let non_minimized_focus_target = descendant_focus_order
      .iter()
      .filter_map(|descendant| descendant.as_window_container().ok())
      .find(|descendant| descendant.state() != WindowState::Minimized)
      .map(Into::into);

    non_minimized_focus_target.or(Some(workspace.into()))
  }

  /// Returns all containers that contain the given point.
  #[allow(clippy::unused_self)]
  pub fn containers_at_point(
    &self,
    origin_container: &Container,
    point: &Point,
  ) -> Vec<Container> {
    origin_container
      .descendants()
      .filter(|descendant| {
        descendant
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .collect()
  }

  /// Returns the monitor that contains the given point.
  pub fn monitor_at_point(&self, point: &Point) -> Option<Monitor> {
    self
      .monitors()
      .iter()
      .find(|monitor| {
        monitor
          .to_rect()
          .is_ok_and(|rect| rect.contains_point(point))
      })
      .cloned()
  }

  /// Cleans up windows that are no longer alive.
  ///
  /// This addresses the "ghost window" issue where applications may
  /// terminate without sending window destroy events, leaving invalid
  /// windows in WM state.
  ///
  /// See: <https://github.com/glzr-io/glazewm/issues/1219>
  pub fn cleanup_invalid_windows(&mut self) -> anyhow::Result<()> {
    let invalid_windows = self
      .windows()
      .into_iter()
      .filter(|window| !window.native().is_valid());

    for window in invalid_windows {
      tracing::info!("Removing invalid window: {}", window);
      unmanage_window(window, self)?;
    }

    // Clean up any non-displayed empty workspaces left behind by dead
    // windows (relocating any hidden scratchpads first).
    let empty_workspaces: Vec<Workspace> = self
      .workspaces()
      .into_iter()
      .filter(|ws| {
        !ws.config().keep_alive
          && !ws.is_displayed()
          && !ws
            .children()
            .iter()
            .any(|c| !self.hidden_scratchpads.contains(&c.id()))
      })
      .collect();

    for workspace in empty_workspaces {
      let fallback = workspace
        .monitor()
        .and_then(|m| m.displayed_workspace())
        .filter(|w| w.id() != workspace.id())
        .or_else(|| {
          self
            .workspaces()
            .into_iter()
            .find(|w| w.id() != workspace.id())
        });
      if let Some(dest) = fallback {
        let hidden: Vec<_> = workspace
          .children()
          .into_iter()
          .filter(|c| self.hidden_scratchpads.contains(&c.id()))
          .collect();
        for child in hidden {
          let _ = crate::commands::container::move_container_within_tree(
            &child,
            &dest.clone().into(),
            dest.child_count(),
            self,
          );
        }
      }
      let _ =
        crate::commands::workspace::deactivate_workspace(workspace, self);
    }

    // Prune ignored windows that are no longer valid.
    self.ignored_windows.retain(NativeWindow::is_valid);

    Ok(())
  }
}

impl Drop for WmState {
  fn drop(&mut self) {
    self.border_overlay.hide();
    self.drag_preview_overlay.hide();
    for (overlay, epoch) in self.unfocused_border_overlays.values() {
      epoch.fetch_add(1, Ordering::AcqRel);
      overlay.hide();
    }
    for tab_bar in self.tab_bar_overlays.values() {
      tab_bar.hide();
    }

    let managed_windows = self.windows();

    for window in &managed_windows {
      // Redraw windows to their intended positions. On Windows, include
      // `total_border_delta` so windows do not shrink inward by their
      // invisible DWM shadow borders on exit. On macOS, `set_frame` also
      // unhides windows on other workspaces.
      #[cfg(target_os = "windows")]
      let restore_rect = window.to_rect().and_then(|r| {
        window
          .total_border_delta()
          .map(|delta| r.apply_delta(&delta, None))
      });
      #[cfg(not(target_os = "windows"))]
      let restore_rect = window.to_rect();

      if let Ok(rect) = restore_rect {
        if let Err(err) = window.native().set_frame(&rect) {
          warn!("Failed to redraw window on cleanup: {:?}", err);
        }
      }

      // Reset any effects on Windows.
      #[cfg(target_os = "windows")]
      {
        let native = window.native();
        let _ = native.set_cloaked(false);

        if let Err(err) = native.show() {
          warn!("Failed to show window: {:?}", err);
        }

        if self.title_bar_hidden_windows.contains(&native.id()) {
          let _ = native.set_title_bar_visibility(true);
        }

        let _ = native.set_taskbar_visibility(true);
        let _ = native.set_border_color(None);
        let _ = native.set_caption_color(None);
        let _ = native.set_text_color(None);
        let _ = native.set_corner_style(&CornerStyle::Default);
        let _ = native.set_backdrop_style(&BackdropStyle::Auto);
        let _ = native.set_transitions_disabled(false);
        let _ =
          native.set_transparency(&OpacityValue::from_alpha(u8::MAX));
      }
    }
  }
}

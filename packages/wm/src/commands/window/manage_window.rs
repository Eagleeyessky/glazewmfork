use anyhow::Context;
use tracing::info;
use wm_common::{
  try_warn, TilingDirection, TilingLayout, WindowRuleEvent, WindowState,
  WmEvent,
};
use wm_platform::{NativeWindow, RectDelta};

use crate::{
  commands::{
    container::{
      attach_container, set_focused_descendant, wrap_in_split_container,
    },
    window::run_window_rules,
  },
  models::{
    Container, Monitor, NativeWindowProperties, NonTilingWindow,
    SplitContainer, TilingContainer, TilingWindow, WindowContainer,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn manage_window(
  native_window: NativeWindow,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let Some(native_properties) =
    check_is_manageable(&native_window).unwrap_or(None)
  else {
    return Ok(());
  };

  // Create the window instance. This may fail if the window handle has
  // already been destroyed.
  let window = try_warn!(create_window(
    native_window,
    native_properties,
    target_parent,
    state,
    config
  ));

  let prev_focused = state.focused_container();

  // If the WM is paused, attach the window to the tree and defer its
  // `Manage` window rules until unpause so `ignore`/`set-floating`/
  // `move-to-workspace` rules run cleanly on resume instead of being
  // silently skipped.
  if state.is_paused {
    state.pending_manage_rule_windows.insert(window.id());
    return Ok(());
  }

  // Set the newly added window as focus descendant. This means the window
  // rules will be run as if the window is focused.
  set_focused_descendant(&window.clone().into(), None);

  // Window might be detached if `ignore` command has been invoked.
  state.is_managing_window = true;
  let rules_res = run_window_rules(
    window.clone(),
    &WindowRuleEvent::Manage,
    state,
    config,
  );
  state.is_managing_window = false;
  let updated_window = rules_res?;

  if let Some(window) = updated_window {
    info!("New window managed: {window}");

    state.emit_event(WmEvent::WindowManaged {
      managed_window: window.to_dto()?,
    });

    // OS focus should be set to the newly added window in case it's not
    // already focused.
    state.pending_sync.queue_focus_change();

    // Normally, a `PlatformEvent::WindowFocused` event is what triggers
    // focus effects and workspace reordering to be applied. However, when
    // a window is first launched, this event can come before the
    // window is managed, and so we need to force an update here.
    state.pending_sync.queue_focused_effect_update();
    state.pending_sync.queue_workspace_to_reorder(
      window.workspace().context("No workspace.")?,
    );

    // Sibling containers need to be redrawn if the window is tiling.
    let container_to_redraw = if window.state() == WindowState::Tiling {
      let workspace = window.workspace().context("No workspace.")?;
      if workspace.effective_layout(config.value.window_behavior.layout)
        == TilingLayout::Manual
      {
        window.parent().context("No parent.")?
      } else {
        workspace.into()
      }
    } else {
      window.into()
    };
    state
      .pending_sync
      .queue_container_to_redraw(container_to_redraw);
  } else {
    // Window was ignored by a `Manage` rule (e.g. PowerToys Run / popup).
    // Restore WM's internal focus pointer without stealing OS focus from
    // the ignored popup.
    if let Some(prev) = prev_focused.filter(|c| !c.is_detached()) {
      set_focused_descendant(&prev, None);
    }
    state.is_focus_synced = false;
    state.pending_sync.queue_focused_effect_update();
  }

  Ok(())
}

/// Checks if a window is manageable and retrieves its native properties.
///
/// Returns `Ok(Some(properties))` if the window is manageable and its
/// properties were retrieved successfully.
fn check_is_manageable(
  native_window: &NativeWindow,
) -> anyhow::Result<Option<NativeWindowProperties>> {
  if !native_window.is_visible()? {
    return Ok(None);
  }

  #[cfg(target_os = "macos")]
  {
    use wm_platform::NativeWindowExtMacOs;

    let is_standard_window = native_window.role()? == "AXWindow"
      && native_window.subrole()? == "AXStandardWindow";

    if !is_standard_window {
      return Ok(None);
    }
  }

  // Ensure window has a valid process name, title, etc.
  let native_properties = NativeWindowProperties::try_from(native_window)?;

  #[cfg(target_os = "windows")]
  {
    use wm_platform::{
      NativeWindowWindowsExt, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW,
    };

    // TODO: Temporary fix for managing Flow Launcher until a force manage
    // command is added.
    let is_flow_launcher = native_properties.process_name
      == "Flow.Launcher"
      && native_properties.title == "Flow.Launcher";

    if !is_flow_launcher {
      // Reject Windows shell/desktop/taskbar/XAML overlay classes that
      // must never be tiled (including when discovered via focus
      // fallback).
      if is_ignored_shell_class(&native_properties.class_name) {
        return Ok(None);
      }

      // Reject zero-sized invisible ghost windows during startup; if the
      // app later becomes visible with real bounds and receives focus,
      // `handle_window_focused` will manage and tile it cleanly.
      if !native_properties.is_minimized
        && (native_properties.frame.width() <= 0
          || native_properties.frame.height() <= 0)
      {
        return Ok(None);
      }

      // Ensure window is top-level (i.e. not a child window). Ignore
      // windows that cannot be focused or if they're unavailable in
      // task switcher (alt+tab menu).
      if native_window.has_window_style(WS_CHILD)
        || native_window
          .has_window_style_ex(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)
      {
        return Ok(None);
      }

      // Some applications spawn top-level windows for menus that
      // should be ignored. This includes the autocomplete popup in
      // Notepad++ and title bar menu in Keepass. Although not
      // foolproof, these can typically be identified by having an
      // owner window and no title bar.
      if native_window.has_owner_window()
        && !native_window.has_window_style(WS_CAPTION)
      {
        return Ok(None);
      }
    }
  }

  Ok(Some(native_properties))
}

/// Windows shell, desktop, taskbar, and XAML popup classes that should
/// never be managed as user application windows.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn is_ignored_shell_class(class_name: &str) -> bool {
  matches!(
    class_name,
    "Progman"
      | "WorkerW"
      | "Shell_TrayWnd"
      | "Shell_SecondaryTrayWnd"
      | "NotifyIconOverflowWindow"
      | "TopLevelWindowForOverflowXamlIsland"
      | "Windows.UI.Core.CoreWindow"
      | "ForegroundStaging"
      | "MultitaskingViewFrame"
      | "TaskListThumbnailWnd"
      | "Xaml_WindowedPopupClass"
      | "XamlExplorerHostIslandWindow"
      | "Shell_InputSwitchTopLevelWindow"
      | "ControlCenterWindow"
      | "PopupHost"
  )
}

fn create_window(
  native_window: NativeWindow,
  native_properties: NativeWindowProperties,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let nearest_monitor = state
    .nearest_monitor(&native_window)
    .context("No nearest monitor.")?;

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No nearest workspace.")?;

  let window_state =
    window_state_to_create(&native_properties, &nearest_monitor, config)?;

  // Attach the new window as the first child of the target parent (if
  // provided), otherwise, compute insertion target according to the
  // workspace's active autotiling layout.
  let (target_parent, target_index) = match target_parent {
    Some(parent) => (parent, 0),
    None => insertion_target(&window_state, state, config)?,
  };

  let target_workspace =
    target_parent.workspace().context("No target workspace.")?;
  let gaps_config = target_workspace.effective_gaps(&config.value.gaps);

  let prefers_centered = config
    .value
    .window_behavior
    .state_defaults
    .floating
    .centered;

  // Calculate where window should be placed when floating is enabled. Use
  // the original width/height of the window and optionally position it in
  // the center of the workspace.
  let is_same_workspace = nearest_workspace.id() == target_workspace.id();
  let floating_placement = {
    let placement = if !is_same_workspace || prefers_centered {
      native_properties
        .frame
        .translate_to_center(&target_workspace.to_rect()?)
    } else {
      native_properties.frame.clone()
    };

    // Clamp the window size to be within the workspace's outer gaps. 10px
    // is arbitrary - helps differentiate from tiling windows.
    let max_workspace_rect = target_workspace.max_workspace_rect()?;
    placement.clamp_size(
      max_workspace_rect.width() - 10,
      max_workspace_rect.height() - 10,
    )
  };

  // Window has no border delta unless it's later changed via the
  // `adjust_borders` command.
  let border_delta = RectDelta::zero();

  let window_container: WindowContainer = match window_state {
    WindowState::Tiling => TilingWindow::new(
      None,
      native_window,
      native_properties,
      None,
      border_delta,
      floating_placement,
      false,
      gaps_config,
      Vec::new(),
      None,
    )
    .into(),
    _ => NonTilingWindow::new(
      None,
      native_window,
      native_properties,
      window_state,
      None,
      border_delta,
      None,
      floating_placement,
      !prefers_centered,
      Vec::new(),
      None,
    )
    .into(),
  };

  attach_container(
    &window_container.clone().into(),
    &target_parent,
    Some(target_index),
  )?;

  // Enforce configured master ratio only when the 2nd top-level pane
  // initially forms the master/stack split (never clobber manual master
  // resizes when 3rd+ windows are added into the stack).
  if window_container.state() == WindowState::Tiling
    && target_parent.id() == target_workspace.id()
    && target_workspace
      .effective_layout(config.value.window_behavior.layout)
      == TilingLayout::MasterStack
  {
    let tiling_children: Vec<TilingContainer> =
      target_workspace.tiling_children().collect();
    if tiling_children.len() == 2 {
      let ratio = target_workspace
        .effective_master_ratio(config.value.window_behavior.master_ratio);
      tiling_children[0].set_tiling_size(ratio);
      tiling_children[1].set_tiling_size(1.0 - ratio);
    }
  }

  // The OS might spawn the window on a different monitor to the target
  // parent, so adjustments might need to be made because of DPI.
  if nearest_monitor
    .has_dpi_difference(&window_container.clone().into())?
  {
    window_container.set_has_pending_dpi_adjustment(true);
  }

  Ok(window_container)
}

/// Gets the initial state for a window based on its native state.
///
/// Note that maximized windows are initialized as tiling.
fn window_state_to_create(
  native_properties: &NativeWindowProperties,
  nearest_monitor: &Monitor,
  config: &UserConfig,
) -> anyhow::Result<WindowState> {
  if native_properties.is_minimized {
    return Ok(WindowState::Minimized);
  }

  // On Windows, a true OS fullscreen window covers the entire monitor
  // (including the taskbar). Checking against `max_workspace_rect()`
  // would shrink by `outer_gap` + taskbar and falsely classify large
  // non-maximized File Explorer or browser windows as fullscreen.
  #[cfg(target_os = "windows")]
  let is_native_fullscreen = !native_properties.is_maximized
    && native_properties
      .frame
      .contains_rect(&nearest_monitor.to_rect()?.inset(2));

  #[cfg(not(target_os = "windows"))]
  let is_native_fullscreen = {
    let nearest_workspace = nearest_monitor
      .displayed_workspace()
      .context("No workspace.")?;
    !native_properties.is_maximized
      && native_properties
        .frame
        .inset(1)
        .contains_rect(&nearest_workspace.max_workspace_rect()?)
  };

  if is_native_fullscreen {
    return Ok(WindowState::Fullscreen(
      config
        .value
        .window_behavior
        .state_defaults
        .fullscreen
        .clone(),
    ));
  }

  // Initialize windows that can't be resized as floating.
  if !native_properties.is_resizable {
    return Ok(WindowState::Floating(
      config.value.window_behavior.state_defaults.floating.clone(),
    ));
  }

  Ok(WindowState::default_from_config(&config.value))
}

/// Gets where to insert a new window in the container tree.
///
/// Rules:
/// - For non-tiling windows: Always append to the workspace.
/// - For tiling windows:
///   - `TilingLayout::Manual`: Insert after the focused tiling window (or
///     first tiling window in focus order), or append to the workspace.
///   - `TilingLayout::Dwindle`: Split the focused tiling window along its
///     longer axis (creating a nested split container when needed).
///   - `TilingLayout::MasterStack`: Keep the first pane as master and
///     place additional windows into a perpendicular stack split at index
///     1.
///
/// Returns tuple of (parent container, insertion index).
fn insertion_target(
  window_state: &WindowState,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<(Container, usize)> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  if *window_state == WindowState::Tiling {
    return layout_insertion_target(
      &focused_workspace,
      Some(&focused_container),
      config,
    );
  }

  // Default to appending to workspace.
  Ok((
    focused_workspace.clone().into(),
    focused_workspace.child_count(),
  ))
}

/// Computes `(parent, index)` for inserting a tiling window into
/// `workspace` according to its active autotiling layout (`manual`,
/// `dwindle`, or `master_stack`).
pub(crate) fn layout_insertion_target(
  workspace: &crate::models::Workspace,
  focused_container: Option<&Container>,
  config: &UserConfig,
) -> anyhow::Result<(Container, usize)> {
  let layout =
    workspace.effective_layout(config.value.window_behavior.layout);
  let effective_gaps = workspace.effective_gaps(&config.value.gaps);

  match layout {
    TilingLayout::MasterStack => {
      master_stack_insertion_target(workspace, &effective_gaps)
    }
    TilingLayout::Columns => {
      workspace.set_tiling_direction(TilingDirection::Horizontal);
      Ok((workspace.clone().into(), workspace.child_count()))
    }
    TilingLayout::Dwindle => {
      let sibling = focused_container
        .filter(|c| c.is_tiling_window())
        .cloned()
        .or_else(|| {
          workspace
            .descendant_focus_order()
            .find(Container::is_tiling_window)
        });

      if let Some(sibling) = sibling {
        dwindle_insertion_target(&sibling, &effective_gaps)
      } else {
        Ok((workspace.clone().into(), workspace.child_count()))
      }
    }
    TilingLayout::Manual
    | TilingLayout::CenteredMaster
    | TilingLayout::Grid
    | TilingLayout::Scrolling
    | TilingLayout::Monocle
    | TilingLayout::Tabbed => {
      let sibling = focused_container
        .filter(|c| c.is_tiling_window())
        .cloned()
        .or_else(|| {
          workspace
            .descendant_focus_order()
            .find(Container::is_tiling_window)
        });

      if let Some(sibling) = sibling {
        Ok((sibling.parent().context("No parent.")?, sibling.index() + 1))
      } else {
        Ok((workspace.clone().into(), workspace.child_count()))
      }
    }
  }
}

/// Computes the insertion parent & index for `TilingLayout::Dwindle`,
/// wrapping `sibling` in a perpendicular `SplitContainer` when its longer
/// axis differs from its parent's tiling direction.
fn dwindle_insertion_target(
  sibling: &Container,
  effective_gaps: &wm_common::GapsConfig,
) -> anyhow::Result<(Container, usize)> {
  let parent = sibling.parent().context("No parent.")?;
  let sibling_rect = sibling.to_rect()?;
  let preferred_dir = if sibling_rect.width() >= sibling_rect.height() {
    TilingDirection::Horizontal
  } else {
    TilingDirection::Vertical
  };

  if let Ok(dir_parent) = parent.as_direction_container() {
    if dir_parent.tiling_direction() != preferred_dir {
      if dir_parent.is_workspace()
        && dir_parent.tiling_children().count() == 1
      {
        dir_parent.set_tiling_direction(preferred_dir);
        return Ok((parent, sibling.index() + 1));
      }

      if let Ok(tiling_sibling) = sibling.as_tiling_container() {
        let split =
          SplitContainer::new(preferred_dir, effective_gaps.clone());
        wrap_in_split_container(&split, &parent, &[tiling_sibling])?;
        return Ok((split.into(), 1));
      }
    }
  }

  Ok((parent, sibling.index() + 1))
}

/// Computes the insertion parent & index for `TilingLayout::MasterStack`.
fn master_stack_insertion_target(
  workspace: &crate::models::Workspace,
  effective_gaps: &wm_common::GapsConfig,
) -> anyhow::Result<(Container, usize)> {
  let tiling_children: Vec<TilingContainer> =
    workspace.tiling_children().collect();

  match tiling_children.as_slice() {
    [] => Ok((workspace.clone().into(), workspace.child_count())),
    [master] => Ok((workspace.clone().into(), master.index() + 1)),
    [_, stack_slot, ..] => {
      if let Some(stack_split) = stack_slot.as_split() {
        Ok((stack_split.clone().into(), stack_split.child_count()))
      } else {
        let stack_dir = workspace.tiling_direction().inverse();
        let split = SplitContainer::new(stack_dir, effective_gaps.clone());
        wrap_in_split_container(
          &split,
          &workspace.clone().into(),
          std::slice::from_ref(stack_slot),
        )?;
        Ok((split.into(), 1))
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use wm_common::GapsConfig;

  use super::*;
  use crate::models::{Monitor, Workspace};

  #[test]
  fn dwindle_splits_longer_axis_into_nested_split_container() {
    // 1920x1080 workspace horizontally tiled with two tall panes (960x1080
    // each).
    let w1 = TilingWindow::mock().tiling_size(0.5).call();
    let w2 = TilingWindow::mock().tiling_size(0.5).call();

    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![w1.clone().into(), w2.clone().into()])
      .call();
    let _monitor = Monitor::mock()
      .working_area(wm_platform::Rect::from_xy(0, 0, 1920, 1080))
      .workspaces(vec![ws.clone()])
      .call();

    // `w2` is 960w x 1080h (taller than wide), so dwindle should wrap `w2`
    // in a vertical split container!
    let (parent, idx) =
      dwindle_insertion_target(&w2.clone().into(), &GapsConfig::default())
        .unwrap();

    let split =
      parent.as_split().expect("expected nested split container");
    assert_eq!(split.tiling_direction(), TilingDirection::Vertical);
    assert_eq!(idx, 1);
    assert_eq!(split.children()[0].id(), w2.id());
  }

  #[test]
  fn master_stack_places_third_window_into_perpendicular_stack_split() {
    let master = TilingWindow::mock().tiling_size(0.55).call();
    let stack1 = TilingWindow::mock().tiling_size(0.45).call();

    let ws = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![
        master.clone().into(),
        stack1.clone().into(),
      ])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![ws.clone()]).call();

    // Third window should wrap `stack1` in a vertical split container at
    // workspace index 1.
    let (parent, idx) =
      master_stack_insertion_target(&ws, &GapsConfig::default()).unwrap();

    let split = parent.as_split().expect("expected stack split container");
    assert_eq!(split.tiling_direction(), TilingDirection::Vertical);
    assert_eq!(idx, 1);
    assert_eq!(ws.children()[0].id(), master.id());
    assert_eq!(ws.children()[1].id(), split.id());
    assert_eq!(split.children()[0].id(), stack1.id());
  }

  #[test]
  fn ignored_shell_classes_reject_desktop_taskbar_and_allow_apps() {
    assert!(is_ignored_shell_class("Progman"));
    assert!(is_ignored_shell_class("WorkerW"));
    assert!(is_ignored_shell_class("Shell_TrayWnd"));
    assert!(is_ignored_shell_class("Shell_SecondaryTrayWnd"));
    assert!(is_ignored_shell_class("Windows.UI.Core.CoreWindow"));
    assert!(is_ignored_shell_class("Xaml_WindowedPopupClass"));
    assert!(is_ignored_shell_class("XamlExplorerHostIslandWindow"));
    assert!(is_ignored_shell_class("Shell_InputSwitchTopLevelWindow"));
    assert!(is_ignored_shell_class("ControlCenterWindow"));

    assert!(!is_ignored_shell_class("Chrome_WidgetWin_1"));
    assert!(!is_ignored_shell_class("CabinetWClass"));
    assert!(!is_ignored_shell_class("CASCADIA_HOSTING_WINDOW_CLASS"));
    assert!(!is_ignored_shell_class("ApplicationFrameWindow"));
  }
}

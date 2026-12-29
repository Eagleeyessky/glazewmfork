use anyhow::Context;
use tracing::{info, warn};
use wm_common::{SubscribableEvent, TilingLayout, WindowState, WmEvent};

use crate::{
  commands::{
    container::{
      enforce_master_ratio, move_container_within_tree, replace_container,
      resize_tiling_container,
    },
    window::layout_insertion_target,
    workspace::repair_master_stack_after_removal,
  },
  models::{InsertionTarget, WindowContainer},
  traits::{CommonGetters, TilingSizeGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Updates the state of a window.
///
/// Adds the window for redraw if there is a state change.
///
/// Returns the window after the state change.
pub fn update_window_state(
  window: WindowContainer,
  target_state: WindowState,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  if window.state() == target_state {
    return Ok(window);
  }

  info!("Updating window state: {:?}.", target_state);

  let updated = match target_state {
    WindowState::Tiling => set_tiling(&window, state, config),
    _ => set_non_tiling(window, target_state, state),
  }?;

  let _ = state.emit_event_lazy(&SubscribableEvent::WindowUpdated, || {
    Ok(WmEvent::WindowUpdated {
      updated_window: updated.to_dto()?,
    })
  });

  Ok(updated)
}

/// Updates the state of a window to be `WindowState::Tiling`.
fn set_tiling(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let window = window
    .as_non_tiling_window()
    .context("Invalid window state.")?
    .clone();

  let workspace =
    window.workspace().context("Window has no workspace.")?;

  // Check whether insertion target is still valid, belongs to the same
  // workspace, and the workspace is in `Manual` layout (in autotiling
  // layouts like `MasterStack`/`Dwindle`/`Columns`, always re-insert
  // cleanly according to the active layout).
  let is_manual_layout =
    workspace.effective_layout(config.value.window_behavior.layout)
      == TilingLayout::Manual;

  let insertion_target = if is_manual_layout {
    window.insertion_target().filter(|insertion_target| {
      insertion_target
        .target_parent
        .workspace()
        .is_some_and(|w| w.id() == workspace.id())
    })
  } else {
    None
  };

  // Get the position in the tree to insert the new tiling window. Use the
  // window's previous tiling position if it has one (in `Manual` layout),
  // otherwise follow the workspace's active autotiling layout.
  let (target_parent, target_index) = match &insertion_target {
    Some(target) => (target.target_parent.clone(), target.target_index),
    None => layout_insertion_target(&workspace, None, config)?,
  };

  let tiling_window =
    window.to_tiling(workspace.effective_gaps(&config.value.gaps));
  // Re-tiling a sticky window automatically unpins it.
  tiling_window.set_is_sticky(false);
  state.sticky_windows.remove(&tiling_window.id());

  // Replace the original window with the created tiling window.
  replace_container(
    &tiling_window.clone().into(),
    &window.parent().context("No parent.")?,
    window.index(),
  )?;

  move_container_within_tree(
    &tiling_window.clone().into(),
    &target_parent,
    target_index,
    state,
  )?;

  #[allow(clippy::cast_precision_loss)]
  if let Some(insertion_target) = &insertion_target {
    let size_scale = (insertion_target.prev_sibling_count + 1) as f32
      / (tiling_window.tiling_siblings().count() + 1) as f32;

    // Scale the window's previous size based on the current number of
    // siblings. E.g. if the window was 0.5 with 1 sibling, and now has 2
    // siblings, scale to 0.5 * (2/3) to maintain proportional sizing.
    let target_size = insertion_target.prev_tiling_size * size_scale;
    resize_tiling_container(&tiling_window.clone().into(), target_size);
  }

  enforce_master_ratio(&workspace, config);

  state
    .pending_sync
    .queue_container_to_redraw(workspace.clone())
    .queue_workspace_to_reorder(workspace)
    .queue_focused_effect_update();

  Ok(tiling_window.into())
}

/// Updates the state of a window to be either `WindowState::Floating`,
/// `WindowState::Fullscreen`, or `WindowState::Minimized`.
fn set_non_tiling(
  window: WindowContainer,
  target_state: WindowState,
  state: &mut WmState,
) -> anyhow::Result<WindowContainer> {
  // A window can only be updated to a minimized state if it is
  // natively minimized.
  // TODO: Consider doing the same for maximized and fullscreen states.
  if target_state == WindowState::Minimized
    && !window.native_properties().is_minimized
  {
    info!("No window state update. Minimizing window.");

    // TODO: Instead of doing the platform call directly here, instead add
    // a `queue_state_change` method to `PendingSync`.
    if let Err(err) = window.native().minimize() {
      warn!("Failed to minimize window: {}", err);
    }

    return Ok(window);
  }

  let workspace = window.workspace().context("No workspace.")?;

  // Unpin sticky windows when transitioning to Minimized or Fullscreen so
  // workspace switches do not keep relocating them across workspaces.
  if matches!(
    target_state,
    WindowState::Minimized | WindowState::Fullscreen(_)
  ) && state.sticky_windows.remove(&window.id())
  {
    window.set_is_sticky(false);
  }

  match window {
    WindowContainer::NonTilingWindow(window) => {
      let current_state = window.state();

      // Update the window's previous state if the discriminant changes.
      // TODO: Move out handling of active drag. Can then simplify calls to
      // `set_active_drag` in `handle_window_moved_or_resized_end`.
      if !current_state.is_same_state(&target_state)
        && window.active_drag().is_none()
      {
        window.set_prev_state(current_state);
        state.pending_sync.queue_workspace_to_reorder(workspace);
      }

      window.set_state(target_state);
      state.pending_sync.queue_container_to_redraw(window.clone());

      Ok(window.into())
    }
    WindowContainer::TilingWindow(window) => {
      let parent = window.parent().context("No parent")?;

      let non_tiling_window = window.to_non_tiling(
        target_state.clone(),
        Some(InsertionTarget {
          target_parent: parent.clone(),
          target_index: window.index(),
          prev_tiling_size: window.tiling_size(),
          prev_sibling_count: window.tiling_siblings().count(),
        }),
      );

      // Non-tiling windows should always be direct children of the
      // workspace.
      if parent != workspace.clone().into() {
        move_container_within_tree(
          &window.clone().into(),
          &workspace.clone().into(),
          workspace.child_count(),
          state,
        )?;
      }

      replace_container(
        &non_tiling_window.clone().into(),
        &workspace.clone().into(),
        window.index(),
      )?;

      repair_master_stack_after_removal(&workspace)?;

      state
        .pending_sync
        .queue_container_to_redraw(non_tiling_window.clone())
        .queue_containers_to_redraw(workspace.tiling_children())
        .queue_workspace_to_reorder(workspace)
        .queue_focused_effect_update();

      Ok(non_tiling_window.into())
    }
  }
}

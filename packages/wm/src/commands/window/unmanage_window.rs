use anyhow::Context;
use wm_common::{TilingDirection, TilingLayout, WindowState, WmEvent};

use crate::{
  commands::{
    container::{
      detach_container, flatten_child_split_containers,
      set_focused_descendant,
    },
    general::cancel_window_animation,
  },
  models::WindowContainer,
  traits::{CommonGetters, TilingDirectionGetters, WindowGetters},
  wm_state::WmState,
};

#[allow(clippy::needless_pass_by_value)]
pub fn unmanage_window(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // Create iterator of parent, grandparent, and great-grandparent.
  let ancestors = window.ancestors().take(3).collect::<Vec<_>>();

  // Get container to switch focus to after the window has been removed.
  let focus_target = state.focus_target_after_removal(&window.clone());

  let workspace = window.workspace();

  let window_id = window.id();
  let native_id = window.native().id();
  if window.active_drag().is_some() {
    state.drag_preview_overlay.hide();
  }
  cancel_window_animation(native_id);
  state.last_rendered_rects.remove(&native_id);
  state.window_effect_overrides.remove(&native_id);
  state.initialized_effect_windows.remove(&native_id);
  state.title_bar_hidden_windows.remove(&native_id);
  state.hidden_scratchpads.remove(&window_id);
  state.sticky_windows.remove(&window_id);
  state.scratchpads.retain(|_, id| *id != window_id);

  detach_container(window.clone().into())?;

  // After detaching the container, flatten any redundant split containers.
  // For example, in the layout V[1 H[2]] where container 1 is detached to
  // become V[H[2]], this will then need to be flattened to V[2].
  for ancestor in ancestors.iter().rev() {
    flatten_child_split_containers(ancestor)?;
  }

  // In `MasterStack` layout, closing the master pane collapses the
  // perpendicular stack split into the workspace and would invert the
  // workspace axis; preserve the workspace's primary direction cleanly.
  if let Some(ws) = &workspace {
    if ws.effective_layout(TilingLayout::Manual) == TilingLayout::MasterStack
    {
      let master_dir = ws
        .config()
        .default_tiling_direction
        .unwrap_or(TilingDirection::Horizontal);
      ws.set_tiling_direction(master_dir);
    }
  }

  state.emit_event(WmEvent::WindowUnmanaged {
    unmanaged_id: window.id(),
    #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    unmanaged_handle: window.native().id().0 as isize,
  });

  // Reassign focus to suitable target.
  if let Some(focus_target) = focus_target {
    set_focused_descendant(&focus_target, None);
    state.pending_sync.queue_focus_change();
    state.unmanaged_or_minimized_timestamp =
      Some(std::time::Instant::now());
  }

  // Sibling containers need to be redrawn if the window was tiling.
  if window.state() == WindowState::Tiling {
    let ancestor_to_redraw = ancestors
      .into_iter()
      .find(|ancestor| !ancestor.is_detached())
      .context("No ancestor to redraw.")?;

    state
      .pending_sync
      .queue_containers_to_redraw(ancestor_to_redraw.tiling_children());
  }

  Ok(())
}

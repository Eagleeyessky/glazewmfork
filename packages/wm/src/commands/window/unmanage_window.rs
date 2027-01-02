use anyhow::Context;
use wm_common::{TilingLayout, WindowState, WmEvent};

use crate::{
  commands::{
    container::{
      detach_container, flatten_child_split_containers,
      set_focused_descendant,
    },
    general::{
      cancel_window_animation, clear_drag_preview_animation,
      forget_window_border_generation,
    },
    workspace::repair_master_stack_after_removal,
  },
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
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
  #[cfg(target_os = "windows")]
  if state
    .active_mouse_control
    .as_ref()
    .is_some_and(|mc| mc.window_id == window_id)
  {
    state.active_mouse_control = None;
    clear_drag_preview_animation();
    state.drag_preview_overlay.hide();
  }
  if window.active_drag().is_some() {
    clear_drag_preview_animation();
    state.drag_preview_overlay.hide();
  }
  cancel_window_animation(native_id);
  forget_window_border_generation(native_id);
  if let Some((overlay, epoch)) =
    state.unfocused_border_overlays.remove(&native_id)
  {
    epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    overlay.hide();
  }
  wm_platform::forget_window_handle(native_id);
  if state
    .prev_effects_window
    .as_ref()
    .is_some_and(|prev| prev.id() == window_id)
  {
    state.prev_effects_window = None;
  }
  state.last_rendered_rects.remove(&native_id);
  state.retile_drift_guard.remove(&native_id);
  state.window_effect_overrides.remove(&native_id);
  state.initialized_effect_windows.remove(&native_id);
  state.title_bar_hidden_windows.remove(&native_id);
  state.hidden_scratchpads.remove(&window_id);
  state.sticky_windows.remove(&window_id);
  state.pending_manage_rule_windows.remove(&window_id);
  state.scratchpads.retain(|_, id| *id != window_id);

  detach_container(window.clone().into())?;

  // After detaching the container, flatten any redundant split containers.
  // For example, in the layout V[1 H[2]] where container 1 is detached to
  // become V[H[2]], this will then need to be flattened to V[2].
  for ancestor in ancestors.iter().rev() {
    flatten_child_split_containers(ancestor)?;
  }

  // In `MasterStack` layout, preserve primary axis, rebuild `[new_master,
  // stack_split]` if 3+ tiling children collapsed onto the workspace, and
  // re-enforce `master_ratio`.
  let repaired_master_stack = if let Some(ws) = &workspace {
    if ws.effective_layout_with_default() == TilingLayout::MasterStack {
      repair_master_stack_after_removal(ws)?;
      true
    } else {
      false
    }
  } else {
    false
  };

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

  // Refresh native tab bar if a fullscreen window closed on a `Tabbed`
  // workspace (even if it wasn't focused) so the tab bar reappears
  // cleanly.
  if matches!(window.state(), WindowState::Fullscreen(_))
    && workspace
      .as_ref()
      .is_some_and(crate::models::Workspace::is_tabbed)
  {
    state.pending_sync.queue_tab_bar_update();
  }

  // Sibling containers need to be redrawn if the window was tiling, and
  // focused effects updated (e.g. `hide_on_single_window` borders when
  // dropping from 2 -> 1 tiling windows, even if the closed window wasn't
  // focused).
  if window.state() == WindowState::Tiling {
    state.pending_sync.queue_focused_effect_update();
    if repaired_master_stack {
      if let Some(ws) = workspace {
        state
          .pending_sync
          .queue_containers_to_redraw(ws.tiling_children());
      }
    } else {
      let ancestor_to_redraw = ancestors
        .into_iter()
        .find(|ancestor| !ancestor.is_detached())
        .context("No ancestor to redraw.")?;

      state
        .pending_sync
        .queue_containers_to_redraw(ancestor_to_redraw.tiling_children());
    }
  }

  Ok(())
}

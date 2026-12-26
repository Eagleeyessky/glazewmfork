use anyhow::Context;
use wm_common::{WindowState, WmEvent};
#[cfg(target_os = "windows")]
use wm_platform::{
  BackdropStyle, CornerStyle, NativeWindowWindowsExt, OpacityValue,
};

use crate::{
  commands::container::{
    detach_container, flatten_child_split_containers,
  },
  models::WindowContainer,
  traits::{CommonGetters, WindowGetters},
  wm_state::WmState,
};

#[allow(clippy::needless_pass_by_value)]
pub fn ignore_window(
  window: WindowContainer,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // Create iterator of parent, grandparent, and great-grandparent.
  let ancestors = window.ancestors().take(3).collect::<Vec<_>>();
  let was_focused = state
    .focused_container()
    .is_some_and(|focused| focused.id() == window.id());

  // Reset any Windows visual effects before releasing the window.
  #[cfg(target_os = "windows")]
  {
    let native = window.native();
    let _ = native.set_border_color(None);
    let _ = native.set_caption_color(None);
    let _ = native.set_text_color(None);
    let _ = native.set_corner_style(&CornerStyle::Default);
    let _ = native.set_backdrop_style(&BackdropStyle::Auto);
    let _ = native.set_transitions_disabled(false);
    let _ = native.set_transparency(&OpacityValue::from_alpha(u8::MAX));
    let _ = native.set_cloaked(false);
    let _ = native.set_taskbar_visibility(true);
  }

  let window_id = window.id();
  let native_id = window.native().id();
  state.last_rendered_rects.remove(&native_id);
  state.window_effect_overrides.remove(&native_id);
  state.hidden_scratchpads.remove(&window_id);
  state.scratchpads.retain(|_, id| *id != window_id);

  state.ignored_windows.push(window.native().clone());
  detach_container(window.clone().into())?;

  // After detaching the container, flatten any redundant split containers.
  // For example, in the layout V[1 H[2]] where container 1 is detached to
  // become V[H[2]], this will then need to be flattened to V[2].
  for ancestor in ancestors.iter().rev() {
    flatten_child_split_containers(ancestor)?;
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

  if was_focused {
    state.pending_sync.queue_focus_change();
  }

  state.emit_event(WmEvent::WindowUnmanaged {
    unmanaged_id: window.id(),
    #[allow(clippy::cast_possible_wrap, clippy::unnecessary_cast)]
    unmanaged_handle: window.native().id().0 as isize,
  });

  Ok(())
}

use tracing::info;
use wm_common::{try_warn, WindowState};
use wm_platform::NativeWindow;

#[cfg(target_os = "windows")]
use crate::traits::CommonGetters;
use crate::{
  commands::{
    container::set_focused_descendant,
    general::{cancel_window_animation, clear_drag_preview_animation},
    window::update_window_state,
  },
  traits::WindowGetters,
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_window_minimized(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  // Update the window's state to be minimized.
  if let Some(window) = found_window {
    let is_minimized = try_warn!(window.native().is_minimized());

    window.update_native_properties(|properties| {
      properties.is_minimized = is_minimized;
    });

    if is_minimized && window.state() != WindowState::Minimized {
      info!("Window minimized: {window}");

      // Compute same-type focus target *before* transitioning the window
      // to `WindowState::Minimized` so minimizing a tiling window focuses
      // a tiling sibling rather than jumping to an unrelated floating
      // pane.
      let focus_target = state.focus_target_after_removal(&window);

      let window = update_window_state(
        window.clone(),
        WindowState::Minimized,
        state,
        config,
      )?;

      // Clear the drag state and stop any running animation or drag
      // preview overlay, as a window can be minimized while being dragged.
      #[cfg(target_os = "windows")]
      if state
        .active_mouse_control
        .as_ref()
        .is_some_and(|mc| mc.window_id == window.id())
      {
        state.active_mouse_control = None;
        clear_drag_preview_animation();
        state.drag_preview_overlay.hide();
      }
      if window.active_drag().is_some() {
        clear_drag_preview_animation();
        state.drag_preview_overlay.hide();
      }
      cancel_window_animation(window.native().id());
      window.set_active_drag(None);

      // Focus should be reassigned after a window has been minimized.
      if let Some(focus_target) = focus_target {
        set_focused_descendant(&focus_target, None);
        state.pending_sync.queue_focus_change().queue_cursor_jump();
        state.unmanaged_or_minimized_timestamp =
          Some(std::time::Instant::now());
      }
    }
  }

  Ok(())
}

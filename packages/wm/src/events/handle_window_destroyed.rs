use anyhow::Context;
use tracing::info;
use wm_platform::WindowId;

use crate::{
  commands::{
    container::move_container_within_tree, window::unmanage_window,
    workspace::deactivate_workspace,
  },
  traits::{CommonGetters, WindowGetters},
  wm_state::WmState,
};

pub fn handle_window_destroyed(
  native_window_id: WindowId,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let found_window = state
    .windows()
    .into_iter()
    .find(|window| window.native().id() == native_window_id);

  // Unmanage the window if it's currently managed.
  if let Some(window) = found_window {
    let workspace = window.workspace().context("No workspace.")?;

    info!("Window closed: {window}");
    unmanage_window(window, state)?;

    // Destroy parent workspace if window was killed while its workspace
    // was not displayed (e.g. via task manager). Relocate any hidden
    // scratchpads first so they are never orphaned in a detached workspace.
    if !workspace.config().keep_alive
      && !workspace.is_displayed()
      && !workspace
        .children()
        .iter()
        .any(|c| !state.hidden_scratchpads.contains(&c.id()))
    {
      let fallback_ws = workspace
        .monitor()
        .and_then(|m| m.displayed_workspace())
        .filter(|w| w.id() != workspace.id())
        .or_else(|| {
          state
            .workspaces()
            .into_iter()
            .find(|w| w.id() != workspace.id())
        });

      if let Some(dest) = fallback_ws {
        let hidden_children: Vec<_> = workspace
          .children()
          .into_iter()
          .filter(|c| state.hidden_scratchpads.contains(&c.id()))
          .collect();
        for child in hidden_children {
          let _ = move_container_within_tree(
            &child,
            &dest.clone().into(),
            dest.child_count(),
            state,
          );
        }
      }

      deactivate_workspace(workspace, state)?;
    }
  }

  Ok(())
}

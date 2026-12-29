use tracing::info;
use wm_common::{FloatingStateConfig, WindowState, WmEvent};

use crate::{
  commands::{
    container::move_container_within_tree,
    window::{
      set_window_position, update_window_state, WindowPositionTarget,
    },
  },
  models::{Container, Workspace},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Pins or unpins the subject window as sticky so it automatically follows
/// across workspace switches on its monitor (ideal for `PiP` videos, notes,
/// or chat windows).
pub fn toggle_sticky(
  subject_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Ok(window) = subject_container.as_window_container() else {
    return Ok(());
  };

  let floating_defaults =
    &config.value.window_behavior.state_defaults.floating;
  let window_id = window.id();

  if state.sticky_windows.remove(&window_id) {
    window.set_is_sticky(false);

    // Restore configured `shown_on_top` default when unpinning a floating
    // sticky window so it does not remain permanently pinned topmost.
    let updated_window =
      if let WindowState::Floating(floating_cfg) = window.state() {
        if floating_cfg.shown_on_top == floating_defaults.shown_on_top {
          window
        } else {
          update_window_state(
            window,
            WindowState::Floating(FloatingStateConfig {
              shown_on_top: floating_defaults.shown_on_top,
              ..floating_cfg
            }),
            state,
            config,
          )?
        }
      } else {
        window
      };

    info!("Unpinned sticky window: {updated_window}");

    if let Some(workspace) = updated_window.workspace() {
      state.pending_sync.queue_workspace_to_reorder(workspace);
    }
    state
      .pending_sync
      .queue_container_to_redraw(updated_window.clone())
      .queue_focused_effect_update();

    if let Ok(dto) = updated_window.to_dto() {
      state.emit_event(WmEvent::WindowUpdated {
        updated_window: dto,
      });
    }

    return Ok(());
  }

  let was_floating = matches!(window.state(), WindowState::Floating(_));

  // Ensure sticky windows are always-on-top floating windows, including
  // windows that were already floating with `shown_on_top: false`.
  let window = match window.state() {
    WindowState::Floating(cfg) if cfg.shown_on_top => window,
    WindowState::Floating(cfg) => update_window_state(
      window,
      WindowState::Floating(FloatingStateConfig {
        shown_on_top: true,
        ..cfg
      }),
      state,
      config,
    )?,
    _ => {
      let floated = update_window_state(
        window,
        WindowState::Floating(FloatingStateConfig {
          centered: floating_defaults.centered,
          shown_on_top: true,
        }),
        state,
        config,
      )?;

      if !was_floating
        && floating_defaults.centered
        && !floated.has_custom_floating_placement()
      {
        set_window_position(
          floated.clone(),
          &WindowPositionTarget::Centered,
          state,
        )?;
      }

      floated
    }
  };

  window.set_is_sticky(true);
  state.sticky_windows.insert(window.id());
  info!("Pinned sticky window: {window}");

  if let Some(workspace) = window.workspace() {
    state.pending_sync.queue_workspace_to_reorder(workspace);
  }
  state
    .pending_sync
    .queue_container_to_redraw(window.clone())
    .queue_focused_effect_update();

  if let Ok(dto) = window.to_dto() {
    state.emit_event(WmEvent::WindowUpdated {
      updated_window: dto,
    });
  }

  Ok(())
}

/// Moves any visible sticky windows from `from_workspace` onto
/// `to_workspace` during a workspace switch on the same monitor.
pub fn relocate_sticky_windows(
  from_workspace: &Workspace,
  to_workspace: &Workspace,
  state: &mut WmState,
) {
  if from_workspace.id() == to_workspace.id()
    || state.sticky_windows.is_empty()
  {
    return;
  }

  let sticky_children: Vec<Container> = from_workspace
    .children()
    .into_iter()
    .filter(|c| {
      state.sticky_windows.contains(&c.id())
        && !state.hidden_scratchpads.contains(&c.id())
    })
    .collect();

  for child in sticky_children {
    if let Err(err) = move_container_within_tree(
      &child,
      &to_workspace.clone().into(),
      to_workspace.child_count(),
      state,
    ) {
      tracing::warn!("Failed to relocate sticky window: {err}");
    }
  }
}

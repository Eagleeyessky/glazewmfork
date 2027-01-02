// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(
  all(not(debug_assertions), target_os = "windows"),
  windows_subsystem = "windows"
)]
#![warn(clippy::all, clippy::pedantic)]
#![feature(iterator_try_collect)]

#[cfg(target_os = "macos")]
use std::io::IsTerminal;
use std::{env, path::PathBuf, process, time::Duration};

use anyhow::{Context, Error};
use tokio::{process::Command, signal};
use tracing::Level;
use tracing_subscriber::{
  fmt::{self, writer::MakeWriterExt},
  layer::SubscriberExt,
};
use wm_common::{
  AppCommand, InvokeCommand, MouseControlModifier, Verbosity, WmEvent,
};
#[cfg(target_os = "macos")]
use wm_platform::DispatcherExtMacOs;
use wm_platform::{
  subscribe_tab_bar_clicks, Dispatcher, DisplayListener, EventLoop,
  KeybindingListener, MouseControlModifiers, MouseControlsHook,
  MouseEventKind, MouseListener, PlatformEvent, SingleInstance,
  WindowListener,
};

use crate::{
  config_watcher::ConfigWatcher, ipc_server::IpcServer,
  sys_tray::SystemTray, user_config::UserConfig, wm::WindowManager,
};

mod commands;
mod config_watcher;
mod events;
mod ipc_server;
mod models;
mod pending_sync;
mod sys_tray;
mod traits;
mod user_config;
mod wm;
mod wm_state;

#[cfg(test)]
mod test_utils;

/// Main entry point for the application.
///
/// Conditionally starts the WM or runs a CLI command based on the given
/// subcommand.
fn main() -> anyhow::Result<()> {
  let args = std::env::args().collect::<Vec<_>>();
  let app_command = AppCommand::parse_with_default(&args);

  if let AppCommand::Start {
    config_path,
    verbosity,
  } = app_command
  {
    let rt = tokio::runtime::Runtime::new()?;
    let (event_loop, dispatcher) = EventLoop::new()?;

    let task_handle = std::thread::spawn(move || {
      rt.block_on(async {
        let start_res =
          start_wm(config_path, verbosity, &dispatcher).await;

        if let Err(err) = &start_res {
          // If unable to start the WM, the error is fatal and a message
          // dialog is shown.
          tracing::error!("{:?}", err);
          dispatcher.show_error_dialog("Fatal error", &err.to_string());
        }

        if let Err(err) = dispatcher.stop_event_loop() {
          // Forcefully exit the process to ensure the event loop is
          // stopped.
          tracing::error!("Failed to stop event loop gracefully: {}", err);
          process::exit(1);
        }

        start_res
      })
    });

    // Run event loop (blocks until shutdown). This must be on the main
    // thread for macOS compatibility.
    event_loop.run()?;

    // Wait for clean exit of the WM.
    task_handle
      .join()
      .map_err(|_| anyhow::anyhow!("WM worker thread panicked."))?
  } else {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(wm_cli::start(args))
  }
}

#[allow(clippy::too_many_lines)]
async fn start_wm(
  config_path: Option<PathBuf>,
  verbosity: Verbosity,
  dispatcher: &Dispatcher,
) -> anyhow::Result<()> {
  setup_logging(&verbosity)?;

  // Ensure that only one instance of the WM is running.
  let _single_instance = SingleInstance::new()?;

  #[cfg(target_os = "macos")]
  {
    if !dispatcher.has_ax_permission(true) {
      anyhow::bail!(
        "Accessibility permissions are not granted. In System Preferences, \
         go to Privacy & Security > Accessibility and enable GlazeWM."
      );
    }
  }

  // Parse and validate user config.
  let mut config = UserConfig::new(config_path)?;

  // Add application icon to system tray.
  let mut tray = SystemTray::new(&config.path, dispatcher.clone())?;

  let mut wm = WindowManager::new(&mut config, dispatcher.clone())?;

  let mut ipc_server = IpcServer::start().await?;
  wm.state
    .set_subscribed_event_mask(ipc_server.subscribed_event_mask());

  // On Windows, start watcher process for restoring hidden windows on
  // crash. macOS' hidden windows are always accessible.
  #[cfg(target_os = "windows")]
  if let Err(err) = start_watcher_process() {
    tracing::warn!(
      "Failed to start watcher process: {err}{}",
      cfg!(debug_assertions)
        .then_some(".\n Run `cargo build -p wm-watcher` to build it.")
        .unwrap_or_default()
    );
  }

  // On macOS, update the current process' PATH variable so that
  // `shell-exec` can resolve programs defined in the shell's PATH. Skip if
  // running via a terminal.
  #[cfg(target_os = "macos")]
  if !std::io::stdin().is_terminal() {
    update_path_env();
  }

  // On Windows, raw mouse input (`RIDEV_INPUTSINK`) is only needed for
  // `focus_follows_cursor`; modifier + mouse controls use the dedicated
  // click-swallowing `MouseControlsHook` (`WH_MOUSE_LL`).
  let enabled_mouse_events =
    |focus_follows_cursor: bool| -> &'static [MouseEventKind] {
      #[cfg(target_os = "windows")]
      {
        if focus_follows_cursor {
          &[MouseEventKind::Move]
        } else {
          &[]
        }
      }
      #[cfg(not(target_os = "windows"))]
      {
        if focus_follows_cursor {
          &[MouseEventKind::Move, MouseEventKind::LeftButtonUp]
        } else {
          &[MouseEventKind::LeftButtonUp]
        }
      }
    };

  let to_hook_modifiers =
    |modifier: MouseControlModifier| -> MouseControlModifiers {
      match modifier {
        MouseControlModifier::Alt => MouseControlModifiers {
          alt: true,
          ..Default::default()
        },
        MouseControlModifier::Win => MouseControlModifiers {
          win: true,
          ..Default::default()
        },
        MouseControlModifier::CtrlAlt => MouseControlModifiers {
          ctrl: true,
          alt: true,
          ..Default::default()
        },
        MouseControlModifier::AltShift => MouseControlModifiers {
          alt: true,
          shift: true,
          ..Default::default()
        },
      }
    };

  // Start listening for platform events after populating initial state.
  let mut window_listener = WindowListener::new(dispatcher)?;
  let mut display_listener = DisplayListener::new(dispatcher)?;
  let initial_mouse_events =
    enabled_mouse_events(config.value.general.focus_follows_cursor);
  let mut mouse_listener =
    MouseListener::new(initial_mouse_events, dispatcher)?;
  if initial_mouse_events.is_empty() {
    let _ = mouse_listener.enable(false);
  }
  let mut mouse_controls_hook = MouseControlsHook::new(
    config.value.general.mouse_controls.enabled,
    to_hook_modifiers(config.value.general.mouse_controls.modifier),
    dispatcher,
  )?;
  let mut keybinding_listener = KeybindingListener::new(
    &config
      .active_keybinding_configs(&[], false, false)
      .flat_map(|kb| kb.bindings)
      .collect::<Vec<_>>(),
    dispatcher,
  )?;

  // Run user's startup commands.
  if let Err(err) = wm.process_commands(
    &config.value.general.startup_commands.clone(),
    None,
    &mut config,
  ) {
    tracing::error!("{:?}", err);
    dispatcher.show_error_dialog("Non-fatal error", &err.to_string());
  }

  // Create an interval for periodically cleaning up invalid windows.
  let mut cleanup_interval = tokio::time::interval(Duration::from_secs(5));
  cleanup_interval
    .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

  // Automatic debounced config hot-reload watcher (zero directory locks,
  // atomic-save safe across VS Code / Neovim / Notepad++).
  let mut config_watcher =
    ConfigWatcher::new(config.path.clone(), &config.value_str);
  let mut config_poll_interval =
    tokio::time::interval(Duration::from_millis(350));
  config_poll_interval
    .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

  // Native clickable `Tabbed` workspace tab bar event stream.
  let mut tab_bar_clicks = subscribe_tab_bar_clicks();
  let mut last_passthrough_active = wm.state.is_passthrough_active;

  loop {
    let res = tokio::select! {
      _ = signal::ctrl_c() => {
        tracing::info!("Received SIGINT signal.");
        break;
      },
      Some(()) = wm.exit_rx.recv() => {
        tracing::info!("Exiting through WM command.");
        break;
      },
      Some(()) = tray.exit_rx.recv() => {
        tracing::info!("Exiting through system tray.");
        break;
      },
      Some(event) = mouse_listener.next_event() => {
        tracing::debug!("Received mouse event: {:?}", event);
        wm.process_event(PlatformEvent::Mouse(event), &mut config)
      },
      Some(event) = mouse_controls_hook.next_event() => {
        tracing::debug!("Received mouse control event: {:?}", event);
        wm.process_event(PlatformEvent::MouseControl(event), &mut config)
      },
      Some(clicked_native_id) = tab_bar_clicks.recv() => {
        if wm.state.is_paused {
          Ok(())
        } else {
          use crate::traits::CommonGetters;
          let maybe_target = wm
            .state
            .root_container
            .find_window_by_native_id(clicked_native_id)
            .filter(|w| {
              w.is_tiling_window()
                && !wm.state.hidden_scratchpads.contains(&w.id())
                && w.workspace().is_some_and(|ws| {
                  ws.is_displayed() && ws.is_tabbed()
                })
                && (!wm.state.is_focus_synced
                  || wm
                    .state
                    .focused_container()
                    .is_none_or(|focused| focused.id() != w.id()))
            });
          if let Some(window) = maybe_target {
            let prev_ws_name = wm
              .state
              .focused_container()
              .and_then(|c| c.workspace())
              .map(|ws| ws.config().name);
            let ws = window.workspace();
            if let (Some(prev), Some(next_ws)) = (&prev_ws_name, &ws) {
              if *prev != next_ws.config().name {
                wm.state.recent_workspace_name = Some(prev.clone());
              }
            }
            crate::commands::container::set_focused_descendant(
              &window.as_container(),
              None,
            );
            wm.state
              .pending_sync
              .queue_focus_change()
              .queue_focused_effect_update();
            if let Some(workspace) = ws {
              wm.state.pending_sync.queue_workspace_to_reorder(workspace);
            }
            crate::commands::general::platform_sync(&mut wm.state, &config)
          } else {
            Ok(())
          }
        }
      },
      Some(event) = window_listener.next_event() => {
        tracing::debug!("Received window event: {:?}", event);
        wm.process_event(PlatformEvent::Window(event), &mut config)
      },
      Some(()) = display_listener.next_event() => {
        tracing::debug!("Received display settings changed event.");
        wm.process_event(PlatformEvent::DisplaySettingsChanged, &mut config)
      },
      Some(event) = keybinding_listener.next_event() => {
        tracing::debug!("Received keyboard event: {:?}", event);
        wm.process_event(PlatformEvent::Keybinding(event), &mut config)
      }
      _ = cleanup_interval.tick() => {
        if wm.state.is_paused {
          Ok(())
        } else {
          if config.value.general.game_mode.enabled
            && !wm.state.is_game_mode_manual
          {
            let focused_native = wm.state.dispatcher.focused_window().ok();
            wm.state
              .evaluate_passthrough(focused_native.as_ref(), &config);
          }
          wm.state.cleanup_invalid_windows().and_then(|()| {
            if wm.state.pending_sync.has_changes() {
              crate::commands::general::platform_sync(&mut wm.state, &config)
            } else {
              Ok(())
            }
          })
        }
      },
      _ = config_poll_interval.tick() => {
        if !wm.state.is_paused && config.value.general.auto_reload_config {
          if let Some(changed_hash) = config_watcher.poll(std::time::Instant::now()) {
            tracing::info!("Detected config.yaml change on disk; hot-reloading.");
            match wm.process_commands(
              &vec![InvokeCommand::WmReloadConfig],
              None,
              &mut config,
            ) {
              Ok(_) => {
                config_watcher.mark_loaded(&config.value_str);
              }
              Err(err) => {
                // Never pop a blocking `MB_SYSTEMMODAL` dialog during
                // automatic hot-reload (which would freeze the desktop
                // while editing in VS Code / auto-save editors).
                tracing::warn!("Automatic config hot-reload failed: {err}");
                config_watcher.mark_failed_from_disk(changed_hash);
              }
            }
          }
        }
        Ok(())
      },
      Some((
        message,
        client_channels,
        disconnection_tx
      )) = ipc_server.message_rx.recv() => {
        tracing::info!("Received IPC message: {:?}", message);

        if let Err(err) = ipc_server.process_message(
          message,
          &client_channels,
          &disconnection_tx,
          &mut wm,
          &mut config,
        ) {
          tracing::error!("{:?}", err);
        }

        Ok(())
      },
      Some(wm_event) = wm.event_rx.recv() => {
        tracing::debug!("Received WM event: {:?}", wm_event);

        // Re-evaluate Game Mode passthrough on config reload so toggling
        // `general.game_mode` takes effect immediately.
        if matches!(wm_event, WmEvent::UserConfigChanged { .. }) {
          let focused_native = wm.state.dispatcher.focused_window().ok();
          wm.state
            .evaluate_passthrough(focused_native.as_ref(), &config);
        }

        // Update keybinding and mouse listeners on config, binding mode, or
        // pause changes.
        if matches!(
          wm_event,
          WmEvent::UserConfigChanged { .. }
            | WmEvent::BindingModesChanged { .. }
            | WmEvent::PauseChanged { .. }
        ) {
          keybinding_listener.update(
            &config
              .active_keybinding_configs(
                &wm.state.binding_modes,
                wm.state.is_paused,
                wm.state.is_passthrough_active,
              )
              .flat_map(|kb| kb.bindings)
              .collect::<Vec<_>>(),
          );
          last_passthrough_active = wm.state.is_passthrough_active;
        }

        let gm = &config.value.general.game_mode;
        let suppress_ffc =
          wm.state.is_passthrough_active && gm.suppress_focus_follows_cursor;
        let suppress_mouse_ctrl =
          wm.state.is_passthrough_active && gm.suppress_mouse_controls;

        let mut hook_res: anyhow::Result<()> = Ok(());
        if matches!(wm_event, WmEvent::UserConfigChanged { .. }) {
          config_watcher.mark_loaded(&config.value_str);
          let mouse_events = enabled_mouse_events(
            config.value.general.focus_follows_cursor,
          );
          if let Err(err) = mouse_listener.set_enabled_events(mouse_events)
          {
            hook_res = Err(err.into());
          }
          if wm.state.is_paused || suppress_ffc || mouse_events.is_empty() {
            let _ = mouse_listener.enable(false);
          }
          if let Err(err) = mouse_controls_hook.update(
            !wm.state.is_paused
              && !suppress_mouse_ctrl
              && config.value.general.mouse_controls.enabled,
            to_hook_modifiers(config.value.general.mouse_controls.modifier),
          ) {
            hook_res = Err(err.into());
          }
        } else if let WmEvent::PauseChanged { is_paused } = wm_event {
          let mouse_events = enabled_mouse_events(
            config.value.general.focus_follows_cursor,
          );
          let _ = mouse_listener
            .enable(!is_paused && !suppress_ffc && !mouse_events.is_empty());
          if let Err(err) = mouse_controls_hook.update(
            !is_paused
              && !suppress_mouse_ctrl
              && config.value.general.mouse_controls.enabled,
            to_hook_modifiers(config.value.general.mouse_controls.modifier),
          ) {
            hook_res = Err(err.into());
          }
        }

        if let Err(err) = ipc_server.process_event(wm_event) {
          tracing::error!("{:?}", err);
        }

        hook_res
      },
      Some(()) = tray.config_reload_rx.recv() => {
        wm.process_commands(
          &vec![InvokeCommand::WmReloadConfig],
          None,
          &mut config,
        ).map(|_| ())
      },
    };

    // Synchronize keyboard and mouse hooks whenever Game Mode / per-app
    // passthrough transitions on focus change, fullscreen detection, or
    // `wm-toggle-game-mode`.
    if wm.state.is_passthrough_active != last_passthrough_active {
      last_passthrough_active = wm.state.is_passthrough_active;
      keybinding_listener.update(
        &config
          .active_keybinding_configs(
            &wm.state.binding_modes,
            wm.state.is_paused,
            wm.state.is_passthrough_active,
          )
          .flat_map(|kb| kb.bindings)
          .collect::<Vec<_>>(),
      );
      let gm = &config.value.general.game_mode;
      let suppress_ffc =
        wm.state.is_passthrough_active && gm.suppress_focus_follows_cursor;
      let suppress_mouse_ctrl =
        wm.state.is_passthrough_active && gm.suppress_mouse_controls;
      let mouse_events =
        enabled_mouse_events(config.value.general.focus_follows_cursor);
      let _ = mouse_listener.enable(
        !wm.state.is_paused && !suppress_ffc && !mouse_events.is_empty(),
      );
      let _ = mouse_controls_hook.update(
        !wm.state.is_paused
          && !suppress_mouse_ctrl
          && config.value.general.mouse_controls.enabled,
        to_hook_modifiers(config.value.general.mouse_controls.modifier),
      );
    }

    if let Err(err) = res {
      tracing::error!("{:?}", err);
      dispatcher.show_error_dialog("Non-fatal error", &err.to_string());
    }
  }

  tracing::info!("Window manager shutting down.");
  wm.cleanup(&mut config, &mut ipc_server);

  Ok(())
}

/// Initialize logging with the specified verbosity level.
///
/// Error logs are saved to `~/.glzr/glazewm/errors.log`.
fn setup_logging(verbosity: &Verbosity) -> anyhow::Result<()> {
  let error_log_dir = home::home_dir()
    .context("Unable to get home directory.")?
    .join(".glzr/glazewm/");

  let error_writer =
    tracing_appender::rolling::never(error_log_dir, "errors.log");

  let subscriber = tracing_subscriber::registry()
    .with(
      // Output to stdout with specified verbosity level.
      fmt::Layer::new()
        .with_writer(std::io::stdout.with_max_level(verbosity.level())),
    )
    .with(
      // Output to error log file.
      fmt::Layer::new()
        .with_writer(error_writer.with_max_level(Level::ERROR)),
    );

  tracing::subscriber::set_global_default(subscriber)?;

  tracing::info!(
    "Starting WM with log level {:?}.",
    verbosity.level().to_string()
  );

  Ok(())
}

/// Launches watcher binary (Windows-only). This is a separate process that
/// is responsible for restoring hidden windows in case the main WM process
/// crashes.
///
/// This assumes the watcher binary exists in the same directory as the
/// WM binary.
#[allow(unused)]
fn start_watcher_process() -> anyhow::Result<tokio::process::Child, Error>
{
  let watcher_path = env::current_exe()?
    .parent()
    .context("Failed to resolve path to the watcher process.")?
    .join("glazewm-watcher");

  Command::new(&watcher_path)
    .spawn()
    .context("Failed to start watcher process.")
}

/// Updates the current process' PATH by querying the login shell.
///
/// Apps launched outside a terminal (Spotlight, Finder, login items)
/// inherit a PATH that only contains `/usr/bin:/bin:/usr/sbin:/sbin`. This
/// causes `shell-exec` to fail for binaries that aren't in the system
/// PATH.
#[cfg(target_os = "macos")]
fn update_path_env() {
  let shell =
    std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());

  // Use `-l` and `-i` (login + interactive) so that both profile and rc
  // files are sourced.
  let path_var = match std::process::Command::new(&shell)
    .args(["-lic", "printf '%s' \"$PATH\""])
    .output()
  {
    Ok(output) if output.status.success() => {
      String::from_utf8(output.stdout)
        .ok()
        .filter(|path| !path.is_empty())
    }
    _ => None,
  };

  if let Some(path) = path_var {
    std::env::set_var("PATH", path);
  } else {
    tracing::warn!(
      "Failed to query login shell for PATH. Keeping existing PATH."
    );
  }
}

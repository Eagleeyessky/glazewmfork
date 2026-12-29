// The `windows` or `console` subsystem (default is `console`) determines
// whether a console window is spawned on launch, if not already ran
// through a console. The following prevents this additional console window
// in release mode.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![warn(clippy::all, clippy::pedantic)]

use std::{collections::HashSet, time::Duration};

use anyhow::Context;
use wm_common::{
  ClientResponseData, ContainerDto, EventSubscribeData, WindowDto, WmEvent,
};
use wm_ipc_client::IpcClient;
use wm_platform::{
  BackdropStyle, CornerStyle, NativeWindow, NativeWindowWindowsExt,
  OpacityValue,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
  tracing_subscriber::fmt().init();

  // Retry briefly on startup in case watcher launches before IPC binds.
  let mut client = {
    let mut last_err = None;
    let mut connected = None;
    for _ in 0..5 {
      match IpcClient::connect().await {
        Ok(c) => {
          connected = Some(c);
          break;
        }
        Err(err) => {
          last_err = Some(err);
          tokio::time::sleep(Duration::from_millis(200)).await;
        }
      }
    }
    match connected {
      Some(c) => c,
      None => {
        return Err(
          last_err
            .unwrap_or_else(|| anyhow::anyhow!("Failed to connect to IPC.")),
        );
      }
    }
  };

  // Subscribe to manage/unmanage/exit events FIRST, then query initial
  // windows and config so no window created between query and subscribe is
  // missed, and so we know whether `hide_title_bar` needs restoration.
  let sub_data = subscribe_to_window_events(&mut client).await?;
  let restore_title_bars = query_should_restore_title_bars(&mut client).await;

  let mut managed_handles = query_initial_windows(&mut client)
    .await?
    .into_iter()
    .map(|window| window.handle)
    .collect::<HashSet<_>>();

  // Update window handles on window manage/unmanage events.
  let subscribe_res = watch_managed_handles(
    &mut client,
    &sub_data,
    &mut managed_handles,
  )
  .await;

  match subscribe_res {
    Ok(()) => {
      tracing::info!("WM exited successfully. Skipping watcher cleanup.");
    }
    Err(err) => {
      tracing::info!(
        "Running watcher cleanup. WM exited unexpectedly: {}",
        err
      );

      let managed_windows =
        managed_handles.into_iter().map(NativeWindow::from_handle);

      for window in managed_windows {
        let _ = window.set_cloaked(false);

        if let Err(err) = window.show() {
          tracing::warn!("Failed to show window: {:?}", err);
        }

        if restore_title_bars {
          let _ = window.set_title_bar_visibility(true);
        }
        let _ = window.set_taskbar_visibility(true);
        let _ = window.set_border_color(None);
        let _ = window.set_caption_color(None);
        let _ = window.set_text_color(None);
        let _ = window.set_corner_style(&CornerStyle::Default);
        let _ = window.set_backdrop_style(&BackdropStyle::Auto);
        let _ = window.set_transitions_disabled(false);
        let _ =
          window.set_transparency(&OpacityValue::from_alpha(u8::MAX));
      }
    }
  }

  Ok(())
}

async fn query_should_restore_title_bars(client: &mut IpcClient) -> bool {
  let query_message = "query config";
  if client.send(query_message).await.is_err() {
    return false;
  }

  client
    .client_response(query_message)
    .await
    .and_then(|response| match response.data {
      Some(ClientResponseData::Config(data)) => Some(
        data.parsed_config.window_effects.focused_window.hide_title_bar.enabled
          || data
            .parsed_config
            .window_effects
            .other_windows
            .hide_title_bar
            .enabled,
      ),
      _ => None,
    })
    .unwrap_or(false)
}

async fn query_initial_windows(
  client: &mut IpcClient,
) -> anyhow::Result<Vec<WindowDto>> {
  let query_message = "query windows";

  client
    .send(query_message)
    .await
    .context("Failed to send window query command.")?;

  client
    .client_response(query_message)
    .await
    .and_then(|response| match response.data {
      Some(ClientResponseData::Windows(data)) => Some(data),
      _ => None,
    })
    .map(|data| {
      data
        .windows
        .into_iter()
        .filter_map(|container| match container {
          ContainerDto::Window(window) => Some(window),
          _ => None,
        })
        .collect::<Vec<_>>()
    })
    .context("Invalid data in windows query response.")
}

async fn subscribe_to_window_events(
  client: &mut IpcClient,
) -> anyhow::Result<EventSubscribeData> {
  let subscription_message =
    "sub -e window_managed window_unmanaged application_exiting";

  client
    .send(subscription_message)
    .await
    .context("Failed to send subscribe command to IPC server.")?;

  client
    .client_response(subscription_message)
    .await
    .and_then(|response| match response.data {
      Some(ClientResponseData::EventSubscribe(data)) => Some(data),
      _ => None,
    })
    .context("No subscription ID in watcher event subscription.")
}

async fn watch_managed_handles(
  client: &mut IpcClient,
  sub_data: &EventSubscribeData,
  handles: &mut HashSet<isize>,
) -> anyhow::Result<()> {
  loop {
    let event_data = client
      .event_subscription(&sub_data.subscription_id)
      .await
      .and_then(|event| event.data);

    match event_data {
      Some(WmEvent::WindowManaged { managed_window }) => {
        if let ContainerDto::Window(window) = managed_window {
          tracing::info!("Watcher added handle: {}.", window.handle);
          handles.insert(window.handle);
        }
      }
      Some(WmEvent::WindowUnmanaged {
        unmanaged_handle, ..
      }) => {
        tracing::info!("Watcher removed handle: {}.", unmanaged_handle);
        handles.remove(&unmanaged_handle);
      }
      Some(WmEvent::ApplicationExiting) => {
        return Ok(());
      }
      Some(_) => {}
      None => {
        anyhow::bail!("IPC connection closed unexpectedly.")
      }
    }
  }
}

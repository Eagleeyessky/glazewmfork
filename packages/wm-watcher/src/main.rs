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
        return Err(last_err.unwrap_or_else(|| {
          anyhow::anyhow!("Failed to connect to IPC.")
        }));
      }
    }
  };

  // Subscribe to manage/unmanage/update/exit events FIRST, then query
  // initial windows so no window or title-bar state transition between
  // query and subscribe is missed.
  let sub_data = subscribe_to_window_events(&mut client).await?;

  let mut managed_handles = HashSet::new();
  let mut title_bar_hidden_handles = HashSet::new();
  let mut wm_layered_handles = HashSet::new();

  for window in query_initial_windows(&mut client).await? {
    managed_handles.insert(window.handle);
    if window.is_title_bar_hidden {
      title_bar_hidden_handles.insert(window.handle);
    }
    if window.is_wm_layered {
      wm_layered_handles.insert(window.handle);
    }
  }

  // Update window handles, hidden-title-bar, and WM-layered tracking on
  // live events.
  let subscribe_res = watch_managed_handles(
    &mut client,
    &sub_data,
    &mut managed_handles,
    &mut title_bar_hidden_handles,
    &mut wm_layered_handles,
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

      for handle in managed_handles {
        let window = NativeWindow::from_handle(handle);
        let _ = window.set_cloaked(false);

        if let Err(err) = window.show() {
          tracing::warn!("Failed to show window: {:?}", err);
        }

        // Only restore title bars on windows whose title bar was actually
        // hidden by GlazeWM, never adding title bars to natively
        // borderless apps.
        if title_bar_hidden_handles.contains(&handle) {
          let _ = window.set_title_bar_visibility(true);
        }
        let _ = window.set_taskbar_visibility(true);
        let _ = window.set_border_color(None);
        let _ = window.set_caption_color(None);
        let _ = window.set_text_color(None);
        let _ = window.set_corner_style(&CornerStyle::Default);
        let _ = window.set_backdrop_style(&BackdropStyle::Auto);
        let _ = window.set_transitions_disabled(false);
        let _ = window.restore_transparency_and_layered(
          wm_layered_handles.contains(&handle),
        );
      }
    }
  }

  Ok(())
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
    "sub -e window_managed window_unmanaged window_updated application_exiting";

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
  title_bar_hidden_handles: &mut HashSet<isize>,
  wm_layered_handles: &mut HashSet<isize>,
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
          if window.is_title_bar_hidden {
            title_bar_hidden_handles.insert(window.handle);
          } else {
            title_bar_hidden_handles.remove(&window.handle);
          }
          if window.is_wm_layered {
            wm_layered_handles.insert(window.handle);
          } else {
            wm_layered_handles.remove(&window.handle);
          }
        }
      }
      Some(WmEvent::WindowUpdated { updated_window }) => {
        if let ContainerDto::Window(window) = updated_window {
          handles.insert(window.handle);
          if window.is_title_bar_hidden {
            title_bar_hidden_handles.insert(window.handle);
          } else {
            title_bar_hidden_handles.remove(&window.handle);
          }
          if window.is_wm_layered {
            wm_layered_handles.insert(window.handle);
          } else {
            wm_layered_handles.remove(&window.handle);
          }
        }
      }
      Some(WmEvent::WindowUnmanaged {
        unmanaged_handle, ..
      }) => {
        tracing::info!("Watcher removed handle: {}.", unmanaged_handle);
        handles.remove(&unmanaged_handle);
        title_bar_hidden_handles.remove(&unmanaged_handle);
        wm_layered_handles.remove(&unmanaged_handle);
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

use std::{iter, net::SocketAddr};

use anyhow::{bail, Context};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use tokio::{
  net::{TcpListener, TcpStream},
  sync::{broadcast, mpsc},
  task,
};
use tokio_tungstenite::{
  accept_hdr_async,
  tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    Message,
  },
};
use tracing::{info, warn};
use uuid::Uuid;
use wm_common::{
  split_command_args, AppCommand, AppMetadataData, BindingModesData,
  ClientResponseData, ClientResponseMessage, CommandData, ConfigData,
  EventSubscribeData, EventSubscriptionMessage, FocusedData, MonitorsData,
  QueryCommand, ScratchpadStatus, ScratchpadsData, ServerMessage,
  SubscribableEvent, TilingDirectionData, WindowsData, WmEvent,
  WorkspacesData, DEFAULT_IPC_PORT,
};

use crate::{
  traits::{CommonGetters, TilingDirectionGetters},
  user_config::UserConfig,
  wm::WindowManager,
};

pub struct IpcServer {
  abort_handle: task::AbortHandle,
  pub message_rx: mpsc::UnboundedReceiver<(
    String,
    mpsc::UnboundedSender<Message>,
    broadcast::Sender<()>,
  )>,
  _event_rx: broadcast::Receiver<(SubscribableEvent, WmEvent)>,
  event_tx: broadcast::Sender<(SubscribableEvent, WmEvent)>,
  _unsubscribe_rx: broadcast::Receiver<Uuid>,
  unsubscribe_tx: broadcast::Sender<Uuid>,
}

impl IpcServer {
  pub async fn start() -> anyhow::Result<Self> {
    let (message_tx, message_rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = broadcast::channel(256);
    let (unsubscribe_tx, _unsubscribe_rx) = broadcast::channel(64);

    let server_addr = format!("127.0.0.1:{DEFAULT_IPC_PORT}");
    let server = TcpListener::bind(server_addr.clone()).await?;
    info!("IPC server started on: '{}'.", server_addr);

    let task = task::spawn(async move {
      while let Ok((stream, addr)) = server.accept().await {
        let message_tx = message_tx.clone();

        task::spawn(async move {
          if let Err(err) =
            Self::handle_connection(stream, addr, message_tx).await
          {
            warn!("Error handling connection: {}", err);
          }
        });
      }
    });

    Ok(Self {
      abort_handle: task.abort_handle(),
      #[allow(clippy::used_underscore_binding)]
      _event_rx,
      event_tx,
      message_rx,
      unsubscribe_tx,
      #[allow(clippy::used_underscore_binding)]
      _unsubscribe_rx,
    })
  }

  async fn handle_connection(
    stream: TcpStream,
    addr: SocketAddr,
    message_tx: mpsc::UnboundedSender<(
      String,
      mpsc::UnboundedSender<Message>,
      broadcast::Sender<()>,
    )>,
  ) -> anyhow::Result<()> {
    info!("Incoming IPC connection from: {}.", addr);

    #[allow(clippy::result_large_err)]
    let ws_stream = accept_hdr_async(
      stream,
      |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        let origin = req
          .headers()
          .get("origin")
          .and_then(|v| v.to_str().ok());

        if is_allowed_ipc_origin(origin) {
          Ok(resp)
        } else {
          warn!(
            "Rejected WebSocket IPC connection from untrusted Origin: {:?}",
            origin
          );
          let mut err = ErrorResponse::new(Some(
            "Forbidden: untrusted WebSocket Origin.".to_string(),
          ));
          *err.status_mut() = StatusCode::FORBIDDEN;
          Err(err)
        }
      },
    )
    .await
    .context("Error during websocket handshake.")?;

    let (mut outgoing, mut incoming) = ws_stream.split();
    let (response_tx, mut response_rx) = mpsc::unbounded_channel();
    let (disconnection_tx, _) = broadcast::channel(16);

    let res = async {
      loop {
        tokio::select! {
          Some(response) = response_rx.recv() => {
            outgoing.send(response).await?;
          }
          message = incoming.next() => {
            match message {
              Some(Ok(message)) => {
                if message.is_text() || message.is_binary() {
                  message_tx.send((
                    message.to_text()?.to_string(),
                    response_tx.clone(),
                    disconnection_tx.clone(),
                  ))?;
                }
              }
              Some(Err(err)) => bail!("WebSocket error: {}", err),
              None => {
                // WebSocket connection closed.
                break Ok(());
              },
            }
          }
        }
      }
    }
    .await;

    info!("IPC disconnection from: {}.", addr);

    if let Err(err) = disconnection_tx.send(()) {
      warn!("Failed to broadcast disconnection: {}", err);
    }

    res
  }

  pub fn process_message(
    &self,
    message: String,
    response_tx: &mpsc::UnboundedSender<Message>,
    disconnection_tx: &broadcast::Sender<()>,
    wm: &mut WindowManager,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    let tokens = split_command_args(&message);
    let app_command = AppCommand::try_parse_from(
      iter::once("").chain(tokens.iter().map(String::as_str)),
    );

    let response_data =
      app_command
        .map_err(anyhow::Error::msg)
        .and_then(|app_command| {
          self.handle_app_command(
            app_command,
            response_tx,
            disconnection_tx,
            wm,
            config,
          )
        });

    // Respond to the client with the result of the command.
    response_tx
      .send(Self::to_client_response_msg(message, response_data)?)
      .map_err(|err| {
        anyhow::anyhow!("Failed to send response: {}", err)
      })?;

    Ok(())
  }

  #[allow(clippy::too_many_lines)]
  fn handle_app_command(
    &self,
    app_command: AppCommand,
    response_tx: &mpsc::UnboundedSender<Message>,
    disconnection_tx: &broadcast::Sender<()>,
    wm: &mut WindowManager,
    config: &mut UserConfig,
  ) -> anyhow::Result<ClientResponseData> {
    let response_data = match app_command {
      AppCommand::Query { command } => match command {
        QueryCommand::Windows => {
          ClientResponseData::Windows(WindowsData {
            windows: wm
              .state
              .windows()
              .into_iter()
              .map(|window| window.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::Workspaces => {
          ClientResponseData::Workspaces(WorkspacesData {
            workspaces: wm
              .state
              .workspaces()
              .into_iter()
              .map(|workspace| workspace.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::Monitors => {
          ClientResponseData::Monitors(MonitorsData {
            monitors: wm
              .state
              .monitors()
              .into_iter()
              .map(|monitor| monitor.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::Scratchpads => {
          let mut seen = std::collections::HashSet::new();
          let mut scratchpads = Vec::new();

          for cfg in &config.value.scratchpads {
            seen.insert(cfg.name.clone());
            let window_id = wm.state.scratchpads.get(&cfg.name).copied();
            let is_hidden = window_id
              .is_some_and(|id| wm.state.hidden_scratchpads.contains(&id));
            let workspace_name = window_id
              .and_then(|id| wm.state.container_by_id(id))
              .and_then(|c| c.workspace())
              .map(|ws| ws.config().name);

            scratchpads.push(ScratchpadStatus {
              name: cfg.name.clone(),
              window_id,
              is_hidden,
              workspace_name,
            });
          }

          for (name, &window_id) in &wm.state.scratchpads {
            if seen.contains(name) {
              continue;
            }
            let is_hidden = wm.state.hidden_scratchpads.contains(&window_id);
            let workspace_name = wm
              .state
              .container_by_id(window_id)
              .and_then(|c| c.workspace())
              .map(|ws| ws.config().name);

            scratchpads.push(ScratchpadStatus {
              name: name.clone(),
              window_id: Some(window_id),
              is_hidden,
              workspace_name,
            });
          }

          ClientResponseData::Scratchpads(ScratchpadsData { scratchpads })
        }
        QueryCommand::BindingModes => {
          ClientResponseData::BindingModes(BindingModesData {
            binding_modes: wm.state.binding_modes.clone(),
          })
        }
        QueryCommand::Focused => {
          let focused_container = wm
            .state
            .focused_container()
            .context("No focused container.")?;

          ClientResponseData::Focused(FocusedData {
            focused: focused_container.to_dto()?,
          })
        }
        QueryCommand::AppMetadata => {
          ClientResponseData::AppMetadata(AppMetadataData {
            version: env!("VERSION_NUMBER").to_string(),
          })
        }
        QueryCommand::Config => ClientResponseData::Config(ConfigData {
          config_path: config.path.to_string_lossy().into_owned(),
          parsed_config: Box::new(config.value.clone()),
        }),
        QueryCommand::TilingDirection => {
          let direction_container = wm
            .state
            .focused_container()
            .and_then(|focused| focused.direction_container())
            .context("No direction container.")?;

          ClientResponseData::TilingDirection(TilingDirectionData {
            direction_container: direction_container.to_dto()?,
            tiling_direction: direction_container.tiling_direction(),
          })
        }
        QueryCommand::Paused => {
          ClientResponseData::Paused(wm.state.is_paused)
        }
      },
      AppCommand::Command {
        subject_container_id,
        command,
      } => {
        let subject_container_id = wm.process_commands(
          &vec![command],
          subject_container_id,
          config,
        )?;

        ClientResponseData::Command(CommandData {
          subject_container_id,
        })
      }
      AppCommand::Sub { events } => {
        let subscription_id = Uuid::new_v4();
        info!("New event subscription {}: {:?}", subscription_id, events);

        let response_tx = response_tx.clone();
        let mut event_rx = self.event_tx.subscribe();
        let mut unsubscribe_rx = self.unsubscribe_tx.subscribe();
        let mut disconnection_rx = disconnection_tx.subscribe();

        task::spawn(async move {
          loop {
            tokio::select! {
              disconnect_res = disconnection_rx.recv() => {
                match disconnect_res {
                  Ok(())
                  | Err(
                    broadcast::error::RecvError::Closed
                    | broadcast::error::RecvError::Lagged(_),
                  ) => break,
                }
              }
              unsub_res = unsubscribe_rx.recv() => {
                match unsub_res {
                  Ok(id) if id == subscription_id => break,
                  Ok(_) => {}
                  Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(
                      "IPC unsubscribe channel lagged by {} messages for {}.",
                      skipped, subscription_id
                    );
                  }
                  Err(broadcast::error::RecvError::Closed) => break,
                }
              }
              event_res = event_rx.recv() => {
                match event_res {
                  Ok((event_type, event)) => {
                    // Check whether the event is one of the subscribed events.
                    if events.contains(&event_type)
                      || events.contains(&SubscribableEvent::All)
                    {
                      let send_result = Self::to_event_subscription_msg(
                        subscription_id,
                        event,
                      )
                      .and_then(|event_msg| {
                        response_tx
                          .send(event_msg)
                          .map_err(anyhow::Error::from)
                      });

                      if let Err(err) = send_result {
                        warn!("Error emitting WM event: {}", err);
                        break;
                      }
                    }
                  }
                  Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(
                      "IPC subscriber {} lagged by {} events; continuing.",
                      subscription_id, skipped
                    );
                  }
                  Err(broadcast::error::RecvError::Closed) => break,
                }
              }
            }
          }
        });

        ClientResponseData::EventSubscribe(EventSubscribeData {
          subscription_id,
        })
      }
      AppCommand::Unsub { subscription_id } => {
        self
          .unsubscribe_tx
          .send(subscription_id)
          .context("Failed to unsubscribe from event.")?;

        ClientResponseData::EventUnsubscribe
      }
      AppCommand::Start { .. } => bail!("Unsupported IPC command."),
    };

    Ok(response_data)
  }

  fn to_client_response_msg(
    client_message: String,
    response_data: anyhow::Result<ClientResponseData>,
  ) -> anyhow::Result<Message> {
    let error = response_data.as_ref().err().map(ToString::to_string);
    let success = response_data.as_ref().is_ok();

    let message = ServerMessage::ClientResponse(ClientResponseMessage {
      client_message,
      data: response_data.ok(),
      error,
      success,
    });

    let message_json = serde_json::to_string(&message)?;
    Ok(Message::Text(message_json.into()))
  }

  fn to_event_subscription_msg(
    subscription_id: Uuid,
    event: WmEvent,
  ) -> anyhow::Result<Message> {
    let message =
      ServerMessage::EventSubscription(EventSubscriptionMessage {
        data: Some(event),
        error: None,
        subscription_id,
        success: true,
      });

    let message_json = serde_json::to_string(&message)?;
    Ok(Message::Text(message_json.into()))
  }

  pub fn process_event(&mut self, event: WmEvent) -> anyhow::Result<()> {
    let event_type = match event {
      WmEvent::ApplicationExiting => SubscribableEvent::ApplicationExiting,
      WmEvent::BindingModesChanged { .. } => {
        SubscribableEvent::BindingModesChanged
      }
      WmEvent::FocusChanged { .. } => SubscribableEvent::FocusChanged,
      WmEvent::FocusedContainerMoved { .. } => {
        SubscribableEvent::FocusedContainerMoved
      }
      WmEvent::MonitorAdded { .. } => SubscribableEvent::MonitorAdded,
      WmEvent::MonitorUpdated { .. } => SubscribableEvent::MonitorUpdated,
      WmEvent::MonitorRemoved { .. } => SubscribableEvent::MonitorRemoved,
      WmEvent::TilingDirectionChanged { .. } => {
        SubscribableEvent::TilingDirectionChanged
      }
      WmEvent::UserConfigChanged { .. } => {
        SubscribableEvent::UserConfigChanged
      }
      WmEvent::WindowManaged { .. } => SubscribableEvent::WindowManaged,
      WmEvent::WindowTitleChanged { .. } => {
        SubscribableEvent::WindowTitleChanged
      }
      WmEvent::WindowUnmanaged { .. } => {
        SubscribableEvent::WindowUnmanaged
      }
      WmEvent::WindowUpdated { .. } => SubscribableEvent::WindowUpdated,
      WmEvent::WorkspaceActivated { .. } => {
        SubscribableEvent::WorkspaceActivated
      }
      WmEvent::WorkspaceDeactivated { .. } => {
        SubscribableEvent::WorkspaceDeactivated
      }
      WmEvent::WorkspaceUpdated { .. } => {
        SubscribableEvent::WorkspaceUpdated
      }
      WmEvent::PauseChanged { .. } => SubscribableEvent::PauseChanged,
    };

    // Avoid broadcasting when only the internal keeper receiver is active.
    if self.event_tx.receiver_count() <= 1 {
      return Ok(());
    }

    self
      .event_tx
      .send((event_type, event))
      .map_err(|err| anyhow::anyhow!("Failed to send event: {}", err))?;

    Ok(())
  }

  pub fn stop(&self) {
    info!("Shutting down IPC server.");
    self.abort_handle.abort();
  }
}

impl Drop for IpcServer {
  fn drop(&mut self) {
    self.stop();
  }
}

/// Validates the HTTP `Origin` header on incoming localhost WebSocket IPC
/// connections to block Cross-Site WebSocket Hijacking (CSWSH) from
/// arbitrary browser tabs while allowing native clients (`glazewm-cli`,
/// `glazewm-watcher`, YASB) and local desktop widgets (Zebar / Tauri).
pub(crate) fn is_allowed_ipc_origin(origin: Option<&str>) -> bool {
  let Some(raw) = origin else {
    // Native CLI / watcher / IPC clients omit the browser `Origin` header.
    return true;
  };

  let origin = raw.trim().to_ascii_lowercase();
  if origin.is_empty() || origin == "null" {
    return false;
  }

  // Allow desktop shell / Tauri webview schemes used by Zebar and local
  // widgets.
  if origin == "tauri://localhost"
    || origin == "https://tauri.localhost"
    || origin == "http://tauri.localhost"
    || origin == "asset://localhost"
  {
    return true;
  }

  // Allow strictly loopback HTTP(S) origins (exact host match so
  // `https://localhost.evil.com` is rejected).
  let rest = origin
    .strip_prefix("http://")
    .or_else(|| origin.strip_prefix("https://"));

  let Some(authority) = rest else {
    return false;
  };

  // Strip optional path/query if present (browsers omit them, guard anyway).
  let host_port = authority.split('/').next().unwrap_or("");
  if host_port.starts_with("[::1]") {
    return host_port == "[::1]"
      || host_port
        .strip_prefix("[::1]:")
        .is_some_and(|p| p.parse::<u16>().is_ok());
  }

  let (host, port) = match host_port.split_once(':') {
    Some((h, p)) => (h, Some(p)),
    None => (host_port, None),
  };

  let port_ok = port.is_none_or(|p| p.parse::<u16>().is_ok());
  port_ok && (host == "localhost" || host == "127.0.0.1")
}

#[cfg(test)]
mod tests {
  use super::is_allowed_ipc_origin;

  #[test]
  fn allows_native_clients_and_loopback_or_tauri_origins() {
    assert!(is_allowed_ipc_origin(None));
    assert!(is_allowed_ipc_origin(Some("tauri://localhost")));
    assert!(is_allowed_ipc_origin(Some("https://tauri.localhost")));
    assert!(is_allowed_ipc_origin(Some("http://localhost")));
    assert!(is_allowed_ipc_origin(Some("http://localhost:3000")));
    assert!(is_allowed_ipc_origin(Some("https://127.0.0.1:8080")));
    assert!(is_allowed_ipc_origin(Some("http://[::1]:5173")));
  }

  #[test]
  fn rejects_remote_and_spoofed_browser_origins() {
    assert!(!is_allowed_ipc_origin(Some("https://evil.com")));
    assert!(!is_allowed_ipc_origin(Some("https://localhost.evil.com")));
    assert!(!is_allowed_ipc_origin(Some("http://127.0.0.1.evil.com")));
    assert!(!is_allowed_ipc_origin(Some("null")));
    assert!(!is_allowed_ipc_origin(Some("")));
    assert!(!is_allowed_ipc_origin(Some("file:///C:/evil.html")));
  }
}

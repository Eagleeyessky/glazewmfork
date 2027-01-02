use std::{
  collections::HashMap,
  iter,
  net::SocketAddr,
  sync::{
    atomic::{AtomicU32, Ordering},
    Arc, Mutex,
  },
};

use anyhow::{bail, Context};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use tokio::{
  net::{TcpListener, TcpStream},
  sync::{broadcast, mpsc, oneshot, Semaphore},
  task,
};
use tokio_tungstenite::{
  accept_hdr_async_with_config,
  tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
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

/// Bounded outgoing queue for synchronous `ClientResponse` replies, kept
/// completely separate from subscription event queues so high-volume event
/// bursts can never drop a command/query response.
const CLIENT_REPLY_QUEUE_CAPACITY: usize = 128;

/// Bounded outgoing subscription event queue per WebSocket connection so a
/// stalled or suspended client/widget cannot grow WM memory unboundedly.
const CLIENT_EVENT_QUEUE_CAPACITY: usize = 256;

/// Bounded inbound command/query queue feeding the WM event loop so a
/// misbehaving local client cannot grow WM memory unboundedly.
const INBOUND_MESSAGE_QUEUE_CAPACITY: usize = 256;

/// Maximum concurrent local WebSocket IPC connections accepted by the WM.
const MAX_IPC_CONNECTIONS: usize = 64;

/// Maximum WebSocket message payload accepted over IPC (1 MiB).
const MAX_IPC_MESSAGE_BYTES: usize = 1024 * 1024;

/// Maximum single WebSocket frame size accepted over IPC (256 KiB).
const MAX_IPC_FRAME_BYTES: usize = 256 * 1024;

/// Per-connection outbound channels separating high-priority command/query
/// replies from bounded subscription event streams.
#[derive(Clone)]
pub struct ClientChannels {
  pub reply_tx: mpsc::Sender<Message>,
  pub event_tx: mpsc::Sender<Message>,
}

/// Maps a [`SubscribableEvent`] variant to a single bit inside a `u32`
/// interest bitmask so `WmState` can skip recursive `to_dto()` tree
/// serialization whenever no IPC client is subscribed to that event type.
#[must_use]
pub(crate) const fn subscribable_event_bit(
  event: &SubscribableEvent,
) -> u32 {
  match event {
    SubscribableEvent::All => u32::MAX,
    SubscribableEvent::ApplicationExiting => 1 << 0,
    SubscribableEvent::BindingModesChanged => 1 << 1,
    SubscribableEvent::FocusChanged => 1 << 2,
    SubscribableEvent::FocusedContainerMoved => 1 << 3,
    SubscribableEvent::MonitorAdded => 1 << 4,
    SubscribableEvent::MonitorUpdated => 1 << 5,
    SubscribableEvent::MonitorRemoved => 1 << 6,
    SubscribableEvent::TilingDirectionChanged => 1 << 7,
    SubscribableEvent::UserConfigChanged => 1 << 8,
    SubscribableEvent::WindowManaged => 1 << 9,
    SubscribableEvent::WindowTitleChanged => 1 << 10,
    SubscribableEvent::WindowUnmanaged => 1 << 11,
    SubscribableEvent::WindowUpdated => 1 << 12,
    SubscribableEvent::WorkspaceActivated => 1 << 13,
    SubscribableEvent::WorkspaceDeactivated => 1 << 14,
    SubscribableEvent::WorkspaceUpdated => 1 << 15,
    SubscribableEvent::PauseChanged => 1 << 16,
  }
}

fn recompute_event_mask(
  subs: &HashMap<Uuid, (oneshot::Sender<()>, u32)>,
  mask: &AtomicU32,
) {
  let combined = subs.values().fold(0u32, |acc, &(_, bits)| acc | bits);
  mask.store(combined, Ordering::Release);
}

/// Shared map of active subscription IDs to their oneshot cancel channel
/// and subscribed-event bitmask.
type UnsubscribeMap =
  Arc<Mutex<HashMap<Uuid, (oneshot::Sender<()>, u32)>>>;

/// RAII guard that prunes the subscription entry and recomputes the live
/// subscribed-events bitmask whenever a subscription task exits.
struct SubscriptionGuard {
  subscription_id: Uuid,
  subscribed_event_mask: Arc<AtomicU32>,
  unsubscribe_map: UnsubscribeMap,
}

impl Drop for SubscriptionGuard {
  fn drop(&mut self) {
    let mut map = self
      .unsubscribe_map
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.remove(&self.subscription_id);
    recompute_event_mask(&map, &self.subscribed_event_mask);
  }
}

pub struct IpcServer {
  abort_handle: task::AbortHandle,
  pub message_rx:
    mpsc::Receiver<(String, ClientChannels, broadcast::Sender<()>)>,
  _event_rx: broadcast::Receiver<(SubscribableEvent, WmEvent)>,
  event_tx: broadcast::Sender<(SubscribableEvent, WmEvent)>,
  unsubscribe_map: UnsubscribeMap,
  subscribed_event_mask: Arc<AtomicU32>,
}

impl IpcServer {
  pub async fn start() -> anyhow::Result<Self> {
    let (message_tx, message_rx) =
      mpsc::channel(INBOUND_MESSAGE_QUEUE_CAPACITY);
    let (event_tx, _event_rx) = broadcast::channel(256);
    let unsubscribe_map = Arc::new(Mutex::new(HashMap::new()));
    let subscribed_event_mask = Arc::new(AtomicU32::new(0));
    let conn_permits = Arc::new(Semaphore::new(MAX_IPC_CONNECTIONS));

    let server_addr = format!("127.0.0.1:{DEFAULT_IPC_PORT}");
    let server = TcpListener::bind(server_addr.clone()).await?;
    info!("IPC server started on: '{}'.", server_addr);

    let task = task::spawn(async move {
      loop {
        match server.accept().await {
          Ok((stream, addr)) => {
            let Ok(permit) = Arc::clone(&conn_permits).try_acquire_owned()
            else {
              warn!(
                "Rejecting IPC connection from {}: max concurrent connections ({}) reached.",
                addr, MAX_IPC_CONNECTIONS
              );
              drop(stream);
              continue;
            };
            let message_tx = message_tx.clone();

            task::spawn(async move {
              let _permit = permit;
              if let Err(err) =
                Self::handle_connection(stream, addr, message_tx).await
              {
                warn!("Error handling connection: {}", err);
              }
            });
          }
          Err(err) => {
            // Transient OS socket errors (e.g. `WSAECONNRESET`, temporary
            // handle exhaustion) must never terminate the accept loop.
            warn!("Error accepting IPC connection: {}", err);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
          }
        }
      }
    });

    Ok(Self {
      abort_handle: task.abort_handle(),
      #[allow(clippy::used_underscore_binding)]
      _event_rx,
      event_tx,
      message_rx,
      unsubscribe_map,
      subscribed_event_mask,
    })
  }

  /// Returns the shared live event-interest bitmask so `WmState` can skip
  /// recursive `to_dto()` serialization for event types with zero active
  /// IPC subscribers.
  #[must_use]
  pub fn subscribed_event_mask(&self) -> Arc<AtomicU32> {
    Arc::clone(&self.subscribed_event_mask)
  }

  async fn handle_connection(
    stream: TcpStream,
    addr: SocketAddr,
    message_tx: mpsc::Sender<(
      String,
      ClientChannels,
      broadcast::Sender<()>,
    )>,
  ) -> anyhow::Result<()> {
    info!("Incoming IPC connection from: {}.", addr);

    let ws_config = WebSocketConfig::default()
      .max_message_size(Some(MAX_IPC_MESSAGE_BYTES))
      .max_frame_size(Some(MAX_IPC_FRAME_BYTES));

    #[allow(clippy::result_large_err)]
    let ws_stream = accept_hdr_async_with_config(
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
      Some(ws_config),
    )
    .await
    .context("Error during websocket handshake.")?;

    let (mut outgoing, mut incoming) = ws_stream.split();
    let (reply_tx, mut reply_rx) =
      mpsc::channel(CLIENT_REPLY_QUEUE_CAPACITY);
    let (event_tx, mut event_rx) =
      mpsc::channel(CLIENT_EVENT_QUEUE_CAPACITY);
    let channels = ClientChannels { reply_tx, event_tx };
    let (disconnection_tx, _) = broadcast::channel(16);

    let res = async {
      loop {
        tokio::select! {
          biased;
          Some(reply) = reply_rx.recv() => {
            outgoing.send(reply).await?;
          }
          Some(event_msg) = event_rx.recv() => {
            outgoing.send(event_msg).await?;
          }
          message = incoming.next() => {
            match message {
              Some(Ok(message)) => {
                if message.is_text() || message.is_binary() {
                  message_tx
                    .send((
                      message.to_text()?.to_string(),
                      channels.clone(),
                      disconnection_tx.clone(),
                    ))
                    .await?;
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

    // Only broadcast disconnection when active subscriptions exist on this
    // socket (avoids spurious warnings for one-shot CLI queries/commands).
    if disconnection_tx.receiver_count() > 0 {
      let _ = disconnection_tx.send(());
    }

    res
  }

  pub fn process_message(
    &self,
    message: String,
    channels: &ClientChannels,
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
            &channels.event_tx,
            disconnection_tx,
            wm,
            config,
          )
        });

    // Respond to the client on the dedicated reply channel (never starved
    // by subscription event traffic).
    channels
      .reply_tx
      .try_send(Self::to_client_response_msg(message, response_data)?)
      .map_err(|err| {
        anyhow::anyhow!("Failed to send response: {}", err)
      })?;

    Ok(())
  }

  #[allow(clippy::too_many_lines)]
  fn handle_app_command(
    &self,
    app_command: AppCommand,
    response_tx: &mpsc::Sender<Message>,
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
            let is_hidden =
              wm.state.hidden_scratchpads.contains(&window_id);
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
        let mut disconnection_rx = disconnection_tx.subscribe();
        let (unsub_tx, mut unsub_rx) = oneshot::channel::<()>();
        let event_bits = events
          .iter()
          .fold(0u32, |acc, ev| acc | subscribable_event_bit(ev));

        {
          let mut map = self
            .unsubscribe_map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
          map.insert(subscription_id, (unsub_tx, event_bits));
          recompute_event_mask(&map, &self.subscribed_event_mask);
        }

        let guard = SubscriptionGuard {
          subscription_id,
          subscribed_event_mask: Arc::clone(&self.subscribed_event_mask),
          unsubscribe_map: Arc::clone(&self.unsubscribe_map),
        };

        task::spawn(async move {
          let _guard = guard;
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
              _ = &mut unsub_rx => {
                break;
              }
              event_res = event_rx.recv() => {
                match event_res {
                  Ok((event_type, event)) => {
                    // Check whether the event is one of the subscribed events.
                    if events.contains(&event_type)
                      || events.contains(&SubscribableEvent::All)
                    {
                      match Self::to_event_subscription_msg(
                        subscription_id,
                        event,
                      ) {
                        Ok(event_msg) => {
                          match response_tx.try_send(event_msg) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                              warn!(
                                "IPC client queue full for subscription {}; dropping event.",
                                subscription_id
                              );
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                              break;
                            }
                          }
                        }
                        Err(err) => {
                          warn!("Error serializing WM event: {}", err);
                          break;
                        }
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
        let removed = {
          let mut map = self
            .unsubscribe_map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
          let entry = map.remove(&subscription_id);
          recompute_event_mask(&map, &self.subscribed_event_mask);
          entry
        };
        if let Some((unsub_tx, _)) = removed {
          let _ = unsub_tx.send(());
        }

        ClientResponseData::EventUnsubscribe
      }
      AppCommand::Start { .. }
      | AppCommand::ValidateConfig { .. }
      | AppCommand::Doctor { .. }
      | AppCommand::InspectWindow => bail!("Unsupported IPC command."),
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

  // Strip optional path/query if present (browsers omit them, guard
  // anyway).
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

  #[test]
  fn subscribable_event_bits_are_unique_powers_of_two_and_all_is_full_mask(
  ) {
    use wm_common::SubscribableEvent;

    use super::subscribable_event_bit;

    assert_eq!(subscribable_event_bit(&SubscribableEvent::All), u32::MAX);

    let variants = [
      SubscribableEvent::ApplicationExiting,
      SubscribableEvent::BindingModesChanged,
      SubscribableEvent::FocusChanged,
      SubscribableEvent::FocusedContainerMoved,
      SubscribableEvent::MonitorAdded,
      SubscribableEvent::MonitorUpdated,
      SubscribableEvent::MonitorRemoved,
      SubscribableEvent::TilingDirectionChanged,
      SubscribableEvent::UserConfigChanged,
      SubscribableEvent::WindowManaged,
      SubscribableEvent::WindowTitleChanged,
      SubscribableEvent::WindowUnmanaged,
      SubscribableEvent::WindowUpdated,
      SubscribableEvent::WorkspaceActivated,
      SubscribableEvent::WorkspaceDeactivated,
      SubscribableEvent::WorkspaceUpdated,
      SubscribableEvent::PauseChanged,
    ];

    let mut seen = 0u32;
    for ev in &variants {
      let bit = subscribable_event_bit(ev);
      assert_eq!(bit.count_ones(), 1, "expected single bit for {ev:?}");
      assert_eq!(seen & bit, 0, "duplicate bit for {ev:?}");
      seen |= bit;
    }
    assert_eq!(seen.count_ones() as usize, variants.len());
  }

  #[test]
  fn recompute_event_mask_combines_and_clears_subscription_bits() {
    use std::{
      collections::HashMap,
      sync::atomic::{AtomicU32, Ordering},
    };

    use tokio::sync::oneshot;
    use uuid::Uuid;
    use wm_common::SubscribableEvent;

    use super::{recompute_event_mask, subscribable_event_bit};

    let mask = AtomicU32::new(0);
    let mut subs = HashMap::new();
    let id1 = Uuid::new_v4();
    let id2 = Uuid::new_v4();
    let b1 = subscribable_event_bit(&SubscribableEvent::FocusChanged);
    let b2 = subscribable_event_bit(&SubscribableEvent::WindowUpdated);

    subs.insert(id1, (oneshot::channel().0, b1));
    subs.insert(id2, (oneshot::channel().0, b2));
    recompute_event_mask(&subs, &mask);
    assert_eq!(mask.load(Ordering::Acquire), b1 | b2);

    subs.remove(&id1);
    recompute_event_mask(&subs, &mask);
    assert_eq!(mask.load(Ordering::Acquire), b2);

    subs.clear();
    recompute_event_mask(&subs, &mask);
    assert_eq!(mask.load(Ordering::Acquire), 0);
  }
}

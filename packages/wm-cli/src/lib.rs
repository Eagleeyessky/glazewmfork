#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::missing_errors_doc)]

use anyhow::Context;
use wm_common::ClientResponseData;
use wm_ipc_client::IpcClient;

pub async fn start(args: Vec<String>) -> anyhow::Result<()> {
  let mut client = IpcClient::connect().await?;

  // Preserve arguments containing whitespace using quotes so the IPC
  // server's quote-aware command tokenizer parses them cleanly.
  let message = args[1..]
    .iter()
    .map(|arg| {
      if arg.chars().any(char::is_whitespace) || arg.is_empty() {
        format!("\"{}\"", arg.replace('"', "\\\""))
      } else {
        arg.clone()
      }
    })
    .collect::<Vec<_>>()
    .join(" ");

  client
    .send(&message)
    .await
    .context("Failed to send command to IPC server.")?;

  let client_response = client
    .client_response(&message)
    .await
    .context("Failed to receive response from IPC server.")?;

  if let Some(ClientResponseData::EventSubscribe(data)) =
    client_response.data
  {
    // For event subscriptions, omit the initial response message and
    // continuously output subsequent event messages.
    loop {
      let event_subscription = client
        .event_subscription(&data.subscription_id)
        .await
        .context("Failed to receive response from IPC server.")?;

      println!("{}", serde_json::to_string(&event_subscription)?);
    }
  }

  // For all other messages, output and exit when the first response
  // message is received.
  println!("{}", serde_json::to_string(&client_response)?);
  if !client_response.success {
    anyhow::bail!(
      "{}",
      client_response
        .error
        .unwrap_or_else(|| "Command failed.".to_string())
    );
  }

  Ok(())
}

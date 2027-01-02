#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::missing_errors_doc)]

use std::{env, fs, path::PathBuf};

use anyhow::Context;
use wm_common::{
  validate_parsed_config, AppCommand, ClientResponseData, ContainerDto,
  ParsedConfig,
};
use wm_ipc_client::IpcClient;

pub async fn start(args: Vec<String>) -> anyhow::Result<()> {
  // Handle local diagnostic/inspection subcommands before opening a raw
  // pass-through IPC session.
  if let Ok(parsed) = <AppCommand as clap::Parser>::try_parse_from(&args) {
    match parsed {
      AppCommand::ValidateConfig { config_path } => {
        return run_validate_config(config_path);
      }
      AppCommand::Doctor { config_path } => {
        return run_doctor(config_path).await;
      }
      AppCommand::InspectWindow => {
        return run_inspect_window().await;
      }
      _ => {}
    }
  }

  let mut client = IpcClient::connect().await?;

  // Preserve arguments containing whitespace or quotes using proper
  // backslash-escaping rules so paths ending in `\` and quoted values
  // survive the IPC server's quote-aware command tokenizer cleanly.
  let message = args[1..]
    .iter()
    .map(|arg| quote_ipc_arg(arg))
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

/// Resolves the active config file path using explicit CLI override,
/// `GLAZEWM_CONFIG_PATH`, or `~/.glzr/glazewm/config.yaml`.
fn resolve_config_path(
  explicit: Option<PathBuf>,
) -> anyhow::Result<PathBuf> {
  if let Some(path) = explicit {
    return Ok(path);
  }
  if let Ok(env_path) = env::var("GLAZEWM_CONFIG_PATH") {
    if !env_path.trim().is_empty() {
      return Ok(PathBuf::from(env_path));
    }
  }
  Ok(
    home::home_dir()
      .context("Unable to determine user home directory.")?
      .join(".glzr/glazewm/config.yaml"),
  )
}

/// Validates a `config.yaml` file (syntax, `include_rules`, and semantic
/// checks) without requiring a running WM instance.
fn run_validate_config(
  config_path: Option<PathBuf>,
) -> anyhow::Result<()> {
  let path = resolve_config_path(config_path)?;
  if !path.exists() {
    anyhow::bail!("Config file not found: {}", path.display());
  }

  let raw = fs::read_to_string(&path)
    .with_context(|| format!("Failed to read {}.", path.display()))?;
  let parsed: ParsedConfig =
    serde_yaml::from_str(&raw).with_context(|| {
      format!("YAML syntax/schema error in {}.", path.display())
    })?;

  let warnings = validate_parsed_config(&parsed, path.parent());
  println!("Config path: {}", path.display());
  println!(
    "Parsed OK: {} workspaces, {} keybindings, {} window rules, {} scratchpads, layout={:?}",
    parsed.workspaces.len(),
    parsed.keybindings.len(),
    parsed.window_rules.len(),
    parsed.scratchpads.len(),
    parsed.window_behavior.layout,
  );

  if warnings.is_empty() {
    println!("Status: OK (0 warnings).");
  } else {
    println!("Warnings ({}):", warnings.len());
    for warning in &warnings {
      println!("  - {warning}");
    }
  }

  Ok(())
}

/// Runs comprehensive local diagnostics covering config validity, live IPC
/// state, Windows elevation/UIPI privilege level, and key feature flags.
#[allow(clippy::too_many_lines)]
async fn run_doctor(config_path: Option<PathBuf>) -> anyhow::Result<()> {
  println!("GlazeWM Doctor");
  println!("==============");

  // 1. Config check.
  match resolve_config_path(config_path) {
    Ok(path) if path.exists() => match fs::read_to_string(&path) {
      Ok(raw) => match serde_yaml::from_str::<ParsedConfig>(&raw) {
        Ok(parsed) => {
          let warnings = validate_parsed_config(&parsed, path.parent());
          println!("[OK]   Config parsed: {}", path.display());
          println!(
            "       Layout: {:?} | Animations: {} ({:?}) | Mouse controls: {} | Game mode: {} | Overlay border: {}",
            parsed.window_behavior.layout,
            parsed.animations.enabled,
            parsed.animations.easing,
            parsed.general.mouse_controls.enabled,
            parsed.general.game_mode.enabled,
            parsed.window_effects.focused_window.border.use_overlay,
          );
          if warnings.is_empty() {
            println!("[OK]   Config semantic validation: 0 warnings");
          } else {
            println!(
              "[WARN] Config semantic validation: {} warning(s)",
              warnings.len()
            );
            for w in warnings {
              println!("       - {w}");
            }
          }
        }
        Err(err) => {
          println!(
            "[FAIL] Config parse error in {}: {err}",
            path.display()
          );
        }
      },
      Err(err) => {
        println!("[FAIL] Could not read {}: {err}", path.display());
      }
    },
    Ok(path) => {
      println!(
        "[WARN] Config file not found at {} (will be created on first launch).",
        path.display()
      );
    }
    Err(err) => println!("[FAIL] Config path resolution failed: {err}"),
  }

  // 2. Live IPC check.
  match IpcClient::connect().await {
    Ok(mut client) => {
      println!("[OK]   IPC connected (127.0.0.1:6123)");
      let _ = client.send("query app-metadata").await;
      if let Some(resp) =
        client.client_response("query app-metadata").await
      {
        if let Some(ClientResponseData::AppMetadata(meta)) = resp.data {
          println!("       Running WM version: {}", meta.version);
        }
      }
      let _ = client.send("query monitors").await;
      let monitors_count = client
        .client_response("query monitors")
        .await
        .and_then(|r| match r.data {
          Some(ClientResponseData::Monitors(m)) => Some(m.monitors.len()),
          _ => None,
        });
      let _ = client.send("query windows").await;
      let windows_count = client
        .client_response("query windows")
        .await
        .and_then(|r| match r.data {
          Some(ClientResponseData::Windows(w)) => Some(w.windows.len()),
          _ => None,
        });
      if let (Some(m), Some(w)) = (monitors_count, windows_count) {
        println!("       Active monitors: {m} | Managed windows: {w}");
      }
    }
    Err(err) => {
      println!(
        "[INFO] IPC not reachable (GlazeWM may not be running): {err}"
      );
    }
  }

  // 3. Windows elevation / UIPI diagnostic.
  #[cfg(target_os = "windows")]
  {
    let is_elevated = std::process::Command::new("whoami")
      .arg("/groups")
      .output()
      .is_ok_and(|out| {
        String::from_utf8_lossy(&out.stdout).contains("S-1-16-12288")
      });
    if is_elevated {
      println!(
        "[OK]   Process privilege: Elevated (High integrity — can tile Admin windows)"
      );
    } else {
      println!(
        "[INFO] Process privilege: Standard user (UIPI blocks tiling Admin apps like Task Manager; reinstall with `--elevated` to enable Task Scheduler launch)"
      );
    }
  }

  Ok(())
}

/// Queries the currently focused window via IPC and prints ready-to-paste
/// `window_rules` and `game_mode.passthrough_processes` YAML snippets.
async fn run_inspect_window() -> anyhow::Result<()> {
  let mut client = IpcClient::connect()
    .await
    .context("Failed to connect to running GlazeWM IPC server.")?;

  let query = "query focused";
  client.send(query).await?;
  let resp = client
    .client_response(query)
    .await
    .context("Failed to receive response for `query focused`.")?;

  let Some(ClientResponseData::Focused(focused_data)) = resp.data else {
    anyhow::bail!("Unexpected IPC response for `query focused`.");
  };

  match focused_data.focused {
    ContainerDto::Window(w) => {
      println!("Focused Window");
      println!("==============");
      println!("  Process : {}", w.process_name);
      #[cfg(target_os = "windows")]
      println!("  Class   : {}", w.class_name);
      println!("  Title   : {}", w.title);
      println!("  State   : {:?}", w.state);
      println!("  Handle  : 0x{:X} ({})", w.handle, w.handle);
      println!("  ID      : {}", w.id);
      println!("  Sticky  : {}", w.is_sticky);
      println!();
      println!("# Paste into `window_rules:` to FLOAT this app:");
      println!("- commands: ['set-floating']");
      println!("  match:");
      println!(
        "    - window_process: {{ equals: '{}' }}",
        escape_yaml_single(&w.process_name)
      );
      #[cfg(target_os = "windows")]
      println!(
        "      window_class: {{ equals: '{}' }}",
        escape_yaml_single(&w.class_name)
      );
      println!();
      println!("# Paste into `window_rules:` to IGNORE this app:");
      println!("- commands: ['ignore']");
      println!("  match:");
      println!(
        "    - window_process: {{ equals: '{}' }}",
        escape_yaml_single(&w.process_name)
      );
      println!();
      println!(
        "# Or paste into `general.game_mode.passthrough_processes:`:"
      );
      println!("  - '{}'", escape_yaml_single(&w.process_name));
    }
    other => {
      println!(
        "Focused container is not a window (currently focused: {other:?}). Focus an app window and re-run `glazewm inspect-window`."
      );
    }
  }

  Ok(())
}

fn escape_yaml_single(s: &str) -> String {
  s.replace('\'', "''")
}

/// Quotes a single CLI argument using Windows `CommandLineToArgvW`-style
/// backslash escaping so paths ending in `\` and embedded quotes
/// round-trip through the IPC server's tokenizer.
fn quote_ipc_arg(arg: &str) -> String {
  if !arg.is_empty() && !arg.chars().any(|c| c.is_whitespace() || c == '"')
  {
    return arg.to_string();
  }

  let mut out = String::with_capacity(arg.len() + 2);
  out.push('"');
  let mut pending_backslashes = 0usize;
  for ch in arg.chars() {
    match ch {
      '\\' => pending_backslashes += 1,
      '"' => {
        for _ in 0..=(pending_backslashes * 2) {
          out.push('\\');
        }
        out.push('"');
        pending_backslashes = 0;
      }
      _ => {
        for _ in 0..pending_backslashes {
          out.push('\\');
        }
        pending_backslashes = 0;
        out.push(ch);
      }
    }
  }
  for _ in 0..(pending_backslashes * 2) {
    out.push('\\');
  }
  out.push('"');
  out
}

#[cfg(test)]
mod tests {
  use super::quote_ipc_arg;

  #[test]
  fn quote_ipc_arg_handles_trailing_backslashes_and_quotes() {
    assert_eq!(quote_ipc_arg("plain"), "plain");
    assert_eq!(quote_ipc_arg(""), "\"\"");
    assert_eq!(
      quote_ipc_arg(r"C:\Program Files\"),
      r#""C:\Program Files\\""#
    );
    assert_eq!(quote_ipc_arg(r#"say "hi""#), r#""say \"hi\"""#);
    assert_eq!(quote_ipc_arg(r#"a\"b"#), r#""a\\\"b""#);
  }
}

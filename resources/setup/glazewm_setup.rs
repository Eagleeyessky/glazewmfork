#![windows_subsystem = "windows"]

use std::{
  env, fs,
  os::windows::process::CommandExt,
  path::{Path, PathBuf},
  process::{Command, Stdio},
  thread,
  time::Duration,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MB_OK: u32 = 0x0000_0000;
const MB_YESNO: u32 = 0x0000_0004;
const MB_ICONINFORMATION: u32 = 0x0000_0040;
const MB_ICONQUESTION: u32 = 0x0000_0020;
const MB_ICONERROR: u32 = 0x0000_0010;
const IDYES: i32 = 6;

const WM_SETTINGCHANGE: u32 = 0x001A;
const HWND_BROADCAST: isize = 0xFFFF;
const SMTO_ABORTIFHUNG: u32 = 0x0002;

const VERSION: &str = match option_env!("GLAZEWM_SETUP_VERSION") {
  Some(v) => v,
  None => "3.14.0",
};

const GLAZEWM_EXE: &[u8] = include_bytes!(env!("GLAZEWM_BIN_PATH"));
const GLAZEWM_CLI_EXE: &[u8] = include_bytes!(env!("GLAZEWM_CLI_BIN_PATH"));
const GLAZEWM_WATCHER_EXE: &[u8] =
  include_bytes!(env!("GLAZEWM_WATCHER_BIN_PATH"));
const SAMPLE_CONFIG: &[u8] = include_bytes!(env!("GLAZEWM_CONFIG_PATH"));
const ICON_ICO: &[u8] = include_bytes!(env!("GLAZEWM_ICON_PATH"));

#[link(name = "user32")]
extern "system" {
  fn MessageBoxW(
    hwnd: isize,
    text: *const u16,
    caption: *const u16,
    utype: u32,
  ) -> i32;

  fn SendMessageTimeoutW(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
    fu_flags: u32,
    u_timeout: u32,
    lpdw_result: *mut usize,
  ) -> isize;
}

fn to_wide(s: &str) -> Vec<u16> {
  s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn msg_box(title: &str, text: &str, flags: u32) -> i32 {
  let w_title = to_wide(title);
  let w_text = to_wide(text);
  unsafe { MessageBoxW(0, w_text.as_ptr(), w_title.as_ptr(), flags) }
}

fn broadcast_env_change() {
  let env_str = to_wide("Environment");
  let mut result: usize = 0;
  unsafe {
    let _ = SendMessageTimeoutW(
      HWND_BROADCAST,
      WM_SETTINGCHANGE,
      0,
      env_str.as_ptr() as isize,
      SMTO_ABORTIFHUNG,
      3000,
      &mut result,
    );
  }
}

fn run_hidden(program: &str, args: &[&str]) -> bool {
  Command::new(program)
    .args(args)
    .creation_flags(CREATE_NO_WINDOW)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .map(|s| s.success())
    .unwrap_or(false)
}

fn run_ps(script: &str) -> bool {
  run_hidden(
    "powershell.exe",
    &[
      "-NoProfile",
      "-NonInteractive",
      "-ExecutionPolicy",
      "Bypass",
      "-Command",
      script,
    ],
  )
}

fn ps_escape(s: &str) -> String {
  s.replace('\'', "''")
}

fn is_process_running(image_name: &str) -> bool {
  Command::new("tasklist.exe")
    .args(["/NH", "/FI", &format!("IMAGENAME eq {image_name}")])
    .creation_flags(CREATE_NO_WINDOW)
    .stdin(Stdio::null())
    .stderr(Stdio::null())
    .output()
    .ok()
    .map(|out| {
      let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
      text.contains(&image_name.to_ascii_lowercase())
    })
    .unwrap_or(false)
}

/// Gracefully exits any running `glazewm.exe` via IPC (`wm-exit`) so
/// `WmState::drop()` uncloaks all inactive workspaces, restores hidden
/// scratchpads, and restores taskbar tabs/title bars before upgrading or
/// uninstalling. Falls back to `taskkill /F` only if the process is hung,
/// leaving `glazewm-watcher.exe` alive briefly so crash recovery can still
/// restore hidden windows if needed.
fn stop_running_glazewm(install_dir: &Path) {
  if !is_process_running("glazewm.exe") {
    if is_process_running("glazewm-watcher.exe") {
      let _ = run_hidden("taskkill.exe", &["/F", "/IM", "glazewm-watcher.exe"]);
      thread::sleep(Duration::from_millis(200));
    }
    return;
  }

  let cli_candidates = [
    install_dir.join("glazewm-cli.exe"),
    install_dir.join("cli").join("glazewm.exe"),
  ];
  let mut sent_graceful = false;
  for candidate in &cli_candidates {
    if candidate.exists() {
      let _ = Command::new(candidate)
        .args(["command", "wm-exit"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
      sent_graceful = true;
      break;
    }
  }
  if !sent_graceful {
    let _ = run_hidden("glazewm.exe", &["command", "wm-exit"]);
  }

  for _ in 0..12 {
    if !is_process_running("glazewm.exe") {
      break;
    }
    thread::sleep(Duration::from_millis(200));
  }

  if is_process_running("glazewm.exe") {
    let _ = run_hidden("taskkill.exe", &["/F", "/IM", "glazewm.exe"]);
    // Give `glazewm-watcher.exe` a brief window to restore cloaked windows.
    thread::sleep(Duration::from_millis(600));
  }

  if is_process_running("glazewm-watcher.exe") {
    let _ = run_hidden("taskkill.exe", &["/F", "/IM", "glazewm-watcher.exe"]);
    thread::sleep(Duration::from_millis(200));
  }
}

fn write_file_with_retry(path: &Path, bytes: &[u8]) -> Result<(), String> {
  if let Some(parent) = path.parent() {
    fs::create_dir_all(parent)
      .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
  }
  let mut last_err = String::new();
  for _ in 0..8 {
    match fs::write(path, bytes) {
      Ok(()) => return Ok(()),
      Err(e) => {
        last_err = format!("Failed to write {}: {e}", path.display());
        thread::sleep(Duration::from_millis(250));
      }
    }
  }
  Err(last_err)
}

fn default_install_dir() -> Result<PathBuf, String> {
  let local_app_data = env::var("LOCALAPPDATA")
    .map_err(|_| "LOCALAPPDATA environment variable is not set.".to_string())?;
  Ok(PathBuf::from(local_app_data)
    .join("Programs")
    .join("GlazeWM"))
}

fn start_menu_shortcut_path() -> Option<PathBuf> {
  env::var("APPDATA").ok().map(|appdata| {
    PathBuf::from(appdata)
      .join("Microsoft")
      .join("Windows")
      .join("Start Menu")
      .join("Programs")
      .join("GlazeWM.lnk")
  })
}

fn desktop_shortcut_path() -> Option<PathBuf> {
  env::var("USERPROFILE")
    .ok()
    .map(|home| PathBuf::from(home).join("Desktop").join("GlazeWM.lnk"))
}

fn create_shortcut(
  lnk_path: &Path,
  target_exe: &Path,
  working_dir: &Path,
  icon_path: &Path,
) {
  let script = format!(
    "$ws = New-Object -ComObject WScript.Shell; \
     $sc = $ws.CreateShortcut('{}'); \
     $sc.TargetPath = '{}'; \
     $sc.WorkingDirectory = '{}'; \
     $sc.IconLocation = '{}'; \
     $sc.Description = 'GlazeWM Tiling Window Manager'; \
     $sc.Save()",
    ps_escape(&lnk_path.display().to_string()),
    ps_escape(&target_exe.display().to_string()),
    ps_escape(&working_dir.display().to_string()),
    ps_escape(&icon_path.display().to_string()),
  );
  let _ = run_ps(&script);
}

/// Updates `HKCU\Environment\Path` while strictly preserving `REG_EXPAND_SZ`
/// and unexpanded `%VAR%` references (never flattening them via
/// `[Environment]::SetEnvironmentVariable`).
fn update_user_path(cli_dir: &Path, add: bool) {
  let target = cli_dir.display().to_string();
  let script = if add {
    format!(
      "$target = '{}'; \
       $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); \
       try {{ \
         $raw = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames); \
         $parts = @(); \
         if ($raw) {{ $parts = $raw.Split(';') | Where-Object {{ $_ -ne '' }} }}; \
         $exists = $parts | Where-Object {{ $_.TrimEnd('\\') -ieq $target.TrimEnd('\\') }}; \
         if (-not $exists) {{ \
           $newVal = (@($parts) + @($target)) -join ';'; \
           $key.SetValue('Path', $newVal, [Microsoft.Win32.RegistryValueKind]::ExpandString) \
         }} \
       }} finally {{ if ($key) {{ $key.Close() }} }}",
      ps_escape(&target)
    )
  } else {
    format!(
      "$target = '{}'; \
       $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); \
       try {{ \
         $raw = $key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames); \
         if ($raw) {{ \
           $parts = $raw.Split(';') | Where-Object {{ $_ -ne '' -and $_.TrimEnd('\\') -ine $target.TrimEnd('\\') }}; \
           $key.SetValue('Path', ($parts -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString) \
         }} \
       }} finally {{ if ($key) {{ $key.Close() }} }}",
      ps_escape(&target)
    )
  };
  let _ = run_ps(&script);
  broadcast_env_change();
}

fn register_uninstall(install_dir: &Path, uninstall_exe: &Path, icon_path: &Path) {
  let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\GlazeWM";
  let install_str = install_dir.display().to_string();
  let uninstall_cmd = format!(
    "\"{}\" --uninstall --dir \"{}\"",
    uninstall_exe.display(),
    install_str
  );
  let quiet_cmd = format!(
    "\"{}\" --uninstall --silent --dir \"{}\"",
    uninstall_exe.display(),
    install_str
  );
  let icon_str = icon_path.display().to_string();
  let display_name = format!("GlazeWM {VERSION}");

  let entries: [(&str, &str, &str); 9] = [
    ("DisplayName", "REG_SZ", &display_name),
    ("DisplayVersion", "REG_SZ", VERSION),
    ("Publisher", "REG_SZ", "Eagleeyessky (glazewmfork)"),
    ("InstallLocation", "REG_SZ", &install_str),
    ("DisplayIcon", "REG_SZ", &icon_str),
    ("UninstallString", "REG_SZ", &uninstall_cmd),
    ("QuietUninstallString", "REG_SZ", &quiet_cmd),
    ("NoModify", "REG_DWORD", "1"),
    ("NoRepair", "REG_DWORD", "1"),
  ];

  for (name, reg_type, val) in entries {
    let _ = run_hidden(
      "reg.exe",
      &["add", key, "/v", name, "/t", reg_type, "/d", val, "/f"],
    );
  }
}

fn set_startup_entry(exe_path: &Path, enabled: bool) {
  let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
  if enabled {
    let val = format!("\"{}\"", exe_path.display());
    let _ = run_hidden(
      "reg.exe",
      &["add", key, "/v", "GlazeWM", "/t", "REG_SZ", "/d", &val, "/f"],
    );
  } else {
    let _ = run_hidden("reg.exe", &["delete", key, "/v", "GlazeWM", "/f"]);
  }
}

fn perform_install(
  install_dir: &Path,
  enable_startup: bool,
  elevated_startup: bool,
  create_desktop: bool,
  launch_after: bool,
) -> Result<(), String> {
  stop_running_glazewm(install_dir);

  fs::create_dir_all(install_dir)
    .map_err(|e| format!("Failed to create install folder: {e}"))?;

  let exe_path = install_dir.join("glazewm.exe");
  let watcher_path = install_dir.join("glazewm-watcher.exe");
  let cli_direct_path = install_dir.join("glazewm-cli.exe");
  let cli_dir = install_dir.join("cli");
  let cli_alias_path = cli_dir.join("glazewm.exe");
  let icon_path = install_dir.join("icon.ico");
  let uninstall_exe = install_dir.join("uninstall.exe");

  write_file_with_retry(&exe_path, GLAZEWM_EXE)?;
  write_file_with_retry(&watcher_path, GLAZEWM_WATCHER_EXE)?;
  write_file_with_retry(&cli_direct_path, GLAZEWM_CLI_EXE)?;
  write_file_with_retry(&cli_alias_path, GLAZEWM_CLI_EXE)?;
  write_file_with_retry(&icon_path, ICON_ICO)?;

  // Copy this installer as `uninstall.exe` for Windows Installed Apps
  // (with retry in case a previous uninstall handle is still closing).
  if let Ok(self_exe) = env::current_exe() {
    if self_exe != uninstall_exe {
      if let Ok(bytes) = fs::read(&self_exe) {
        write_file_with_retry(&uninstall_exe, &bytes)?;
      }
    }
  }

  // Create default config only if none exists (never overwrite user config).
  if let Ok(home) = env::var("USERPROFILE") {
    let config_path = PathBuf::from(home)
      .join(".glzr")
      .join("glazewm")
      .join("config.yaml");
    if !config_path.exists() {
      let _ = write_file_with_retry(&config_path, SAMPLE_CONFIG);
    }
  }

  // Add CLI folder to User PATH & register uninstaller.
  update_user_path(&cli_dir, true);
  register_uninstall(install_dir, &uninstall_exe, &icon_path);
  if enable_startup && elevated_startup {
    if set_elevated_scheduled_task(&exe_path, true) {
      // Remove standard Run key so GlazeWM does not double-launch at logon.
      set_startup_entry(&exe_path, false);
    } else {
      // Fall back to standard Run key if Task Scheduler registration failed
      // (e.g. non-elevated silent run).
      set_startup_entry(&exe_path, true);
    }
  } else {
    let _ = set_elevated_scheduled_task(&exe_path, false);
    set_startup_entry(&exe_path, enable_startup);
  }

  if let Some(sm_lnk) = start_menu_shortcut_path() {
    create_shortcut(&sm_lnk, &exe_path, install_dir, &icon_path);
  }
  if create_desktop {
    if let Some(dt_lnk) = desktop_shortcut_path() {
      create_shortcut(&dt_lnk, &exe_path, install_dir, &icon_path);
    }
  }

  if launch_after {
    let _ = Command::new(&exe_path)
      .current_dir(install_dir)
      .stdin(Stdio::null())
      .stdout(Stdio::null())
      .stderr(Stdio::null())
      .spawn();
  }

  Ok(())
}

/// Performs all immediate uninstall cleanup (leaving only `uninstall.exe`
/// and empty `install_dir` for delayed self-deletion *after* any final UI
/// dialog closes).
fn perform_uninstall(install_dir: &Path) -> Result<bool, String> {
  stop_running_glazewm(install_dir);

  let cli_dir = install_dir.join("cli");
  update_user_path(&cli_dir, false);
  set_startup_entry(&install_dir.join("glazewm.exe"), false);
  let _ = set_elevated_scheduled_task(&install_dir.join("glazewm.exe"), false);

  let _ = run_hidden(
    "reg.exe",
    &[
      "delete",
      r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\GlazeWM",
      "/f",
    ],
  );

  if let Some(sm_lnk) = start_menu_shortcut_path() {
    let _ = fs::remove_file(sm_lnk);
  }
  if let Some(dt_lnk) = desktop_shortcut_path() {
    let _ = fs::remove_file(dt_lnk);
  }

  // Remove ONLY GlazeWM's own files (never recursively delete a user's
  // custom directory that might hold unrelated files).
  for name in [
    "glazewm.exe",
    "glazewm-watcher.exe",
    "glazewm-cli.exe",
    "icon.ico",
  ] {
    let _ = fs::remove_file(install_dir.join(name));
  }
  let _ = fs::remove_file(cli_dir.join("glazewm.exe"));
  let _ = fs::remove_dir(&cli_dir);

  let uninstall_exe = install_dir.join("uninstall.exe");
  let self_inside_dir = env::current_exe()
    .ok()
    .is_some_and(|exe| exe.parent() == Some(install_dir));

  if !self_inside_dir {
    let _ = fs::remove_file(&uninstall_exe);
    let _ = fs::remove_dir(install_dir);
  }

  Ok(self_inside_dir)
}

/// Creates or removes a Windows Task Scheduler logon task (`\GlazeWM`)
/// configured with `Highest` privileges and battery-safe settings so
/// GlazeWM can tile elevated Admin apps (Task Manager, Admin Terminal)
/// with zero UAC prompts.
fn set_elevated_scheduled_task(exe_path: &Path, enable: bool) -> bool {
  if !enable {
    return run_hidden(
      "schtasks.exe",
      &["/Delete", "/TN", "GlazeWM", "/F"],
    );
  }

  const REGISTER_SCRIPT: &str = "\
$exe = $env:GLAZEWM_TASK_EXE; \
if (-not $exe) { exit 1 }; \
$action = New-ScheduledTaskAction -Execute $exe; \
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME; \
$principal = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive -RunLevel Highest; \
$settings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Seconds 0) -MultipleInstances IgnoreNew; \
Register-ScheduledTask -TaskName 'GlazeWM' -Action $action -Trigger $trigger -Principal $principal -Settings $settings -Force | Out-Null";

  Command::new("powershell.exe")
    .args([
      "-NoProfile",
      "-NonInteractive",
      "-WindowStyle",
      "Hidden",
      "-Command",
      REGISTER_SCRIPT,
    ])
    .env("GLAZEWM_TASK_EXE", exe_path)
    .creation_flags(CREATE_NO_WINDOW)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .status()
    .is_ok_and(|s| s.success())
}

/// Spawns a hidden PowerShell self-cleanup right before process exit so
/// `uninstall.exe` and the empty `install_dir` are deleted cleanly without
/// interpolating paths into any command line (immune to `&`, `|`, `^`, `%`,
/// quotes, or Unicode in `install_dir`) and without ever touching unrelated
/// user files (`Directory::Delete(..., $false)` is strictly non-recursive).
fn schedule_self_cleanup(install_dir: &Path) {
  let uninstall_exe = install_dir.join("uninstall.exe");
  const CLEANUP_SCRIPT: &str = "\
Start-Sleep -Seconds 2; \
if ($env:GLAZEWM_CLEANUP_EXE) { \
  Remove-Item -LiteralPath $env:GLAZEWM_CLEANUP_EXE -Force -ErrorAction SilentlyContinue \
}; \
if ($env:GLAZEWM_CLEANUP_DIR) { \
  try { [System.IO.Directory]::Delete($env:GLAZEWM_CLEANUP_DIR, $false) } catch {} \
}";

  let _ = Command::new("powershell.exe")
    .args([
      "-NoProfile",
      "-NonInteractive",
      "-WindowStyle",
      "Hidden",
      "-Command",
      CLEANUP_SCRIPT,
    ])
    .env("GLAZEWM_CLEANUP_EXE", &uninstall_exe)
    .env("GLAZEWM_CLEANUP_DIR", install_dir)
    .creation_flags(CREATE_NO_WINDOW)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn();
}

fn main() {
  let args: Vec<String> = env::args().skip(1).collect();

  let mut silent = false;
  let mut uninstall = false;
  let mut no_startup = false;
  let mut elevated = false;
  let mut desktop_shortcut = false;
  let mut no_launch = false;
  let mut custom_dir: Option<PathBuf> = None;

  let mut i = 0;
  while i < args.len() {
    match args[i].as_str() {
      "--silent" | "/S" | "/s" => silent = true,
      "--uninstall" | "/U" | "/u" => uninstall = true,
      "--no-startup" => no_startup = true,
      "--elevated" => elevated = true,
      "--desktop-shortcut" => desktop_shortcut = true,
      "--no-launch" => no_launch = true,
      "--dir" if i + 1 < args.len() => {
        i += 1;
        custom_dir = Some(PathBuf::from(&args[i]));
      }
      _ => {}
    }
    i += 1;
  }

  let title = format!("GlazeWM v{VERSION} Setup");
  let install_dir = match custom_dir {
    Some(dir) => dir,
    None => {
      // When invoked as `uninstall.exe --uninstall` without `--dir`,
      // default to the directory containing `uninstall.exe`.
      let inferred = if uninstall {
        env::current_exe().ok().and_then(|exe| {
          let is_uninstaller = exe
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("uninstall.exe"));
          is_uninstaller
            .then(|| exe.parent().map(Path::to_path_buf))
            .flatten()
        })
      } else {
        None
      };

      match inferred.map(Ok).unwrap_or_else(default_install_dir) {
        Ok(d) => d,
        Err(err) => {
          if !silent {
            msg_box(&title, &err, MB_OK | MB_ICONERROR);
          }
          std::process::exit(1);
        }
      }
    }
  };

  if uninstall {
    if !silent {
      let prompt = format!(
        "Uninstall GlazeWM v{VERSION} from:\n{}\n\n\
         Your config file (~\\.glzr\\glazewm\\config.yaml) will be kept.",
        install_dir.display()
      );
      if msg_box(&title, &prompt, MB_YESNO | MB_ICONQUESTION) != IDYES {
        return;
      }
    }

    match perform_uninstall(&install_dir) {
      Ok(needs_self_cleanup) => {
        if !silent {
          msg_box(
            &title,
            "GlazeWM has been uninstalled.\n\n\
             Your config file (~\\.glzr\\glazewm\\config.yaml) was preserved.",
            MB_OK | MB_ICONINFORMATION,
          );
        }
        // Spawn self-cleanup *after* the blocking dialog closes so
        // `uninstall.exe` exits immediately and unlocks on disk.
        if needs_self_cleanup {
          schedule_self_cleanup(&install_dir);
        }
      }
      Err(err) => {
        if !silent {
          msg_box(&title, &err, MB_OK | MB_ICONERROR);
        }
        std::process::exit(1);
      }
    }
    return;
  }

  let (enable_startup, elevated_startup, create_desktop, launch_after) = if silent {
    (!no_startup, elevated, desktop_shortcut, !no_launch)
  } else {
    let welcome = format!(
      "Install GlazeWM v{VERSION}?\n\n\
       Install folder:\n{}\n\n\
       Includes:\n\
       - glazewm.exe (Window Manager)\n\
       - glazewm-cli.exe (added to User PATH as 'glazewm')\n\
       - glazewm-watcher.exe\n\
       - Start Menu shortcut & Windows Installed Apps uninstaller\n\n\
       Any running GlazeWM instance will exit cleanly (restoring all\n\
       workspace windows) before upgrading, and your existing\n\
       ~\\.glzr\\glazewm\\config.yaml will be preserved.",
      install_dir.display()
    );
    if msg_box(&title, &welcome, MB_YESNO | MB_ICONQUESTION) != IDYES {
      return;
    }

    let startup = !no_startup
      && msg_box(
        &title,
        "Start GlazeWM automatically when you sign in to Windows?",
        MB_YESNO | MB_ICONQUESTION,
      ) == IDYES;

    let run_elevated = startup
      && (elevated
        || msg_box(
          &title,
          "Launch GlazeWM with highest privileges (Admin/UIPI) via Task Scheduler?\n\n\
           Recommended if you want GlazeWM to tile elevated apps (Task Manager,\n\
           Admin Terminal, installers) without UAC prompts.\n\n\
           (Requires running this installer as Administrator to register the task.)",
          MB_YESNO | MB_ICONQUESTION,
        ) == IDYES);

    (startup, run_elevated, desktop_shortcut, !no_launch)
  };

  match perform_install(
    &install_dir,
    enable_startup,
    elevated_startup,
    create_desktop,
    launch_after,
  ) {
    Ok(()) => {
      if !silent {
        let done = format!(
          "GlazeWM v{VERSION} installed successfully!\n\n\
           Location: {}\n\
           Config:   %USERPROFILE%\\.glzr\\glazewm\\config.yaml\n\n\
           Tip: Open a new terminal to use the 'glazewm' CLI command.",
          install_dir.display()
        );
        msg_box(&title, &done, MB_OK | MB_ICONINFORMATION);
      }
    }
    Err(err) => {
      if !silent {
        msg_box(
          &title,
          &format!("Installation failed:\n\n{err}"),
          MB_OK | MB_ICONERROR,
        );
      }
      std::process::exit(1);
    }
  }
}

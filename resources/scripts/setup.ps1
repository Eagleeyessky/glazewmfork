<#
.SYNOPSIS
  Installs, upgrades, or uninstalls GlazeWM (Eagleeyessky/glazewmfork) for the
  current Windows user without requiring Administrator privileges.

.DESCRIPTION
  - Gracefully exits any running GlazeWM via IPC (`wm-exit`) so hidden
    workspaces and scratchpads are cleanly restored before upgrading or
    uninstalling.
  - Installs `glazewm.exe`, `glazewm-cli.exe`, `glazewm-watcher.exe`, and
    `cli\glazewm.exe` into `%LOCALAPPDATA%\Programs\GlazeWM` (or `-InstallDir`).
  - Preserves `%USERPROFILE%\.glzr\glazewm\config.yaml` and preserves
    `REG_EXPAND_SZ` variables in User `PATH`.

.EXAMPLE
  # Install latest release from GitHub
  .\resources\scripts\setup.ps1

.EXAMPLE
  # Uninstall (keeps config.yaml)
  .\resources\scripts\setup.ps1 -Uninstall
#>
param(
  [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Programs\GlazeWM"),
  [string]$BinDir = "",
  [string]$Repo = "Eagleeyessky/glazewmfork",
  [string]$Version = "latest",
  [switch]$NoStartup,
  [switch]$DesktopShortcut,
  [switch]$NoLaunch,
  [switch]$Uninstall
)

$ErrorActionPreference = "Stop"

function Broadcast-EnvChange {
  try {
    Add-Type -Namespace Win32 -Name NativeMethods -MemberDefinition @"
      [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Auto)]
      public static extern IntPtr SendMessageTimeout(
        IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam,
        uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
"@ -ErrorAction SilentlyContinue
    $res = [UIntPtr]::Zero
    [void][Win32.NativeMethods]::SendMessageTimeout(
      [IntPtr]0xffff, 0x001A, [UIntPtr]::Zero, "Environment", 2, 3000, [ref]$res)
  } catch {}
}

function Stop-GlazeWM {
  param([string]$Dir)
  $running = Get-Process -Name "glazewm" -ErrorAction SilentlyContinue
  if ($running) {
    $cliCandidates = @(
      (Join-Path $Dir "glazewm-cli.exe"),
      (Join-Path $Dir "cli\glazewm.exe")
    )
    $sent = $false
    foreach ($cli in $cliCandidates) {
      if (Test-Path $cli) {
        try { & $cli command wm-exit *> $null } catch {}
        $sent = $true
        break
      }
    }
    if (-not $sent) {
      $inPath = Get-Command "glazewm" -ErrorAction SilentlyContinue
      if ($inPath) {
        try { & $inPath.Source command wm-exit *> $null } catch {}
      }
    }

    for ($i = 0; $i -lt 12; $i++) {
      if (-not (Get-Process -Name "glazewm" -ErrorAction SilentlyContinue)) { break }
      Start-Sleep -Milliseconds 200
    }

    if (Get-Process -Name "glazewm" -ErrorAction SilentlyContinue) {
      Get-Process -Name "glazewm" -ErrorAction SilentlyContinue |
        Stop-Process -Force -ErrorAction SilentlyContinue
      Start-Sleep -Milliseconds 600
    }
  }

  Get-Process -Name "glazewm-watcher" -ErrorAction SilentlyContinue |
    Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Milliseconds 200
}

function Update-UserPath {
  param([string]$Entry, [bool]$Add)
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
  try {
    $raw = $key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $parts = @()
    if ($raw) {
      $parts = $raw.Split(';') | Where-Object { $_ -ne '' }
    }
    $norm = $Entry.TrimEnd('\')
    if ($Add) {
      if (-not ($parts | Where-Object { $_.TrimEnd('\') -ieq $norm })) {
        $newVal = (@($parts) + @($Entry)) -join ';'
        $key.SetValue("Path", $newVal, [Microsoft.Win32.RegistryValueKind]::ExpandString)
      }
    } else {
      $filtered = $parts | Where-Object { $_.TrimEnd('\') -ine $norm }
      $key.SetValue("Path", ($filtered -join ';'), [Microsoft.Win32.RegistryValueKind]::ExpandString)
    }
  } finally {
    if ($key) { $key.Close() }
  }
  Broadcast-EnvChange
}

$startMenuLnk = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\GlazeWM.lnk"
$desktopLnk = Join-Path $env:USERPROFILE "Desktop\GlazeWM.lnk"
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$uninstallKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\GlazeWM"
$cliDir = Join-Path $InstallDir "cli"

if ($Uninstall) {
  Write-Host "Stopping GlazeWM cleanly..."
  Stop-GlazeWM -Dir $InstallDir
  Update-UserPath -Entry $cliDir -Add $false
  Remove-ItemProperty -Path $runKey -Name "GlazeWM" -ErrorAction SilentlyContinue
  Remove-Item -Path $uninstallKey -Recurse -Force -ErrorAction SilentlyContinue
  Remove-Item -Force -ErrorAction SilentlyContinue $startMenuLnk, $desktopLnk
  foreach ($f in @("glazewm.exe", "glazewm-watcher.exe", "glazewm-cli.exe", "icon.ico", "uninstall.exe")) {
    Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $InstallDir $f)
  }
  Remove-Item -Force -ErrorAction SilentlyContinue (Join-Path $cliDir "glazewm.exe")
  if ((Test-Path $cliDir) -and -not (Get-ChildItem -Force $cliDir -ErrorAction SilentlyContinue)) {
    Remove-Item -Force -ErrorAction SilentlyContinue $cliDir
  }
  if ((Test-Path $InstallDir) -and -not (Get-ChildItem -Force $InstallDir -ErrorAction SilentlyContinue)) {
    Remove-Item -Force -ErrorAction SilentlyContinue $InstallDir
  }
  Write-Host 'GlazeWM uninstalled. Your config (~\.glzr\glazewm\config.yaml) was preserved.'
  exit 0
}

$tempDir = $null
try {
  if ([string]::IsNullOrWhiteSpace($BinDir)) {
    $repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
    $localRelease = Join-Path $repoRoot "target\release"
    if (Test-Path (Join-Path $localRelease "glazewm.exe")) {
      $BinDir = $localRelease
    }
  }

  if ([string]::IsNullOrWhiteSpace($BinDir)) {
    $tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("glazewm_setup_" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tempDir | Out-Null

    $apiUrl = if ($Version -eq "latest") {
      "https://api.github.com/repos/$Repo/releases/latest"
    } else {
      "https://api.github.com/repos/$Repo/releases/tags/$Version"
    }
    Write-Host "Fetching release metadata from $apiUrl ..."
    $release = Invoke-RestMethod -Uri $apiUrl -Headers @{ "User-Agent" = "GlazeWM-Setup" }
    $zipAsset = $release.assets | Where-Object { $_.name -like "*windows-x64.zip" } | Select-Object -First 1
    if (-not $zipAsset) {
      throw "No windows-x64.zip asset found in release $($release.tag_name)."
    }

    $zipPath = Join-Path $tempDir $zipAsset.name
    Write-Host "Downloading $($zipAsset.name)..."
    Invoke-WebRequest -Uri $zipAsset.browser_download_url -OutFile $zipPath
    $extractDir = Join-Path $tempDir "extracted"
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $BinDir = $extractDir
  }

  Write-Host "Installing GlazeWM to $InstallDir ..."
  Stop-GlazeWM -Dir $InstallDir

  New-Item -ItemType Directory -Force -Path $InstallDir, $cliDir | Out-Null
  Copy-Item -Force (Join-Path $BinDir "glazewm.exe") (Join-Path $InstallDir "glazewm.exe")
  Copy-Item -Force (Join-Path $BinDir "glazewm-watcher.exe") (Join-Path $InstallDir "glazewm-watcher.exe")
  Copy-Item -Force (Join-Path $BinDir "glazewm-cli.exe") (Join-Path $InstallDir "glazewm-cli.exe")
  Copy-Item -Force (Join-Path $BinDir "glazewm-cli.exe") (Join-Path $cliDir "glazewm.exe")

  Update-UserPath -Entry $cliDir -Add $true

  $exePath = Join-Path $InstallDir "glazewm.exe"
  $ws = New-Object -ComObject WScript.Shell
  $sc = $ws.CreateShortcut($startMenuLnk)
  $sc.TargetPath = $exePath
  $sc.WorkingDirectory = $InstallDir
  $sc.Description = "GlazeWM Tiling Window Manager"
  $sc.Save()

  if ($DesktopShortcut) {
    $dsc = $ws.CreateShortcut($desktopLnk)
    $dsc.TargetPath = $exePath
    $dsc.WorkingDirectory = $InstallDir
    $dsc.Description = "GlazeWM Tiling Window Manager"
    $dsc.Save()
  }

  if (-not $NoStartup) {
    Set-ItemProperty -Path $runKey -Name "GlazeWM" -Value "`"$exePath`""
  }

  Write-Host "GlazeWM installed successfully!"
  if (-not $NoLaunch) {
    Start-Process -FilePath $exePath -WorkingDirectory $InstallDir
    Write-Host "Launched GlazeWM."
  }
}
finally {
  if ($tempDir) {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tempDir
  }
}

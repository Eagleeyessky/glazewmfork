<#
.SYNOPSIS
  Installs, upgrades, or uninstalls GlazeWM (Eagleeyessky/glazewmfork) for the
  current Windows user without requiring Administrator privileges.

.DESCRIPTION
  - Installs `glazewm.exe`, `glazewm-cli.exe`, `glazewm-watcher.exe`, and
    `cli\glazewm.exe` into `%LOCALAPPDATA%\Programs\GlazeWM` (or `-InstallDir`).
  - Uses local binaries if `-BinDir` is supplied or found in `target\release`,
    otherwise downloads the latest release zip from GitHub automatically.
  - Preserves any existing `%USERPROFILE%\.glzr\glazewm\config.yaml`.
  - Adds the `cli` folder to your User `PATH`, creates a Start Menu shortcut,
    and optionally registers GlazeWM to start automatically at sign-in.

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

function Stop-GlazeWM {
  Get-Process -Name "glazewm", "glazewm-watcher" -ErrorAction SilentlyContinue |
    Stop-Process -Force -ErrorAction SilentlyContinue
  Start-Sleep -Milliseconds 350
}

function Update-UserPath {
  param([string]$Entry, [bool]$Add)
  $cur = [Environment]::GetEnvironmentVariable("Path", "User")
  $parts = @()
  if ($cur) {
    $parts = $cur.Split(';') | Where-Object { $_ -ne '' }
  }
  $norm = $Entry.TrimEnd('\')
  if ($Add) {
    if (-not ($parts | Where-Object { $_.TrimEnd('\') -ieq $norm })) {
      $newVal = (@($parts) + @($Entry)) -join ';'
      [Environment]::SetEnvironmentVariable("Path", $newVal, "User")
    }
  } else {
    $filtered = $parts | Where-Object { $_.TrimEnd('\') -ine $norm }
    [Environment]::SetEnvironmentVariable("Path", ($filtered -join ';'), "User")
  }
}

$startMenuLnk = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\GlazeWM.lnk"
$desktopLnk = Join-Path $env:USERPROFILE "Desktop\GlazeWM.lnk"
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$cliDir = Join-Path $InstallDir "cli"

if ($Uninstall) {
  Write-Host "Stopping GlazeWM..."
  Stop-GlazeWM
  Update-UserPath -Entry $cliDir -Add $false
  Remove-ItemProperty -Path $runKey -Name "GlazeWM" -ErrorAction SilentlyContinue
  Remove-Item -Force -ErrorAction SilentlyContinue $startMenuLnk, $desktopLnk
  Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $InstallDir
  Write-Host "GlazeWM uninstalled. Your config (~\\.glzr\\glazewm\\config.yaml) was preserved."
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
  Stop-GlazeWM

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

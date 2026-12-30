<#
.SYNOPSIS
  Compiles the single-file native Windows installer `glazewm-v<Version>-setup.exe`
  from already-built release executables (`glazewm.exe`, `glazewm-cli.exe`,
  `glazewm-watcher.exe`).

.EXAMPLE
  ./resources/scripts/build-setup.ps1 -VersionNumber 3.13.1 -BinDir target/release -OutPath out/glazewm-v3.13.1-setup.exe
#>
param(
  [Parameter(Mandatory = $true)]
  [string]$VersionNumber,

  [string]$BinDir = "target/release",

  [string]$OutPath = ""
)

$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$binRoot = (Resolve-Path $BinDir).Path

$glazewmBin = Join-Path $binRoot "glazewm.exe"
$cliBin = Join-Path $binRoot "glazewm-cli.exe"
$watcherBin = Join-Path $binRoot "glazewm-watcher.exe"
$configPath = Join-Path $repoRoot "resources\assets\sample-config.yaml"
$iconPath = Join-Path $repoRoot "resources\assets\icon.ico"
$setupSrc = Join-Path $repoRoot "resources\setup\glazewm_setup.rs"

foreach ($required in @($glazewmBin, $cliBin, $watcherBin, $configPath, $iconPath, $setupSrc)) {
  if (!(Test-Path $required)) {
    throw "Required input not found: $required"
  }
}

if ([string]::IsNullOrWhiteSpace($OutPath)) {
  $OutPath = Join-Path $repoRoot "out\glazewm-v$VersionNumber-setup.exe"
}
$outDir = Split-Path -Parent $OutPath
if ($outDir) {
  New-Item -ItemType Directory -Force -Path $outDir | Out-Null
}

$env:GLAZEWM_SETUP_VERSION = $VersionNumber
$env:GLAZEWM_BIN_PATH = $glazewmBin
$env:GLAZEWM_CLI_BIN_PATH = $cliBin
$env:GLAZEWM_WATCHER_BIN_PATH = $watcherBin
$env:GLAZEWM_CONFIG_PATH = $configPath
$env:GLAZEWM_ICON_PATH = $iconPath

$extraLinkArgs = @()
$tempResDir = Join-Path ([System.IO.Path]::GetTempPath()) ("glazewm_setup_res_" + [System.Diagnostics.Process]::GetCurrentProcess().Id)
New-Item -ItemType Directory -Force -Path $tempResDir | Out-Null

try {
  $rcPath = Join-Path $tempResDir "setup.rc"
  $escapedIcon = $iconPath.Replace('\', '\\')
  Set-Content -Path $rcPath -Value "1 ICON `"$escapedIcon`"" -Encoding ASCII

  $windres = Get-Command windres -ErrorAction SilentlyContinue
  $rcTool = Get-Command rc.exe -ErrorAction SilentlyContinue
  if ($windres) {
    $resObj = Join-Path $tempResDir "setup_res.o"
    & $windres.Source --target=pe-x86-64 $rcPath -O coff -o $resObj
    if ($LASTEXITCODE -eq 0 -and (Test-Path $resObj)) {
      $extraLinkArgs += @("-C", "link-arg=$resObj")
    }
  } elseif ($rcTool) {
    $resFile = Join-Path $tempResDir "setup.res"
    & $rcTool.Source /nologo /fo $resFile $rcPath
    if ($LASTEXITCODE -eq 0 -and (Test-Path $resFile)) {
      $extraLinkArgs += @("-C", "link-arg=$resFile")
    }
  }

  $rustcArgs = @(
    $setupSrc,
    "--edition=2021",
    "-C", "opt-level=z",
    "-C", "strip=symbols",
    "-C", "lto=thin",
    "-o", $OutPath
  ) + $extraLinkArgs

  Write-Host "Building GlazeWM v$VersionNumber Windows Setup installer..."
  & rustc @rustcArgs
  if ($LASTEXITCODE -ne 0) {
    throw "rustc failed with exit code $LASTEXITCODE"
  }

  $sizeMb = [Math]::Round((Get-Item $OutPath).Length / 1MB, 2)
  Write-Host "Created installer: $OutPath ($sizeMb MB)"
}
finally {
  Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tempResDir
}

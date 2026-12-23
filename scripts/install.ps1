<#
.SYNOPSIS
  TotalControllerAI v3.1 Zero-Friction 1-Command Installer & Auto-Configurator (Windows 10/11).
.DESCRIPTION
  Works BOTH locally (`powershell -ExecutionPolicy Bypass -File scripts\install.ps1`)
  AND remotely in 1 command:
    irm https://raw.githubusercontent.com/royervillegasgamarra-lab/TotalControllerAI/main/scripts/install.ps1 | iex

  What it does automatically (always saving `.tca.bak` backups before touching configs):
  1. Clones or locates `C:\TotalControllerAI` (when run remotely via `irm | iex`)
  2. Downloads prebuilt `bin\totalcontrollerai.exe` (~5.4 MB) from GitHub Releases (no Rust needed!),
     or builds from source via `cargo build --release -p exo-mcp` if `-BuildFromSource` is set or offline
  3. Auto-detects and registers Claude Code, Codex CLI, Antigravity, Gemini CLI, Cursor,
     Claude Desktop, and VS Code over native MCP `stdio`
  4. Installs the Blender Live Socket addon (`tca_live_bridge.py`) into detected Blender 4.x/5.x versions
  5. Downloads `cloudflared.exe` and creates 1-click Web AI Bridge launchers + global `tca` / `tca-web` PATH commands
#>
param(
  [switch]$DryRun,
  [switch]$BuildFromSource,
  [switch]$SkipClients,
  [switch]$SkipBlender,
  [switch]$SkipCloudflared,
  [string]$InstallDir = "C:\TotalControllerAI"
)

$ErrorActionPreference = "Stop"
$RepoUrl = "https://github.com/royervillegasgamarra-lab/TotalControllerAI"
$ReleaseExeUrl = "$RepoUrl/releases/latest/download/totalcontrollerai.exe"

# Detect whether invoked locally from repo/scripts/install.ps1 or remotely via `irm ... | iex`
if ($PSScriptRoot -and (Test-Path (Join-Path $PSScriptRoot "..\rust-exoskeleton\Cargo.toml"))) {
  $Root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
} else {
  $Root = $InstallDir
  if (-not (Test-Path (Join-Path $Root "rust-exoskeleton\Cargo.toml"))) {
    if ($DryRun) {
      Write-Host "[DRY-RUN] Would clone $RepoUrl -> $Root" -ForegroundColor Yellow
    } else {
      Write-Host "Installing TotalControllerAI v3.1 into $Root..." -ForegroundColor Cyan
      if (Get-Command git -ErrorAction SilentlyContinue) {
        if (-not (Test-Path $Root)) {
          git clone "$RepoUrl.git" $Root
          if ($LASTEXITCODE -ne 0) { throw "git clone failed" }
        }
      } else {
        New-Item -ItemType Directory -Force -Path $Root | Out-Null
        $zipPath = Join-Path $env:TEMP "TotalControllerAI-main.zip"
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -Uri "$RepoUrl/archive/refs/heads/main.zip" -OutFile $zipPath
        $extractDir = Join-Path $env:TEMP "TotalControllerAI-extract"
        if (Test-Path $extractDir) { Remove-Item -Recurse -Force $extractDir }
        Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
        Copy-Item -Recurse -Force (Join-Path $extractDir "TotalControllerAI-main\*") $Root
        Remove-Item -Force $zipPath -ErrorAction SilentlyContinue
        Remove-Item -Recurse -Force $extractDir -ErrorAction SilentlyContinue
      }
    }
  }
}

$BinDir = Join-Path $Root "bin"
$ExePath = Join-Path $BinDir "totalcontrollerai.exe"
$AddonSrc = Join-Path $Root "integrations\blender-addon\tca_live_bridge.py"

Write-Host "=== TotalControllerAI v3.0 Setup ===" -ForegroundColor Cyan
Write-Host "Root: $Root | DryRun: $DryRun"

function Get-ExeInfo {
  param([string]$Path)
  if (-not (Test-Path $Path)) { return $null }
  $reported = $null
  try { $reported = (& $Path --version | Out-String | ConvertFrom-Json) } catch { }
  $version = "unknown"
  if ($reported -and $reported.engine) { $version = ($reported.engine -split "/")[-1] }
  return [pscustomobject]@{
    version = $version
    sha256  = (Get-FileHash -Algorithm SHA256 $Path).Hash.ToLowerInvariant()
  }
}

# Puts a new binary in place. Windows cannot overwrite a running exe but can rename it, so the
# previous one is kept beside it and comes back if the new one does not run.
function Install-Exe {
  param([string]$NewExe, [string]$Source)
  $previous = $null
  if (Test-Path $ExePath) {
    $previous = Join-Path $BinDir ("totalcontrollerai.prev-{0}.exe" -f (Get-Date -Format "yyyyMMddHHmmss"))
    Move-Item $ExePath $previous
  }
  Copy-Item -Force $NewExe $ExePath
  $info = Get-ExeInfo $ExePath
  if ($info.version -eq "unknown") {
    Remove-Item -Force $ExePath
    if ($previous) { Move-Item $previous $ExePath }
    throw "The new binary does not run; the previous one was restored."
  }
  [pscustomobject]@{
    version     = $info.version
    sha256      = $info.sha256
    source      = $Source
    installedAt = (Get-Date).ToUniversalTime().ToString("o")
  } | ConvertTo-Json | Set-Content -Path (Join-Path $BinDir "totalcontrollerai.version.json") -Encoding ASCII
  Write-Host "[OK] Installed $($info.version) ($($info.sha256.Substring(0, 12))) from $Source -> $ExePath" -ForegroundColor Green
}

$WantedVersion = $null
$cargoToml = Join-Path $Root "rust-exoskeleton\Cargo.toml"
if (Test-Path $cargoToml) {
  $m = Select-String -Path $cargoToml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
  if ($m) { $WantedVersion = $m.Matches[0].Groups[1].Value }
}
$Installed = Get-ExeInfo $ExePath
$Outdated = $Installed -and $WantedVersion -and ($Installed.version -ne $WantedVersion)
if ($Outdated) {
  Write-Host "[INFO] Installed binary is $($Installed.version); this checkout is $WantedVersion." -ForegroundColor Yellow
}

# 1. Obtain Native Binary (existing -> prebuilt GitHub Release download -> cargo source build fallback)
if (-not $Installed -or $Outdated -or $BuildFromSource) {
  if ($DryRun) {
    Write-Host "[DRY-RUN] Would download prebuilt release binary ($ReleaseExeUrl) or compile rust-exoskeleton -> $ExePath" -ForegroundColor Yellow
  } else {
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    $downloaded = $false
    if (-not $BuildFromSource) {
      try {
        Write-Host "Downloading prebuilt totalcontrollerai.exe from GitHub Releases..." -ForegroundColor Cyan
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        $tmpExe = "$ExePath.download.exe"
        Invoke-WebRequest -Uri $ReleaseExeUrl -OutFile $tmpExe
        if ((Test-Path $tmpExe) -and (Get-Item $tmpExe).Length -gt 1000000) {
          Install-Exe -NewExe $tmpExe -Source "release"
          $downloaded = $true
        }
        Remove-Item -Force $tmpExe -ErrorAction SilentlyContinue
      } catch {
        Write-Host "[INFO] Prebuilt release binary unavailable; falling back to local Cargo build..." -ForegroundColor Yellow
      }
    }
    if (-not $downloaded) {
      if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "Could not download prebuilt binary and 'cargo' is not installed. Install Rust from https://rustup.rs or retry once the GitHub Release asset is published."
      }
      Push-Location (Join-Path $Root "rust-exoskeleton")
      try {
        cargo build --release -p exo-mcp -j 2
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
        Install-Exe -NewExe "target\release\totalcontrollerai.exe" -Source "build"
      } finally { Pop-Location }
    }
  }
} else {
  Write-Host "[OK] Native binary $($Installed.version) ($($Installed.sha256.Substring(0, 12))): $ExePath" -ForegroundColor Green
}

# 2. Helper to safely merge JSON mcpServers / servers entries with .tca.bak backup
$nodeForJson = (Get-Command node -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -First 1)
if (-not $nodeForJson) {
  $bundledNode = Join-Path $env:USERPROFILE ".gemini\antigravity\bin\node.exe"
  if (Test-Path $bundledNode) { $nodeForJson = $bundledNode }
}

function Register-JsonMcpConfig {
  param(
    [string]$Name,
    [string]$ConfigPath,
    [string]$RootKey = "mcpServers",
    [switch]$IncludeStdioType
  )
  $parent = Split-Path -Parent $ConfigPath
  if (-not (Test-Path $parent)) { return }
  if ($DryRun) {
    Write-Host "[DRY-RUN] Would register TotalControllerAI in $Name ($ConfigPath)" -ForegroundColor Yellow
    return
  }
  if (Test-Path $ConfigPath) {
    Copy-Item -Force $ConfigPath "$ConfigPath.tca.bak"
  }
  if ($nodeForJson) {
    $typeFlag = if ($IncludeStdioType) { "1" } else { "0" }
    $js = "const fs=require('fs');const[p,exe,root,rk,tf]=process.argv.slice(1);let o={};if(fs.existsSync(p)){const r=fs.readFileSync(p,'utf8').trim();if(r)o=JSON.parse(r);}if(!o[rk]||typeof o[rk]!=='object')o[rk]={};const e={command:exe,args:['mcp'],env:{TOTALCONTROLLER_ROOT:root}};if(tf==='1')e.type='stdio';o[rk].totalcontrollerai=e;fs.writeFileSync(p,JSON.stringify(o,null,2)+String.fromCharCode(10),'utf8');"
    & $nodeForJson -e $js $ConfigPath $ExePath $Root $RootKey $typeFlag
    if ($LASTEXITCODE -ne 0) { throw "Failed to update $Name ($ConfigPath)" }
    Write-Host "[OK] Registered in $Name ($ConfigPath)" -ForegroundColor Green
    return
  }
  $obj = $null
  if (Test-Path $ConfigPath) {
    $raw = Get-Content -Raw $ConfigPath
    if ($raw.Trim().Length -gt 0) { $obj = $raw | ConvertFrom-Json }
  }
  if ($null -eq $obj) { $obj = [PSCustomObject]@{} }
  if (-not ($obj.PSObject.Properties.Name -contains $RootKey)) {
    $obj | Add-Member -NotePropertyName $RootKey -NotePropertyValue ([PSCustomObject]@{})
  }
  $entry = if ($IncludeStdioType) {
    [PSCustomObject]@{
      type    = "stdio"
      command = $ExePath
      args    = @("mcp")
      env     = [PSCustomObject]@{ TOTALCONTROLLER_ROOT = $Root }
    }
  } else {
    [PSCustomObject]@{
      command = $ExePath
      args    = @("mcp")
      env     = [PSCustomObject]@{ TOTALCONTROLLER_ROOT = $Root }
    }
  }
  if ($obj.$RootKey.PSObject.Properties.Name -contains "totalcontrollerai") {
    $obj.$RootKey.totalcontrollerai = $entry
  } else {
    $obj.$RootKey | Add-Member -NotePropertyName "totalcontrollerai" -NotePropertyValue $entry
  }
  $obj | ConvertTo-Json -Depth 10 | Set-Content -Path $ConfigPath -Encoding UTF8
  Write-Host "[OK] Registered in $Name ($ConfigPath)" -ForegroundColor Green
}

if (-not $SkipClients) {
  Register-JsonMcpConfig -Name "Antigravity" -ConfigPath (Join-Path $env:USERPROFILE ".gemini\config\mcp_config.json")
  Register-JsonMcpConfig -Name "Gemini CLI" -ConfigPath (Join-Path $env:USERPROFILE ".gemini\settings.json")
  Register-JsonMcpConfig -Name "Claude Code" -ConfigPath (Join-Path $env:USERPROFILE ".claude.json")
  Register-JsonMcpConfig -Name "Claude Desktop" -ConfigPath (Join-Path $env:APPDATA "Claude\claude_desktop_config.json")
  Register-JsonMcpConfig -Name "Cursor" -ConfigPath (Join-Path $env:USERPROFILE ".cursor\mcp.json")
  Register-JsonMcpConfig -Name "VS Code Copilot" -ConfigPath (Join-Path $env:APPDATA "Code\User\mcp.json") -RootKey "servers" -IncludeStdioType

  $codexCfg = Join-Path $env:USERPROFILE ".codex\config.toml"
  if (Test-Path (Split-Path -Parent $codexCfg)) {
    if ($DryRun) {
      Write-Host "[DRY-RUN] Would register TotalControllerAI in Codex CLI ($codexCfg)" -ForegroundColor Yellow
    } else {
      $existing = if (Test-Path $codexCfg) { Get-Content -Raw $codexCfg } else { "" }
      if ($existing -notmatch "\[mcp_servers\.totalcontrollerai\]") {
        if (Test-Path $codexCfg) { Copy-Item -Force $codexCfg "$codexCfg.tca.bak" }
        $escExe = $ExePath.Replace("\", "\\")
        $escRoot = $Root.Replace("\", "\\")
        $block = "`r`n[mcp_servers.totalcontrollerai]`r`ncommand = `"$escExe`"`r`nargs = [`"mcp`"]`r`n`r`n[mcp_servers.totalcontrollerai.env]`r`nTOTALCONTROLLER_ROOT = `"$escRoot`"`r`n"
        Add-Content -Path $codexCfg -Value $block -Encoding UTF8
        Write-Host "[OK] Registered in Codex CLI ($codexCfg)" -ForegroundColor Green
      }
    }
  }
}

# 3. Auto-install Blender Live Socket Addon into all detected Blender user versions
if (-not $SkipBlender -and (Test-Path $AddonSrc)) {
  $blenderBase = Join-Path $env:APPDATA "Blender Foundation\Blender"
  if (Test-Path $blenderBase) {
    Get-ChildItem -Directory $blenderBase | ForEach-Object {
      $addonsDir = Join-Path $_.FullName "scripts\addons"
      $dstAddon = Join-Path $addonsDir "tca_live_bridge.py"
      if ($DryRun) {
        Write-Host "[DRY-RUN] Would install Blender Live Addon -> $dstAddon" -ForegroundColor Yellow
      } else {
        New-Item -ItemType Directory -Force -Path $addonsDir | Out-Null
        Copy-Item -Force $AddonSrc $dstAddon
        Write-Host "[OK] Installed Blender Live Addon -> $dstAddon" -ForegroundColor Green
      }
    }
  } else {
    Write-Host "[INFO] Blender user config folder not found; skipping Live Addon." -ForegroundColor DarkGray
  }
}

# 4. Download cloudflared (optional, no winget needed) & create 1-click Web Bridge launchers
$cfPath = Join-Path $BinDir "cloudflared.exe"
if (-not $SkipCloudflared) {
  if (-not (Test-Path $cfPath)) {
    if ($DryRun) {
      Write-Host "[DRY-RUN] Would download cloudflared.exe -> $cfPath" -ForegroundColor Yellow
    } else {
      New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
      [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
      Invoke-WebRequest -Uri "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe" -OutFile $cfPath
      Write-Host "[OK] Downloaded cloudflared.exe -> $cfPath" -ForegroundColor Green
    }
  } else {
    Write-Host "[OK] cloudflared.exe already present" -ForegroundColor Green
  }

  $roCmd = Join-Path $Root "Start-Web-Bridge-ReadOnly.cmd"
  $rwCmd = Join-Path $Root "Start-Web-Bridge-Full.cmd"
  if ($DryRun) {
    Write-Host "[DRY-RUN] Would generate 1-click Web Bridge launchers: $roCmd and $rwCmd" -ForegroundColor Yellow
  } else {
    "@echo off`r`npowershell -NoProfile -ExecutionPolicy Bypass -File `"%~dp0scripts\start-web-bridge.ps1`" -Port 3847`r`n" | Set-Content -Path $roCmd -Encoding ASCII
    "@echo off`r`npowershell -NoProfile -ExecutionPolicy Bypass -File `"%~dp0scripts\start-web-bridge.ps1`" -Port 3847 -AllowWrite`r`n" | Set-Content -Path $rwCmd -Encoding ASCII
    Write-Host "[OK] Created 1-click Web Bridge launchers (Read-Only & Full)." -ForegroundColor Green
  }
}

# 5. Global short CLI commands (`tca`, `tca-web`) + User PATH + Web Bridge Hotkey (0 MB idle RAM)
$tcaShim = Join-Path $BinDir "tca.cmd"
$webShim = Join-Path $BinDir "tca-web.cmd"
if ($DryRun) {
  Write-Host "[DRY-RUN] Would install global CLI shims (tca, tca-web), add $BinDir to User PATH, and register Ctrl+Alt+W Web Bridge hotkey" -ForegroundColor Yellow
} else {
  New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
  "@echo off`r`n`"%~dp0totalcontrollerai.exe`" %*`r`n" | Set-Content -Path $tcaShim -Encoding ASCII
  "@echo off`r`npowershell -NoProfile -ExecutionPolicy Bypass -File `"%~dp0..\scripts\start-web-bridge.ps1`" -Port 3847 -AllowWrite`r`n" | Set-Content -Path $webShim -Encoding ASCII

  $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
  $segments = @()
  if ($userPath) { $segments = $userPath.Split(";") | Where-Object { $_ -and $_.Trim().Length -gt 0 } }
  if (-not ($segments | Where-Object { $_.Trim().TrimEnd("\").ToLower() -eq $BinDir.TrimEnd("\").ToLower() })) {
    $newPath = ($segments + $BinDir) -join ";"
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    Write-Host "[OK] Added $BinDir to User PATH (commands ready in new terminals: tca, tca-web)" -ForegroundColor Green
  } else {
    Write-Host "[OK] $BinDir already in User PATH" -ForegroundColor Green
  }

  $startMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\TotalControllerAI"
  New-Item -ItemType Directory -Force -Path $startMenuDir | Out-Null
  $wsh = New-Object -ComObject WScript.Shell
  $lnk = $wsh.CreateShortcut((Join-Path $startMenuDir "TotalControllerAI Web Bridge.lnk"))
  $lnk.TargetPath = "powershell.exe"
  $lnk.Arguments = "-NoProfile -ExecutionPolicy Bypass -File `"$Root\scripts\start-web-bridge.ps1`" -Port 3847 -AllowWrite"
  $lnk.WorkingDirectory = $Root
  $lnk.Hotkey = "CTRL+ALT+W"
  $lnk.Description = "Launch Web AI MCP Bridge + Cloudflare Tunnel"
  $lnk.Save()
  Write-Host "[OK] Global Hotkey [CTRL+ALT+W] -> TotalControllerAI Web Bridge" -ForegroundColor Green
}

Write-Host "`nTotalControllerAI v3.0 setup complete! Run 'tca status' or 'tca orb-preview --secs 8' to test." -ForegroundColor Cyan

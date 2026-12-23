<#
.SYNOPSIS
  1-Click TotalControllerAI Web Bridge + Cloudflare Tunnel Launcher.
  Starts mcp-http-server.mjs + cloudflared, extracts the live HTTPS MCP URL with persistent
  session token, and copies it straight to your Windows clipboard for Gemini Web / Claude Web!
#>
param(
  [int]$Port = 3847,
  [switch]$AllowWrite,
  [switch]$FullPower
)

$ErrorActionPreference = "Stop"
if ($FullPower) { $AllowWrite = $true }
$Root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$ServerJs = Join-Path $Root "integrations\mcp-http-server.mjs"
$CfExe = Join-Path $Root "bin\cloudflared.exe"
$TokenFile = Join-Path $Root "memory\.mcp-http-token"

$nodeExe = (Get-Command node -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -First 1)
if (-not $nodeExe) {
  $bundled = Join-Path $env:USERPROFILE ".gemini\antigravity\bin\node.exe"
  if (Test-Path $bundled) { $nodeExe = $bundled }
}
if (-not $nodeExe) { throw "Node.js not found. Install Node.js >= 20." }

$srvArgs = @($ServerJs, "--port", "$Port")
if ($AllowWrite) { $srvArgs += "--allow-write" }

Write-Host "Starting TotalControllerAI Streamable HTTP MCP Server on 127.0.0.1:$Port (AllowWrite=$AllowWrite)..." -ForegroundColor Cyan
$srvProc = Start-Process -FilePath $nodeExe -ArgumentList $srvArgs -WorkingDirectory $Root -PassThru -WindowStyle Minimized

Start-Sleep -Seconds 2
$token = if (Test-Path $TokenFile) { (Get-Content -Raw $TokenFile).Trim() } else { "" }

if (-not (Test-Path $CfExe)) {
  Write-Host "cloudflared.exe not found at $CfExe. Run scripts\install.ps1 first, or use Chrome Extension on http://127.0.0.1:$Port/mcp" -ForegroundColor Yellow
  Write-Host "Session Token: $token"
  Wait-Process -Id $srvProc.Id
  exit 0
}

Write-Host "Opening Cloudflare Quick Tunnel..." -ForegroundColor Cyan
$logFile = Join-Path $env:TEMP "tca-cloudflared-$PID.log"
$cfProc = Start-Process -FilePath $CfExe -ArgumentList @("tunnel", "--url", "http://127.0.0.1:$Port", "--logfile", $logFile) -PassThru -WindowStyle Hidden

$tunnelUrl = $null
for ($i = 0; $i -lt 30; $i++) {
  Start-Sleep -Milliseconds 400
  if (Test-Path $logFile) {
    $raw = Get-Content -Raw $logFile -ErrorAction SilentlyContinue
    if ($raw -match "https://[a-z0-9-]+\.trycloudflare\.com") {
      $tunnelUrl = $Matches[0]
      break
    }
  }
}

if ($tunnelUrl -and $token) {
  $fullMcpUrl = "$tunnelUrl/mcp/$token"
  try { Set-Clipboard -Value $fullMcpUrl } catch {}
  Write-Host "`n==================================================================" -ForegroundColor Green
  Write-Host " READY! Paste this URL into Gemini Web Pro / Claude Web / ChatGPT:" -ForegroundColor Green
  Write-Host " $fullMcpUrl" -ForegroundColor Yellow
  Write-Host " (Already copied to your Windows clipboard!)" -ForegroundColor Cyan
  Write-Host "==================================================================`n" -ForegroundColor Green
} else {
  Write-Host "Tunnel starting; check $logFile for URL. Token: $token" -ForegroundColor Yellow
}

Write-Host "Press Ctrl+C or close this window to stop both bridge and tunnel cleanly."
try {
  Wait-Process -Id $srvProc.Id
} finally {
  if ($cfProc -and -not $cfProc.HasExited) { Stop-Process -Id $cfProc.Id -Force -ErrorAction SilentlyContinue }
  if ($srvProc -and -not $srvProc.HasExited) { Stop-Process -Id $srvProc.Id -Force -ErrorAction SilentlyContinue }
  Remove-Item -Force $logFile -ErrorAction SilentlyContinue
}

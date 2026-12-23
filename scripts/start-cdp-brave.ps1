<#
.SYNOPSIS
  Launches Brave, Edge, or Chrome with Chrome DevTools Protocol (CDP) enabled on 127.0.0.1
  so TotalControllerAI `tca_browser` can inspect DOM trees (#b1..#bN) and click/type in
  15-40 ms without screenshots or hijacking the user's cursor.

.EXAMPLE
  .\scripts\start-cdp-brave.ps1
  .\scripts\start-cdp-brave.ps1 -Port 9222 -Url "https://github.com"
#>
param(
  [int]$Port = 9222,
  [string]$Url = "about:blank",
  [string]$ProfileDir = "",
  [ValidateSet("auto", "brave", "edge", "chrome")]
  [string]$Browser = "auto"
)

$ErrorActionPreference = "Stop"

# Check if a CDP browser is already listening on $Port
try {
  $resp = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/json/version" -TimeoutSec 1
  if ($resp.webSocketDebuggerUrl) {
    Write-Host "[TotalControllerAI] CDP browser already active on http://127.0.0.1:$Port ($($resp.Browser))" -ForegroundColor Green
    exit 0
  }
} catch {}

$candidates = @()
if ($Browser -eq "auto" -or $Browser -eq "brave") {
  $candidates += @(
    "$env:ProgramFiles\BraveSoftware\Brave-Browser\Application\brave.exe",
    "${env:ProgramFiles(x86)}\BraveSoftware\Brave-Browser\Application\brave.exe",
    "$env:LOCALAPPDATA\BraveSoftware\Brave-Browser\Application\brave.exe"
  )
}
if ($Browser -eq "auto" -or $Browser -eq "edge") {
  $candidates += @(
    "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe",
    "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe"
  )
}
if ($Browser -eq "auto" -or $Browser -eq "chrome") {
  $candidates += @(
    "$env:ProgramFiles\Google\Chrome\Application\chrome.exe",
    "${env:ProgramFiles(x86)}\Google\Chrome\Application\chrome.exe",
    "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe"
  )
}

$exe = $candidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $exe) {
  Write-Error "No Chromium-based browser (Brave, Edge, Chrome) found. Install one or specify -Browser."
  exit 1
}

if (-not $ProfileDir) {
  $ProfileDir = Join-Path $env:LOCALAPPDATA "TotalControllerAI\cdp-profile-$Port"
}
New-Item -ItemType Directory -Force -Path $ProfileDir | Out-Null

$launchArgs = @(
  "--remote-debugging-port=$Port",
  "--user-data-dir=$ProfileDir",
  "--no-first-run",
  "--no-default-browser-check",
  $Url
)

Start-Process -FilePath $exe -ArgumentList $launchArgs | Out-Null

for ($i = 0; $i -lt 20; $i++) {
  Start-Sleep -Milliseconds 200
  try {
    $ver = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/json/version" -TimeoutSec 1
    if ($ver.webSocketDebuggerUrl) {
      Write-Host "[TotalControllerAI] Launched CDP browser: $($ver.Browser)" -ForegroundColor Green
      Write-Host "  Endpoint : http://127.0.0.1:$Port" -ForegroundColor Cyan
      Write-Host "  Profile  : $ProfileDir" -ForegroundColor Cyan
      Write-Host "  Ready for tca_browser (tabs, navigate, dom-map, click, type, screenshot) in 15-40 ms!" -ForegroundColor Green
      exit 0
    }
  } catch {}
}

Write-Warning "Browser launched ($exe), but CDP endpoint http://127.0.0.1:$Port did not respond within 4s."
exit 1

<#
.SYNOPSIS
  TotalControllerAI Free Offline Voice Push-to-Talk (`integrations/voice-ptt.ps1`).
  Uses built-in Windows Speech Recognition (0 API keys, $0 cost, ~25 MB RAM).
  Copies recognized command to clipboard so you can paste or trigger any connected AI.
#>
param(
  [int]$TimeoutSeconds = 8,
  [switch]$SpeakConfirm
)

$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Speech

$recognizer = New-Object System.Speech.Recognition.SpeechRecognitionEngine
$grammar = New-Object System.Speech.Recognition.DictationGrammar
$recognizer.LoadGrammar($grammar)
$recognizer.SetInputToDefaultAudioDevice()

Write-Host "[TotalControllerAI Voice PTT] Listening for up to $TimeoutSeconds s (100% local, 0 API keys)..." -ForegroundColor Cyan
$result = $recognizer.Recognize([TimeSpan]::FromSeconds($TimeoutSeconds))
$recognizer.Dispose()

if ($null -eq $result -or [string]::IsNullOrWhiteSpace($result.Text)) {
  Write-Host "No speech detected." -ForegroundColor Yellow
  exit 1
}

$text = $result.Text.Trim()
Set-Clipboard -Value $text
Write-Host "[Recognized & Copied to Clipboard]: $text" -ForegroundColor Green

if ($SpeakConfirm) {
  $synth = New-Object System.Speech.Synthesis.SpeechSynthesizer
  $synth.SpeakAsync("Command copied") | Out-Null
}

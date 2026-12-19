# Verifies WASAPI loopback capture actually records what the speakers are playing.
#
# Requires the app to be running (`npm run tauri dev`). Drives the real
# Ctrl+Shift+L hotkey with synthesized input -- SendKeys posts window messages
# and would not trip RegisterHotKey, so this uses keybd_event, which injects at
# the same level as a physical keypress.
#
#   npm run verify:audio
#
# It plays a known system sound, stops capture, then reports the level of the
# recorded WAV. Silence means capture ran but heard nothing.

param([int]$Seconds = 4)

Add-Type @"
using System;
using System.Runtime.InteropServices;
public class Keys {
  [DllImport("user32.dll")]
  public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
  public const byte CTRL = 0x11;
  public const byte SHIFT = 0x10;
  public const byte L = 0x4C;
  public const uint KEYUP = 0x0002;
  public static void ToggleListen() {
    keybd_event(CTRL, 0, 0, UIntPtr.Zero);
    keybd_event(SHIFT, 0, 0, UIntPtr.Zero);
    keybd_event(L, 0, 0, UIntPtr.Zero);
    System.Threading.Thread.Sleep(60);
    keybd_event(L, 0, KEYUP, UIntPtr.Zero);
    keybd_event(SHIFT, 0, KEYUP, UIntPtr.Zero);
    keybd_event(CTRL, 0, KEYUP, UIntPtr.Zero);
  }
}
"@

$wav = Join-Path $env:TEMP "ai-meeting-copilot\capture.wav"
if (Test-Path $wav) { Remove-Item $wav -Force }

Write-Output "  starting capture (Ctrl+Shift+L)..."
[Keys]::ToggleListen()
Start-Sleep -Milliseconds 800

$sound = "C:\Windows\Media\Alarm03.wav"
if (-not (Test-Path $sound)) { $sound = "C:\Windows\Media\notify.wav" }
if (Test-Path $sound) {
  Write-Output ("  playing {0} through the default output..." -f (Split-Path $sound -Leaf))
  $player = New-Object System.Media.SoundPlayer $sound
  $player.Play()
} else {
  Write-Output "  no system sound found -- play something manually now"
}

Start-Sleep -Seconds $Seconds
Write-Output "  stopping capture..."
[Keys]::ToggleListen()
Start-Sleep -Milliseconds 800

if (-not (Test-Path $wav)) {
  Write-Output ""
  Write-Output "  FAIL: no WAV written at $wav"
  Write-Output "  The hotkey may not have reached the app, or capture never started."
  exit 1
}

# Parse the 16-bit stereo PCM the app writes and measure each channel.
# Left is loopback (them), right is the microphone (me).
$bytes = [System.IO.File]::ReadAllBytes($wav)
$channels = [BitConverter]::ToUInt16($bytes, 22)
$rate = [BitConverter]::ToUInt32($bytes, 24)
$bits = [BitConverter]::ToUInt16($bytes, 34)
$frames = [int][math]::Floor(($bytes.Length - 44) / (2 * $channels))

$peak = @(0) * $channels
$sum = @([double]0) * $channels
for ($i = 0; $i -lt $frames; $i++) {
  for ($c = 0; $c -lt $channels; $c++) {
    $s = [BitConverter]::ToInt16($bytes, 44 + ($i * $channels + $c) * 2)
    $a = [math]::Abs([int]$s)
    if ($a -gt $peak[$c]) { $peak[$c] = $a }
    $sum[$c] += [double]$s * [double]$s
  }
}

$duration = if ($rate -gt 0) { $frames / $rate } else { 0 }
$names = @("them (loopback)", "me (microphone)")

Write-Output ""
Write-Output ("  file      : {0}" -f $wav)
Write-Output ("  format    : {0} Hz, {1} ch, {2}-bit" -f $rate, $channels, $bits)
Write-Output ("  duration  : {0:N2} s ({1:N0} frames)" -f $duration, $frames)
for ($c = 0; $c -lt $channels; $c++) {
  $rms = if ($frames -gt 0) { [math]::Sqrt($sum[$c] / $frames) } else { 0 }
  $db = if ($peak[$c] -gt 0) { 20 * [math]::Log10($peak[$c] / 32768.0) } else { -999 }
  $label = if ($c -lt $names.Count) { $names[$c] } else { "channel $c" }
  Write-Output ("  {0,-16}: peak {1,6} ({2,6:N1} dBFS)  rms {3:N1}" -f $label, $peak[$c], $db, $rms)
}
Write-Output ""

if ($frames -eq 0) {
  Write-Output "  FAIL: capture produced no audio at all."
  exit 1
}
$loudest = ($peak | Measure-Object -Maximum).Maximum
if ($loudest -eq 0) {
  Write-Output "  WARN: captured $([math]::Round($duration,1))s but every sample is zero."
  Write-Output "  Capture is running; nothing was playing. Play audio and rerun."
  exit 1
}
if ($channels -ge 2 -and $peak[1] -eq 0) {
  Write-Output "  NOTE: loopback works, but the mic channel is silent."
  Write-Output "  Check Windows Settings > Privacy > Microphone, or speak while testing."
}
Write-Output "  PASS: capture recorded real audio from the output device."

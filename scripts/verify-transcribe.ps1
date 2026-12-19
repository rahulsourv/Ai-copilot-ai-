# End-to-end check of the full pipeline: text-to-speech plays a known sentence
# through the speakers, loopback capture picks it up, and the transcriber turns
# it back into text. If the panel shows roughly the sentence below, every stage
# works -- capture, format conversion, streaming, and the engine.
#
#   npm run verify:transcribe
#
# Requires the app to be running (`npm run tauri dev`) and, for the Deepgram
# engine, DEEPGRAM_API_KEY set in .env at the project root.

param([int]$Pause = 6)

Add-Type -AssemblyName System.Speech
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

# Two sentences with a gap between them, so utterance splitting is visible too:
# a working pipeline produces two separate lines rather than one run-on.
$lines = @(
  "The quarterly revenue forecast shows fifteen percent growth in the northern region.",
  "Can you walk me through the migration timeline before we decide?"
)

Write-Output ""
Write-Output "  Expected transcript:"
foreach ($l in $lines) { Write-Output "    $l" }
Write-Output ""

$speaker = New-Object System.Speech.Synthesis.SpeechSynthesizer
$speaker.SetOutputToDefaultAudioDevice()
$speaker.Rate = 0

Write-Output "  starting capture (Ctrl+Shift+L)..."
[Keys]::ToggleListen()
Start-Sleep -Milliseconds 1500

foreach ($l in $lines) {
  Write-Output "  speaking: $l"
  $speaker.Speak($l)
  # A gap longer than the endpointing threshold, so this reads as two utterances.
  Start-Sleep -Milliseconds 1200
}

Write-Output "  waiting $Pause s for the transcript to settle..."
Start-Sleep -Seconds $Pause

Write-Output "  stopping capture..."
[Keys]::ToggleListen()
$speaker.Dispose()

Write-Output ""
Write-Output "  Compare the overlay's transcript panel against the expected text above."
Write-Output "  Synthesized speech is flat and unnaturally paced, so a couple of wrong"
Write-Output "  words is normal and still counts as a pass -- you are testing the"
Write-Output "  pipeline, not the model's accuracy on real voices."
Write-Output ""

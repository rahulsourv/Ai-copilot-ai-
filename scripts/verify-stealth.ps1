# Verifies the running overlay is invisible to screen capture.
#
# CopyFromScreen is a GDI BitBlt, the same path Zoom / Meet / OBS and the
# Snipping Tool read from. If capture exclusion is working, the saved PNG shows
# whatever is *behind* the overlay, not the overlay itself.
#
#   npm run verify:stealth
#
# This only proves software capture is blocked. A phone camera, an HDMI capture
# card, or a hardware KVM still sees the screen.

param([string]$Out = "stealth-capture.png")

Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class Cap {
  [DllImport("user32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
  public static extern IntPtr FindWindowW(string cls, string name);
  [StructLayout(LayoutKind.Sequential)]
  public struct RECT { public int L; public int T; public int R; public int B; }
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool GetWindowDisplayAffinity(IntPtr h, out uint a);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern IntPtr GetWindowLongPtrW(IntPtr h, int i);
}
"@

# [NullString]::Value, not $null -- PowerShell marshals $null to "" for string
# parameters, and FindWindow would then look for an empty class name.
$hwnd = [Cap]::FindWindowW("Tauri Window", [NullString]::Value)
if ($hwnd -eq [IntPtr]::Zero) {
  Write-Output "FAIL: overlay window not found. Is `npm run tauri dev` running?"
  exit 1
}

$aff = 0
$affOk = [Cap]::GetWindowDisplayAffinity($hwnd, [ref]$aff)
$ex = [Cap]::GetWindowLongPtrW($hwnd, -20).ToInt64()
function Flag($bit) { if (($ex -band $bit) -ne 0) { "yes" } else { "NO" } }

$protected = $affOk -and $aff -eq 0x11
Write-Output ""
Write-Output ("  hidden from capture      : {0}  (affinity 0x{1:X2}, want 0x11)" -f $(if ($protected) { "yes" } else { "NO" }), $aff)
Write-Output ("  out of Alt-Tab           : {0}  (TOOLWINDOW set, APPWINDOW clear)" -f $(if ((($ex -band 0x80) -ne 0) -and (($ex -band 0x40000) -eq 0)) { "yes" } else { "NO" }))
Write-Output ("  never steals focus       : {0}  (NOACTIVATE)" -f (Flag 0x8000000))
Write-Output ("  clicks pass through      : {0}  (TRANSPARENT)" -f (Flag 0x20))
Write-Output ("  on screen right now      : {0}" -f [Cap]::IsWindowVisible($hwnd))

$r = New-Object Cap+RECT
[Cap]::GetWindowRect($hwnd, [ref]$r) | Out-Null
$w = $r.R - $r.L
$h = $r.B - $r.T

$bmp = New-Object System.Drawing.Bitmap($w, $h)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($r.L, $r.T, 0, 0, $bmp.Size)
$g.Dispose()
$bmp.Save((Join-Path (Get-Location) $Out), [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()

Write-Output ""
Write-Output ("  Captured the overlay's {0}x{1} screen region to {2}." -f $w, $h, $Out)
Write-Output "  Open it: the overlay should be absent and the window behind it visible."
Write-Output ""
if (-not $protected) { exit 1 }

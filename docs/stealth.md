# Staying out of capture

Windows composites the window to the physical monitor but omits it from every
capture buffer — Desktop Duplication, Graphics Capture, GDI `BitBlt`. One call
does it:

```c
SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);  // 0x11
```

Tauri exposes this as the `contentProtected` window option (on macOS it maps to
`NSWindow.sharingType = .none`). Three things sit on top of it in
[`src-tauri/src/stealth.rs`](../src-tauri/src/stealth.rs):

- **`WS_EX_TOOLWINDOW` set, `WS_EX_APPWINDOW` cleared** — keeps the overlay out
  of the Alt-Tab switcher. Tauri's `skipTaskbar` only removes the taskbar button
  via `ITaskbarList`; it leaves `WS_EX_APPWINDOW` set, which is what puts a
  window in the switcher.
- **`WS_EX_NOACTIVATE`** — the overlay never becomes the foreground window, so
  it cannot give itself away by stealing focus. Cleared while interactive so the
  text field can take input.
- **`WS_EX_TRANSPARENT`** — clicks pass through to the meeting underneath.

## Ordering matters

tao recomputes `GWL_EXSTYLE` from its own flag model on every window call,
dropping styles it does not know about, so all of the above is re-applied
*after* `show()` and after every `set_ignore_cursor_events()`. Getting this
backwards silently loses the flags — which is why `audit()` reads them back from
the OS instead of trusting the setters.

## Verifying it

```bash
npm run verify:stealth
```

With the app running, this reads the flags back from the OS and then `BitBlt`s
the exact screen rect the overlay occupies to `stealth-capture.png`. If
exclusion is working, that PNG shows the window *behind* the overlay:

```
  hidden from capture      : yes  (affinity 0x11, want 0x11)
  out of Alt-Tab           : yes  (TOOLWINDOW set, APPWINDOW clear)
  never steals focus       : yes  (NOACTIVATE)
  clicks pass through      : yes  (TRANSPARENT)
```

For an end-to-end check, record yourself with OBS or start a Zoom screen share
and confirm the overlay is missing from the preview.

## What this does not cover

Capture exclusion is a compositor feature, not invisibility. It does nothing
against a phone camera pointed at the screen, an HDMI capture card, or a
hardware KVM.

It is also not covert. The flag is readable by any process via
`GetWindowDisplayAffinity`, and managed machines running proctoring or
monitoring agents typically look for the process and the flag rather than at the
pixels. Assume that anything which specifically looks for this will find it.

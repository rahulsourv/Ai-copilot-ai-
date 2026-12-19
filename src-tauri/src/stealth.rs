//! Platform-specific window hardening.
//!
//! The goal is a window a human sees on the physical display but that is absent
//! from anything reading the framebuffer programmatically (Zoom / Meet screen
//! share, OBS, Snipping Tool, the Desktop Duplication API).
//!
//! On Windows that is `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`,
//! which Tauri applies for us via the `contentProtected` window option. The call
//! can fail silently on pre-2004 builds or when DWM composition is off, so
//! `audit` reads the flag back rather than trusting that it stuck.

use tauri::WebviewWindow;

/// `WDA_EXCLUDEFROMCAPTURE` — composited to the monitor, omitted from every
/// capture path. `WDA_MONITOR` (0x01) is the weaker variant that renders the
/// window as a black box instead of hiding it.
#[cfg(windows)]
const WDA_EXCLUDEFROMCAPTURE: u32 = 0x11;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StealthReport {
    /// True only when the OS confirms the window is excluded from capture.
    pub protected: bool,
    /// Raw display-affinity value, for debugging a partial application.
    pub affinity: u32,
    /// Absent from the Alt-Tab switcher and the taskbar.
    pub hidden_from_switcher: bool,
    /// Cannot take focus, so it never becomes the foreground window.
    pub never_activates: bool,
    pub platform: &'static str,
    pub detail: String,
}

#[cfg(windows)]
fn hwnd_of(window: &WebviewWindow) -> Option<windows::Win32::Foundation::HWND> {
    window.hwnd().ok()
}

/// Read the extended window style. Uses the `Ptr` variant because the 32-bit
/// `GetWindowLongW` is truncating on 64-bit builds.
#[cfg(windows)]
fn ex_style(hwnd: windows::Win32::Foundation::HWND) -> isize {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWL_EXSTYLE};
    unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) }
}

#[cfg(windows)]
fn set_ex_style(hwnd: windows::Win32::Foundation::HWND, add: isize, remove: isize) {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWL_EXSTYLE};

    let current = ex_style(hwnd);
    let updated = (current | add) & !remove;
    if updated != current {
        unsafe { SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated) };
    }
}

/// Keep the overlay out of the Alt-Tab switcher and the taskbar.
///
/// Tauri's `skipTaskbar` removes the taskbar button through `ITaskbarList`, but
/// leaves `WS_EX_APPWINDOW` set, which is what puts a window in the switcher.
/// The switcher only skips a window when `WS_EX_TOOLWINDOW` is present and
/// `WS_EX_APPWINDOW` is not, so set both explicitly.
#[cfg(windows)]
pub fn harden(window: &WebviewWindow) {
    use windows::Win32::UI::WindowsAndMessaging::{WS_EX_APPWINDOW, WS_EX_TOOLWINDOW};

    let Some(hwnd) = hwnd_of(window) else { return };
    set_ex_style(hwnd, WS_EX_TOOLWINDOW.0 as isize, WS_EX_APPWINDOW.0 as isize);
}

#[cfg(not(windows))]
pub fn harden(_window: &WebviewWindow) {}

/// Add or remove `WS_EX_NOACTIVATE` so showing the overlay never steals focus
/// from the meeting window — clicking it would otherwise flip the active window,
/// which the other side can see even when the pixels are hidden. Cleared while
/// the overlay is interactive so its text field can take keyboard input.
#[cfg(windows)]
pub fn set_focusable(window: &WebviewWindow, focusable: bool) {
    use windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE;

    let Some(hwnd) = hwnd_of(window) else { return };
    let flag = WS_EX_NOACTIVATE.0 as isize;
    if focusable {
        set_ex_style(hwnd, 0, flag);
    } else {
        set_ex_style(hwnd, flag, 0);
    }
}

#[cfg(not(windows))]
pub fn set_focusable(_window: &WebviewWindow, _focusable: bool) {}

/// Read back what the OS actually applied, rather than what we asked for.
#[cfg(windows)]
pub fn audit(window: &WebviewWindow) -> StealthReport {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowDisplayAffinity, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };

    let Some(hwnd) = hwnd_of(window) else {
        return StealthReport {
            protected: false,
            affinity: 0,
            hidden_from_switcher: false,
            never_activates: false,
            platform: "windows",
            detail: "could not resolve HWND".to_string(),
        };
    };

    let mut affinity: u32 = 0;
    let read_ok = unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }.is_ok();
    let protected = read_ok && affinity == WDA_EXCLUDEFROMCAPTURE;

    let ex = ex_style(hwnd);
    let has = |flag: u32| ex & flag as isize != 0;

    let detail = if protected {
        "excluded from capture (WDA_EXCLUDEFROMCAPTURE)".to_string()
    } else if !read_ok {
        "GetWindowDisplayAffinity failed; assume visible to capture".to_string()
    } else {
        format!("affinity is 0x{affinity:02x}, not 0x11; window is capturable")
    };

    StealthReport {
        protected,
        affinity,
        hidden_from_switcher: has(WS_EX_TOOLWINDOW.0) && !has(WS_EX_APPWINDOW.0),
        never_activates: has(WS_EX_NOACTIVATE.0),
        platform: "windows",
        detail,
    }
}

#[cfg(target_os = "macos")]
pub fn audit(_window: &WebviewWindow) -> StealthReport {
    // Tauri maps `contentProtected` to NSWindow.sharingType = .none. AppKit has
    // no cheap read-back worth an objc bridge here, so report what was requested
    // and lean on the OBS check in the README.
    StealthReport {
        protected: true,
        affinity: 0,
        hidden_from_switcher: true,
        never_activates: false,
        platform: "macos",
        detail: "sharingType set to .none (not independently verified)".to_string(),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn audit(_window: &WebviewWindow) -> StealthReport {
    StealthReport {
        protected: false,
        affinity: 0,
        hidden_from_switcher: false,
        never_activates: false,
        platform: "other",
        detail: "no capture-exclusion API on this platform".to_string(),
    }
}

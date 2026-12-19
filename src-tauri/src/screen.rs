//! Grabbing the candidate's screen so the model can read what is on it.
//!
//! The spoken path only ever hears the interview. A live coding round is mostly
//! *visual*: the problem statement sits in a browser panel, the half-written
//! solution sits in an editor, and the failing assertion sits in a console.
//! None of that reaches a microphone, so this module hands the answer path an
//! image to go with the question.
//!
//! Two properties matter more than anything else here:
//!
//! - **The overlay must not be in the shot.** It already sets
//!   `WDA_EXCLUDEFROMCAPTURE` via `contentProtected`, which excludes it from
//!   Windows Graphics Capture — the same path `xcap` uses. Without that the
//!   model would read its own previous answer back off the screen and start
//!   answering itself.
//! - **Text has to stay legible.** A screenshot squeezed too far turns code into
//!   grey mush and the model invents plausible-looking nonsense rather than
//!   reading what is actually there, which is the worst possible failure for
//!   this feature. Hence a conservative downscale and a high JPEG quality.

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::DynamicImage;
use serde::Serialize;
use xcap::Monitor;

/// Widest the screenshot is sent at. Gemini tiles images at 768px, so 1920
/// costs about six tiles — cheap enough to press the hotkey repeatedly, wide
/// enough that a 14px editor font survives the resize.
const MAX_WIDTH: u32 = 1920;

/// JPEG quality. Small glyphs are exactly what low quality destroys first, and
/// a misread `l` for `1` in someone's code is not worth the saved bytes.
const QUALITY: u8 = 82;

/// One captured screen, ready to attach to a Gemini request.
pub struct Shot {
    pub base64: String,
    pub width: u32,
    pub height: u32,
    pub monitor: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub name: String,
    pub is_primary: bool,
    pub width: u32,
    pub height: u32,
}

/// Every monitor we could capture, for the picker in the settings window.
pub fn monitors() -> Result<Vec<MonitorInfo>, String> {
    let found = Monitor::all().map_err(|e| format!("could not list monitors: {e}"))?;
    Ok(found
        .into_iter()
        .map(|monitor| MonitorInfo {
            name: monitor.name().unwrap_or_else(|_| "unknown".into()),
            is_primary: monitor.is_primary().unwrap_or(false),
            width: monitor.width().unwrap_or(0),
            height: monitor.height().unwrap_or(0),
        })
        .collect())
}

#[tauri::command]
pub fn list_monitors() -> Result<Vec<MonitorInfo>, String> {
    monitors()
}

/// Capture `wanted` by name, or the primary monitor when it is `None`.
///
/// A name that no longer matches anything falls back to the primary screen
/// rather than failing: the user unplugged a display between interviews, and
/// erroring out mid-question would be the least useful possible response.
pub fn capture(wanted: Option<&str>) -> Result<Shot, String> {
    let monitors = Monitor::all().map_err(|e| format!("could not reach the screen: {e}"))?;
    if monitors.is_empty() {
        return Err("No monitor to capture.".into());
    }

    let chosen = wanted
        .and_then(|name| {
            monitors
                .iter()
                .find(|m| m.name().map(|n| n == name).unwrap_or(false))
        })
        .or_else(|| monitors.iter().find(|m| m.is_primary().unwrap_or(false)))
        .unwrap_or(&monitors[0]);

    let name = chosen.name().unwrap_or_else(|_| "screen".into());
    let rgba = chosen
        .capture_image()
        .map_err(|e| format!("could not capture {name}: {e}"))?;

    let (raw_width, raw_height) = (rgba.width(), rgba.height());
    if raw_width == 0 || raw_height == 0 {
        return Err("The screen capture came back empty.".into());
    }

    let image = DynamicImage::ImageRgba8(rgba);
    let image = if raw_width > MAX_WIDTH {
        let height = (raw_height as f32 * (MAX_WIDTH as f32 / raw_width as f32)).round() as u32;
        // Lanczos rather than a cheap filter: this is text, and the whole point
        // is that it stays readable on the other end.
        image.resize_exact(MAX_WIDTH, height.max(1), FilterType::Lanczos3)
    } else {
        image
    };

    // JPEG has no alpha, and the screen has nothing meaningful in that channel.
    let rgb = image.to_rgb8();
    let (width, height) = (rgb.width(), rgb.height());

    let mut buffer = Vec::new();
    JpegEncoder::new_with_quality(&mut buffer, QUALITY)
        .encode_image(&rgb)
        .map_err(|e| format!("could not encode the screenshot: {e}"))?;

    Ok(Shot {
        base64: BASE64.encode(&buffer),
        width,
        height,
        monitor: name,
    })
}

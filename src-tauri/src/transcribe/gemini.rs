//! Streaming speech-to-text via the Gemini Live API.
//!
//! `BidiGenerateContent` takes **mono** 16 kHz PCM, so unlike the Deepgram path
//! there is no multichannel mode to lean on for speaker attribution. Instead
//! each source gets its own connection: loopback on one, the microphone on
//! another, both labelled at the point they are opened.
//!
//! That is the more robust arrangement anyway. The stereo path has to decide
//! every tick how many frames to take from each buffer, and taking the shorter
//! of the two means a stalled or silent source throttles the one that is
//! actually carrying speech. Two connections have nothing to synchronise: a
//! source that goes quiet simply sends nothing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::audio::{AudioState, Source, TARGET_RATE};

use super::{Partial, PARTIAL_EVENT};

/// The Live API asks for 100 ms chunks; larger ones measurably delay the first
/// interim result, which is the number that matters here.
const PUMP: Duration = Duration::from_millis(100);
/// Wait before reconnecting a dropped socket. A meeting outlives any single
/// connection, so dropping out for the rest of it is not acceptable.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
/// Give up after this many consecutive failures, so a revoked key surfaces as
/// an error instead of an endless retry loop.
const MAX_RETRIES: u32 = 5;

pub const MODEL: &str = "models/gemini-3.5-transcribe-live";
pub const ENGINE: &str = "Gemini live transcribe";

fn endpoint(key: &str) -> String {
    format!(
        "wss://generativelanguage.googleapis.com/ws/\
         google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={key}"
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerMessage {
    #[serde(default)]
    setup_complete: Option<serde_json::Value>,
    #[serde(default)]
    server_content: Option<ServerContent>,
    /// Sent shortly before the server closes the connection itself.
    #[serde(default)]
    go_away: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerContent {
    /// Speculative, replaced as the guess improves while someone is talking.
    #[serde(default)]
    interim_input_transcription: Option<Transcription>,
    /// Settled text, emitted when the speaker pauses.
    #[serde(default)]
    input_transcription: Option<Transcription>,
}

#[derive(Debug, Deserialize)]
struct Transcription {
    #[serde(default)]
    text: String,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(default)]
    message: String,
}

/// Convert captured f32 to the little-endian 16-bit PCM the Live API expects.
fn to_pcm16(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

/// Transcribe one source until `stop` is set, reconnecting across drops.
pub async fn run(
    app: AppHandle,
    stop: Arc<AtomicBool>,
    key: String,
    source: Source,
) -> Result<(), String> {
    let mut failures = 0u32;

    while !stop.load(Ordering::Relaxed) {
        match session(&app, &stop, &key, source).await {
            Ok(()) => failures = 0,
            Err(e) => {
                failures += 1;
                // An auth failure will never fix itself, so fail loudly at once
                // rather than burning five retries on it first.
                if failures >= MAX_RETRIES || e.contains("API key") {
                    return Err(e);
                }
                eprintln!(
                    "[transcript] {} stream dropped ({e}); reconnecting",
                    source.label()
                );
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
    }
    Ok(())
}

/// One connection lifetime. Returns Ok when it closed cleanly.
async fn session(
    app: &AppHandle,
    stop: &Arc<AtomicBool>,
    key: &str,
    source: Source,
) -> Result<(), String> {
    let request = endpoint(key)
        .into_client_request()
        .map_err(|e| format!("bad Gemini URL: {e}"))?;

    let (socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(r)
                if r.status() == 400 || r.status() == 401 || r.status() == 403 =>
            {
                "Gemini rejected the API key. Re-paste it in Settings (Ctrl+Shift+,).".to_string()
            }
            other => format!("could not reach Gemini: {other}"),
        })?;

    let (mut writer, mut reader) = socket.split();

    // The socket carries nothing until the model is named, so setup goes first
    // and audio waits for setupComplete to come back.
    let setup = serde_json::json!({
        "setup": {
            "model": MODEL,
            "generationConfig": { "responseModalities": ["TEXT"] },
            "inputAudioTranscription": {}
        }
    });
    writer
        .send(Message::Text(setup.to_string().into()))
        .await
        .map_err(|e| format!("Gemini setup failed: {e}"))?;

    // --- audio pump -------------------------------------------------------
    let pump_app = app.clone();
    let pump_stop = stop.clone();
    let pump = tokio::spawn(async move {
        loop {
            if pump_stop.load(Ordering::Relaxed) {
                let _ = writer
                    .send(Message::Text(
                        r#"{"realtimeInput":{"audioStreamEnd":true}}"#.into(),
                    ))
                    .await;
                break;
            }
            tokio::time::sleep(PUMP).await;

            // Cap one send at a second of audio so a burst after a stall does
            // not arrive as a single oversized frame.
            let samples = pump_app
                .state::<AudioState>()
                .take_source(source, TARGET_RATE);
            if samples.is_empty() {
                continue;
            }

            let payload = serde_json::json!({
                "realtimeInput": {
                    "audio": {
                        "data": BASE64.encode(to_pcm16(&samples)),
                        "mimeType": format!("audio/pcm;rate={TARGET_RATE}")
                    }
                }
            });
            if writer
                .send(Message::Text(payload.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // --- results ----------------------------------------------------------
    let speaker = source.label();
    let mut ready = false;
    let mut result = Ok(());

    while let Some(message) = reader.next().await {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        // The Live API sends JSON as text on some paths and as a binary blob on
        // others, so decode both rather than trusting one framing.
        let raw = match message {
            Ok(Message::Text(t)) => t.to_string(),
            Ok(Message::Binary(b)) => match String::from_utf8(b.to_vec()) {
                Ok(t) => t,
                Err(_) => continue,
            },
            Ok(Message::Close(_)) => break,
            Ok(_) => continue,
            Err(e) => {
                result = Err(format!("Gemini stream error: {e}"));
                break;
            }
        };

        let Ok(message) = serde_json::from_str::<ServerMessage>(&raw) else {
            continue;
        };

        if let Some(error) = message.error {
            result = Err(format!("Gemini: {}", error.message));
            break;
        }
        if message.setup_complete.is_some() && !ready {
            ready = true;
            println!("[transcript] {speaker}: Gemini live session ready");
            let _ = app.emit("transcript:state", true);
            continue;
        }
        if message.go_away.is_some() {
            // Expected: the server rotates long-lived connections. Let the
            // reconnect loop open a fresh one.
            break;
        }

        let Some(content) = message.server_content else {
            continue;
        };

        if let Some(settled) = content.input_transcription {
            let text = settled.text.trim().to_string();
            if !text.is_empty() {
                // Clear this speaker ghost text before the committed line
                // lands, so the two never show at once.
                let _ = app.emit(PARTIAL_EVENT, Partial::cleared(speaker));
                super::publish(app, speaker, text);
            }
        }

        if let Some(interim) = content.interim_input_transcription {
            let text = interim.text.trim().to_string();
            if !text.is_empty() {
                let _ = app.emit(
                    PARTIAL_EVENT,
                    Partial { speaker: speaker.to_string(), text },
                );
            }
        }
    }

    let _ = app.emit(PARTIAL_EVENT, Partial::cleared(speaker));
    pump.abort();
    result
}

//! Streaming speech-to-text via Deepgram Nova-3.
//!
//! Deepgram takes a continuous PCM stream over a WebSocket and does its own
//! endpointing, so unlike the local whisper path this does not pre-segment the
//! audio — chopping it ourselves would only fight Deepgram's own utterance
//! detection and lose the cross-boundary context it uses for punctuation.
//!
//! Two kinds of result come back. Interim results arrive while someone is still
//! talking and are replaced as the guess improves; finals are settled text. The
//! UI shows interims as ghost text and commits on `speech_final`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;

use crate::audio::{AudioState, TARGET_RATE};

use super::{Partial, PARTIAL_EVENT};

/// Deepgram closes an idle socket after ~10 s; stay well inside that.
const KEEPALIVE: Duration = Duration::from_secs(5);
/// How often to forward captured audio. Deepgram wants 20–250 ms chunks.
const PUMP: Duration = Duration::from_millis(150);

fn endpoint() -> String {
    // Two channels -- left is loopback (them), right is the mic (me) -- with
    // multichannel on, so Deepgram returns a separate transcript per channel
    // and each line arrives already attributed to a speaker.
    format!(
        "wss://api.deepgram.com/v1/listen\
         ?model=nova-3\
         &language=en\
         &encoding=linear16\
         &sample_rate={TARGET_RATE}\
         &channels=2\
         &multichannel=true\
         &interim_results=true\
         &smart_format=true\
         &punctuate=true\
         &endpointing=300"
    )
}

#[derive(Debug, Deserialize)]
struct Response {
    #[serde(default)]
    channel: Option<Channel>,
    #[serde(default)]
    is_final: bool,
    #[serde(default)]
    speech_final: bool,
    /// `[channel, total_channels]` — the first element is the one we want.
    #[serde(default)]
    channel_index: Vec<u32>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Channel {
    #[serde(default)]
    alternatives: Vec<Alternative>,
}

#[derive(Debug, Deserialize)]
struct Alternative {
    #[serde(default)]
    transcript: String,
}

/// Convert the captured f32 stream to the little-endian 16-bit PCM Deepgram wants.
fn to_pcm16(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

pub async fn run(app: AppHandle, stop: Arc<AtomicBool>, key: String) -> Result<(), String> {
    let mut request = endpoint()
        .into_client_request()
        .map_err(|e| format!("bad Deepgram URL: {e}"))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Token {key}")
            .parse()
            .map_err(|_| "invalid API key format".to_string())?,
    );

    let (socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(r) if r.status() == 401 => {
                "Deepgram rejected the API key (401).".to_string()
            }
            other => format!("could not reach Deepgram: {other}"),
        })?;

    let (mut writer, mut reader) = socket.split();
    let _ = app.emit("transcript:state", true);

    // --- audio pump -------------------------------------------------------
    let pump_app = app.clone();
    let pump_stop = stop.clone();
    let pump = tokio::spawn(async move {
        let mut idle = Duration::ZERO;
        loop {
            if pump_stop.load(Ordering::Relaxed) {
                // Ask Deepgram to flush what it has rather than dropping the
                // socket mid-utterance and losing the last few words.
                let _ = writer
                    .send(Message::Text(r#"{"type":"CloseStream"}"#.into()))
                    .await;
                break;
            }
            tokio::time::sleep(PUMP).await;

            // Cap a single send at a second of audio so a burst after a
            // stall does not arrive as one oversized frame.
            let samples = pump_app.state::<AudioState>().take_stereo(TARGET_RATE);
            if samples.is_empty() {
                idle += PUMP;
                if idle >= KEEPALIVE {
                    idle = Duration::ZERO;
                    if writer
                        .send(Message::Text(r#"{"type":"KeepAlive"}"#.into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                continue;
            }

            idle = Duration::ZERO;
            if writer
                .send(Message::Binary(to_pcm16(&samples).into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // --- results ----------------------------------------------------------
    // One in-progress utterance per channel: 0 = them, 1 = me. Each channel
    // finalizes on its own schedule, so they cannot share a buffer or a
    // crosstalk would splice the two speakers into one line.
    let mut utterance: [String; 2] = Default::default();
    let mut partial_shown = false;

    while let Some(message) = reader.next().await {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let text = match message {
            Ok(Message::Text(t)) => t,
            Ok(Message::Close(_)) => break,
            Ok(_) => continue,
            Err(e) => return Err(format!("Deepgram stream error: {e}")),
        };

        let Ok(response) = serde_json::from_str::<Response>(&text) else {
            continue;
        };

        if response.kind.as_deref() == Some("Error") {
            return Err(format!(
                "Deepgram: {}",
                response.description.unwrap_or_else(|| text.to_string())
            ));
        }

        let channel = response.channel_index.first().copied().unwrap_or(0) as usize;
        if channel > 1 {
            continue;
        }
        let speaker = if channel == 1 { "me" } else { "them" };

        let fragment = response
            .channel
            .as_ref()
            .and_then(|c| c.alternatives.first())
            .map(|a| a.transcript.trim())
            .unwrap_or("");

        if response.is_final {
            if !fragment.is_empty() {
                if !utterance[channel].is_empty() {
                    utterance[channel].push(' ');
                }
                utterance[channel].push_str(fragment);
            }
            // speech_final marks the end of the utterance, not just of a chunk.
            if response.speech_final && !utterance[channel].is_empty() {
                if partial_shown {
                    let _ = app.emit(PARTIAL_EVENT, Partial::cleared(speaker));
                    partial_shown = false;
                }
                let line = std::mem::take(&mut utterance[channel]);
                super::publish(&app, speaker, line);
            }
        } else if !fragment.is_empty() {
            // Show the in-progress guess, prefixed by anything already settled
            // on the same channel.
            let preview = if utterance[channel].is_empty() {
                fragment.to_string()
            } else {
                format!("{} {}", utterance[channel], fragment)
            };
            partial_shown = true;
            let _ = app.emit(
                PARTIAL_EVENT,
                Partial { speaker: speaker.to_string(), text: preview },
            );
        }
    }

    // Whatever was settled but never got a speech_final still belongs in the log.
    for (channel, line) in utterance.iter_mut().enumerate() {
        if line.is_empty() {
            continue;
        }
        let speaker = if channel == 1 { "me" } else { "them" };
        super::publish(&app, speaker, std::mem::take(line));
    }
    if partial_shown {
        let _ = app.emit(PARTIAL_EVENT, Partial::empty());
    }

    stop.store(true, Ordering::Relaxed);
    let _ = pump.await;
    Ok(())
}

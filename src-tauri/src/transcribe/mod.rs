//! Speech-to-text over the captured audio.
//!
//! Three engines, picked in this order by which key is present:
//!
//! - **Gemini live transcribe** (default) — one WebSocket per source, mono
//!   16 kHz each. Uses the same `GEMINI_API_KEY` as the answer path, so the app
//!   needs one key rather than two.
//! - **Deepgram Nova-3** — one WebSocket carrying both sources as stereo, with
//!   `multichannel=true` returning a transcript per channel. Used when
//!   `DEEPGRAM_API_KEY` is set.
//! - **Local whisper.cpp** — behind the `local-whisper` feature. Nothing leaves
//!   the machine, but it transcribes a buffer in one shot, so audio has to be
//!   pre-split into utterances by [`segmenter`].
//!
//! Whichever engine runs, committed lines go through [`publish`] so the
//! assistant sees every one of them without the engines knowing it exists.

mod deepgram;
mod gemini;
// Only the whisper path consumes this, but keep it compiled in the default
// build so its segmentation tests keep running.
#[cfg_attr(not(feature = "local-whisper"), allow(dead_code))]
mod segmenter;
#[cfg(all(windows, feature = "local-whisper"))]
mod whisper;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::audio::Source;
use crate::settings;

/// Emitted whenever the in-progress guess for a speaker changes.
pub const PARTIAL_EVENT: &str = "transcript:partial";

/// Segment ids have to be unique across engines and across both Gemini
/// connections, so they come from one counter rather than one per stream.
static NEXT_SEGMENT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Segment {
    pub id: u64,
    pub text: String,
    /// "them" (loopback), "me" (mic), or "mixed" when the engine cannot tell
    /// the two apart.
    pub speaker: String,
}

/// An in-progress guess, replaced as it improves and cleared when committed.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Partial {
    pub speaker: String,
    pub text: String,
}

impl Partial {
    /// Empty text tells the UI to drop the ghost line for this speaker. The
    /// speaker is still named, because the other one may still have a live
    /// guess showing that must not be cleared with it.
    pub fn cleared(speaker: &str) -> Self {
        Self { speaker: speaker.to_string(), text: String::new() }
    }

    pub fn empty() -> Self {
        Self { speaker: String::new(), text: String::new() }
    }
}

/// Commit one settled line: number it, show it, and hand it to the assistant.
///
/// Every engine funnels through here so question detection is wired up once
/// rather than in each of them.
pub fn publish(app: &AppHandle, speaker: &str, text: String) {
    let segment = Segment {
        id: NEXT_SEGMENT_ID.fetch_add(1, Ordering::Relaxed),
        text,
        speaker: speaker.to_string(),
    };
    println!("[transcript] {}: {}", segment.speaker, segment.text);
    let _ = app.emit("transcript:segment", segment.clone());
    crate::assistant::on_segment(app, &segment);
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscribeStatus {
    pub running: bool,
    /// Which engine is active, for display.
    pub engine: Option<String>,
}

struct Worker {
    stop: Arc<AtomicBool>,
    engine: String,
}

#[derive(Default)]
pub struct TranscriberState {
    worker: Mutex<Option<Worker>>,
}

/// Spawn one Gemini connection per source that actually opened.
///
/// The mic is optional, so a machine with no usable capture device spends one
/// connection instead of two rather than failing.
fn start_gemini(app: &AppHandle, stop: &Arc<AtomicBool>, key: String) {
    use tauri::Manager;

    let audio = app.state::<crate::audio::AudioState>();
    let mut sources = vec![Source::Them];
    if audio.has_source(Source::Me) {
        sources.push(Source::Me);
    } else {
        println!("[transcript] microphone not captured; transcribing loopback only");
    }

    for source in sources {
        let task_app = app.clone();
        let task_stop = stop.clone();
        let task_key = key.clone();
        // Tauri's runtime, rather than a private one, so these shut down with
        // the app instead of outliving it.
        tauri::async_runtime::spawn(async move {
            if let Err(e) = gemini::run(task_app.clone(), task_stop, task_key, source).await {
                eprintln!("[transcript] {e}");
                let _ = task_app.emit("transcript:error", e);
            }
            let _ = task_app.emit("transcript:state", false);
        });
    }
}

/// A cloud engine with the key to run it.
enum Pick {
    Gemini(String),
    Deepgram(String),
}

/// Which engine a fresh start would use. The setting picks the *order*, not
/// the set: a preferred engine with no key falls through to the other one
/// rather than refusing to transcribe at all, which would be a strange way to
/// punish a half-filled settings page.
fn pick(app: &AppHandle) -> Option<Pick> {
    let gemini = settings::gemini_key(app).map(Pick::Gemini);
    let deepgram = settings::deepgram_key(app).map(Pick::Deepgram);
    if settings::transcribe_engine(app) == "deepgram" {
        deepgram.into_iter().chain(gemini).next()
    } else {
        gemini.into_iter().chain(deepgram).next()
    }
}

const DEEPGRAM_ENGINE: &str = "Deepgram nova-3";

/// The engine that is transcribing right now, or the one that would if
/// listening started now — so the overlay can name it before the first word.
pub fn engine_name(app: &AppHandle) -> Option<String> {
    use tauri::Manager;

    if let Ok(guard) = app.state::<TranscriberState>().worker.lock() {
        if let Some(worker) = guard.as_ref() {
            return Some(worker.engine.clone());
        }
    }
    match pick(app) {
        Some(Pick::Gemini(_)) => Some(gemini::ENGINE.to_string()),
        Some(Pick::Deepgram(_)) => Some(DEEPGRAM_ENGINE.to_string()),
        None => None,
    }
}

#[tauri::command]
pub fn start_transcribing(
    app: AppHandle,
    state: tauri::State<'_, TranscriberState>,
) -> Result<TranscribeStatus, String> {
    let mut guard = state.worker.lock().map_err(|_| "transcriber state poisoned")?;
    if let Some(existing) = guard.as_ref() {
        return Ok(TranscribeStatus {
            running: true,
            engine: Some(existing.engine.clone()),
        });
    }

    let stop = Arc::new(AtomicBool::new(false));

    let first = pick(&app);

    match first {
        Some(Pick::Gemini(key)) => {
            start_gemini(&app, &stop, key);
            let engine = gemini::ENGINE.to_string();
            *guard = Some(Worker { stop, engine: engine.clone() });
            return Ok(TranscribeStatus { running: true, engine: Some(engine) });
        }
        Some(Pick::Deepgram(key)) => {
            let engine = DEEPGRAM_ENGINE.to_string();
            let task_app = app.clone();
            let task_stop = stop.clone();

            tauri::async_runtime::spawn(async move {
                if let Err(e) = deepgram::run(task_app.clone(), task_stop, key).await {
                    eprintln!("[transcript] {e}");
                    let _ = task_app.emit("transcript:error", e);
                }
                let _ = task_app.emit("transcript:state", false);
            });

            *guard = Some(Worker { stop, engine: engine.clone() });
            return Ok(TranscribeStatus { running: true, engine: Some(engine) });
        }
        None => {}
    }

    #[cfg(all(windows, feature = "local-whisper"))]
    {
        let (engine, handle) = whisper::spawn(app.clone(), stop.clone())?;
        drop(handle);
        *guard = Some(Worker { stop, engine: engine.clone() });
        return Ok(TranscribeStatus { running: true, engine: Some(engine) });
    }

    #[cfg(not(all(windows, feature = "local-whisper")))]
    Err("No Gemini API key yet. Press Ctrl+Shift+, to open Settings, paste a \
         key, then press Ctrl+Shift+L again."
        .to_string())
}

#[tauri::command]
pub fn stop_transcribing(state: tauri::State<'_, TranscriberState>) -> Result<(), String> {
    let mut guard = state.worker.lock().map_err(|_| "transcriber state poisoned")?;
    if let Some(worker) = guard.take() {
        // The engine tasks watch this flag and close their own connections.
        worker.stop.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
pub fn transcription_status(state: tauri::State<'_, TranscriberState>) -> TranscribeStatus {
    match state.worker.lock() {
        Ok(guard) => match guard.as_ref() {
            Some(worker) => TranscribeStatus {
                running: true,
                engine: Some(worker.engine.clone()),
            },
            None => TranscribeStatus::default(),
        },
        Err(_) => TranscribeStatus::default(),
    }
}

//! Local speech-to-text with whisper.cpp, behind the `local-whisper` feature.
//!
//! Nothing leaves the machine, but whisper transcribes a buffer in one shot
//! rather than streaming, so audio has to be pre-split into utterances by
//! [`super::segmenter`] before it gets here.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::audio::AudioState;

use super::segmenter::Segmenter;
use super::Segment;

/// How often to pull newly captured audio.
const POLL: Duration = Duration::from_millis(150);

/// Locate the GGML model without depending on the working directory, which
/// differs between `tauri dev` (src-tauri/) and a bundled build.
fn find_model() -> Option<std::path::PathBuf> {
    if let Ok(explicit) = std::env::var("WHISPER_MODEL") {
        let path = std::path::PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }

    let names = ["ggml-base.en.bin", "ggml-small.en.bin", "ggml-tiny.en.bin"];
    let mut roots = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
        }
    }

    for root in roots {
        for dir in root.ancestors().take(5) {
            for name in names {
                let candidate = dir.join("models").join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Text whisper emits for non-speech audio. Dropping these keeps the panel from
/// filling with bracketed noise annotations during silence and music.
fn is_noise(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    let stripped = t.trim_matches(|c: char| "[](){}*".contains(c) || c.is_whitespace());
    stripped.is_empty()
        || (t.starts_with(['[', '(']) && t.ends_with([']', ')']))
        || stripped.eq_ignore_ascii_case("you")
        || stripped.eq_ignore_ascii_case("thank you.")
}

struct Engine {
    state: whisper_rs::WhisperState,
    threads: i32,
}

impl Engine {
    fn load(path: &std::path::Path) -> Result<Self, String> {
        let ctx = WhisperContext::new_with_params(
            &path.to_string_lossy(),
            WhisperContextParameters::default(),
        )
        .map_err(|e| format!("could not load model: {e}"))?;
        let state = ctx
            .create_state()
            .map_err(|e| format!("could not create whisper state: {e}"))?;

        // Leave headroom: the machine is also running a video call.
        let threads = std::thread::available_parallelism()
            .map(|n| (n.get() / 2).clamp(1, 8))
            .unwrap_or(2) as i32;

        Ok(Self { state, threads })
    }

    fn transcribe(&mut self, audio: &[f32]) -> Result<String, String> {
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(self.threads);
        params.set_language(Some("en"));
        params.set_translate(false);
        // Each segment is an independent utterance, so carrying decoder context
        // across them mostly propagates earlier mistakes.
        params.set_no_context(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);

        self.state
            .full(params, audio)
            .map_err(|e| format!("transcription failed: {e}"))?;

        let count = self
            .state
            .full_n_segments()
            .map_err(|e| format!("could not read segments: {e}"))?;

        let mut text = String::new();
        for i in 0..count {
            if let Ok(part) = self.state.full_get_segment_text(i) {
                text.push_str(&part);
            }
        }
        Ok(text.trim().to_string())
    }
}

pub fn spawn(app: AppHandle, stop: Arc<AtomicBool>) -> Result<(String, JoinHandle<()>), String> {
    let model = find_model().ok_or_else(|| {
        "no whisper model found. Run `npm run fetch:model` to download one into models/.".to_string()
    })?;
    let label = model
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    let handle = std::thread::Builder::new()
        .name("whisper".into())
        .spawn(move || {
            if let Err(e) = run(&app, &stop, model) {
                let _ = app.emit("transcript:error", e);
            }
            let _ = app.emit("transcript:state", false);
        })
        .map_err(|e| e.to_string())?;

    Ok((label, handle))
}

fn run(app: &AppHandle, stop: &AtomicBool, model: std::path::PathBuf) -> Result<(), String> {
    let mut engine = Engine::load(&model)?;
    let mut segmenter = Segmenter::new();
    let counter = AtomicU64::new(0);
    let mut was_buffering = false;

    let _ = app.emit("transcript:state", true);

    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);

        let audio = app.state::<AudioState>().take_samples();
        let segments = if audio.is_empty() {
            Vec::new()
        } else {
            segmenter.push(&audio)
        };

        // Let the UI show that speech is being collected before the model has
        // produced anything, so the panel does not look frozen mid-sentence.
        let buffering = segmenter.is_buffering();
        if buffering != was_buffering {
            let _ = app.emit("transcript:partial", if buffering { "…" } else { "" });
            was_buffering = buffering;
        }

        for segment in segments {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            match engine.transcribe(&segment) {
                Ok(text) if !is_noise(&text) => {
                    println!("[transcript] {text}");
                    let _ = app.emit(
                        "transcript:segment",
                        Segment {
                            id: counter.fetch_add(1, Ordering::Relaxed),
                            text,
                        },
                    );
                }
                Ok(_) => {}
                Err(e) => {
                    let _ = app.emit("transcript:error", e);
                }
            }
        }
    }

    let _ = app.emit("transcript:partial", "");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bracketed_annotations_count_as_noise() {
        assert!(is_noise("[BLANK_AUDIO]"));
        assert!(is_noise("(silence)"));
        assert!(is_noise("   "));
        assert!(!is_noise("hello there"));
    }
}

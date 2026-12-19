//! Answering the interviewer, using Gemini.
//!
//! Committed transcript lines arrive here from [`crate::transcribe::publish`].
//! Lines from *them* are classified locally (see [`prompt::classify`]); the ones
//! that look like a question are merged over a short settling window and sent to
//! the first available model in [`MODELS`], whose reply is streamed into the
//! overlay a token at a time so the first sentence is readable long before the
//! last one arrives.
//!
//! Four things exist purely to keep the latency down, because the whole point
//! is to have an answer on screen before the silence gets awkward:
//!
//! - detection is a local string match, not a model round trip;
//! - `thinkingLevel` is pinned low, which is the single biggest lever on
//!   time-to-first-token for these models;
//! - a newer question cancels the one in flight instead of queueing behind it;
//! - a model that turns out to be overloaded is remembered as demoted, so only
//!   the first question of a spike pays for the failed request.

mod prompt;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

use crate::settings;
use crate::transcribe::Segment;

/// Answer models in preference order. Google takes individual models offline
/// under load — `gemini-3.7-flash` returned 503 UNAVAILABLE while 3.6 and 3.5
/// served normally — and "try again later" is not an answer when someone is
/// waiting for you to speak. A question that cannot be answered by the first
/// model drops to the next rather than failing.
pub(crate) const MODELS: &[&str] =
    &["gemini-3.7-flash", "gemini-3.6-flash", "gemini-3.5-flash"];

/// The model named in status output, before any fallback happens.
pub const MODEL: &str = MODELS[0];

/// Thinking tokens count against this budget: a one-word reply from
/// `gemini-3.6-flash` spent 68 of them, so a small cap starves the visible
/// answer and returns an empty stream rather than an error. Generous enough
/// that a full Java solution plus its reasoning fits.
const MAX_OUTPUT_TOKENS: u32 = 8192;

/// How long to wait after the interviewer stops before answering. A question
/// often lands as two or three transcript lines ("So my next question is." /
/// "How would you handle a race condition here?"), and answering the first
/// fragment wastes a request and puts the wrong text on screen.
const SETTLE: Duration = Duration::from_millis(700);
/// The same window in GD mode. Participants think aloud and pause mid-turn far
/// more than an interviewer asking a question, and advice written off half a
/// turn misses the point the speaker was building to.
const GD_SETTLE: Duration = Duration::from_millis(1800);
/// Discussion lines kept in GD mode. Much longer than the interview context:
/// the whole value of a GD suggestion is a point nobody has made yet, which
/// needs the points that *were* made.
const GD_LOG_LINES: usize = 40;
/// Transcript lines kept as context for the next question. Enough for a
/// follow-up ("and what if it fails?") to make sense, short enough to stay fast.
const CONTEXT_LINES: usize = 12;
/// How long to keep using a fallback model before trying the preferred one
/// again. An overload lasts minutes, and re-probing a model that is still down
/// costs a wasted round trip on the very next question.
const DEMOTION: Duration = Duration::from_secs(300);
/// How long a question stays the subject, so a later "now do it in Java" is
/// read as a follow-up to it. Long enough to survive the candidate reading a
/// whole answer aloud and the interviewer reacting; short enough that filler
/// after a long silence is not mistaken for a continuation.
const FOLLOW_UP_WINDOW: Duration = Duration::from_secs(240);

fn client() -> &'static reqwest::Client {
    // One pooled client for the process: a fresh one per question would pay for
    // a new TLS handshake on every answer.
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

fn endpoint(model: &str) -> String {
    format!(
        "https://generativelanguage.googleapis.com/v1beta/models/\
         {model}:streamGenerateContent?alt=sse"
    )
}

/// A failed request, and whether a different model could do better.
struct ApiFailure {
    message: String,
    transient: bool,
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerStart {
    pub id: u64,
    pub question: String,
    /// "coding" or "spoken", so the UI can pick a monospace layout up front
    /// rather than reflowing once the code arrives.
    pub kind: &'static str,
    pub language: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerDelta {
    pub id: u64,
    pub text: String,
}

/// Which model produced this answer, emitted with the first token.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnswerModel {
    pub id: u64,
    pub model: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantStatus {
    /// Whether questions from the interviewer are answered without being asked.
    pub auto: bool,
    /// Group-discussion mode: every participant's turn gets a suggested reply.
    pub gd_mode: bool,
    /// The GD topic, if one was typed with `/gd <topic>`.
    pub gd_topic: String,
    /// Whether a key was found at all. Without one the app still transcribes.
    pub configured: bool,
    pub answering: bool,
    pub model: &'static str,
    pub default_language: String,
    /// Whether a resume has been imported, so the overlay can say when answers
    /// are still generic.
    pub has_profile: bool,
    /// The model answers will come from: the Ollama tag when local, otherwise
    /// the first Gemini model. A per-answer fallback is shown on the answer.
    pub answer_model: String,
    pub answer_local: bool,
    /// Speech-to-text engine: the running one, else the one that would start.
    pub stt_engine: Option<String>,
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

struct Inner {
    auto: bool,
    /// Group-discussion mode, and what it has heard since it was switched on.
    gd_mode: bool,
    gd_topic: String,
    gd_log: VecDeque<String>,
    /// Rolling transcript context, already labelled by speaker.
    context: VecDeque<String>,
    /// Interviewer lines seen since the settling window opened.
    pending: String,
    /// Bumped on every new line. A settling task whose token is stale has been
    /// superseded by a later line and drops what it was about to send.
    token: u64,
    /// Cleared to cancel whichever answer is streaming now.
    active: Option<Arc<AtomicBool>>,
    next_id: u64,
    /// Index into [`MODELS`] to try first. Walks down when a model is
    /// overloaded so later questions stop paying for the same failed request.
    first_choice: usize,
    /// When the demotion happened, so the preferred model gets another go once
    /// the spike has had time to pass.
    demoted_at: Option<Instant>,
    /// The last question actually answered, and when. This is what makes a
    /// follow-up decidable: on its own "now in Java" is noise, and against a
    /// live coding task it is the same task again in another language.
    last_kind: Option<prompt::Kind>,
    last_at: Option<Instant>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            auto: true,
            gd_mode: false,
            gd_topic: String::new(),
            gd_log: VecDeque::new(),
            context: VecDeque::new(),
            pending: String::new(),
            token: 0,
            active: None,
            next_id: 0,
            first_choice: 0,
            demoted_at: None,
            last_kind: None,
            last_at: None,
        }
    }
}

#[derive(Default)]
pub struct AssistantState {
    inner: Mutex<Inner>,
}

impl AssistantState {
    fn remember(&self, speaker: &str, text: &str) {
        let Ok(mut inner) = self.inner.lock() else { return };
        let who = if speaker == "me" { "Candidate" } else { "Interviewer" };
        inner.context.push_back(format!("{who}: {text}"));
        while inner.context.len() > CONTEXT_LINES {
            inner.context.pop_front();
        }
        if inner.gd_mode {
            let who = if speaker == "me" { "Candidate" } else { "Participant" };
            inner.gd_log.push_back(format!("{who}: {text}"));
            while inner.gd_log.len() > GD_LOG_LINES {
                inner.gd_log.pop_front();
            }
        }
    }

    /// The discussion as heard in GD mode, falling back to the ordinary
    /// context for a one-off `/gd` typed outside the mode.
    fn gd_context(&self) -> Vec<String> {
        match self.inner.lock() {
            Ok(inner) if !inner.gd_log.is_empty() => inner.gd_log.iter().cloned().collect(),
            Ok(inner) => inner.context.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    fn gd_topic(&self) -> String {
        self.inner.lock().map(|i| i.gd_topic.clone()).unwrap_or_default()
    }

    fn set_gd_topic(&self, topic: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.gd_topic = topic.trim().to_string();
        }
    }

    fn context(&self) -> Vec<String> {
        match self.inner.lock() {
            Ok(inner) => inner.context.iter().cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    /// What the interviewer is still on, if anything. Expires on its own so a
    /// question from twenty minutes ago never captures an unrelated line.
    fn recent_kind(&self) -> Option<prompt::Kind> {
        let inner = self.inner.lock().ok()?;
        match inner.last_at {
            Some(at) if at.elapsed() < FOLLOW_UP_WINDOW => inner.last_kind,
            _ => None,
        }
    }

    /// Note what was just answered, so the next line has something to follow.
    fn note_kind(&self, kind: prompt::Kind) {
        let Ok(mut inner) = self.inner.lock() else { return };
        inner.last_kind = Some(kind);
        inner.last_at = Some(Instant::now());
    }

    /// Stop whatever is streaming and hand out the flag for the next answer.
    fn begin(&self) -> Option<(u64, Arc<AtomicBool>)> {
        let mut inner = self.inner.lock().ok()?;
        if let Some(previous) = inner.active.take() {
            previous.store(false, Ordering::Relaxed);
        }
        let active = Arc::new(AtomicBool::new(true));
        inner.active = Some(active.clone());
        inner.next_id += 1;
        Some((inner.next_id, active))
    }

    /// Which model to try first, promoting back to the preferred one once the
    /// demotion has aged out.
    fn first_choice(&self) -> usize {
        let Ok(mut inner) = self.inner.lock() else { return 0 };
        if inner.demoted_at.is_some_and(|at| at.elapsed() >= DEMOTION) {
            inner.demoted_at = None;
            inner.first_choice = 0;
        }
        inner.first_choice
    }

    /// Remember which model actually answered, so the next question starts there.
    fn note_choice(&self, rank: usize) {
        let Ok(mut inner) = self.inner.lock() else { return };
        if inner.first_choice == rank {
            return;
        }
        inner.first_choice = rank;
        inner.demoted_at = if rank == 0 { None } else { Some(Instant::now()) };
    }

    fn cancel(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(active) = inner.active.take() {
                active.store(false, Ordering::Relaxed);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Transcript hook
// ---------------------------------------------------------------------------

/// Called for every committed transcript line, whichever engine produced it.
pub fn on_segment(app: &AppHandle, segment: &Segment) {
    let state = app.state::<AssistantState>();
    state.remember(&segment.speaker, &segment.text);

    // Only the interviewer triggers an answer. Answering the candidate would
    // mean answering the answer being read aloud, which loops.
    if segment.speaker != "them" {
        return;
    }

    let (token, gd) = {
        let Ok(mut inner) = state.inner.lock() else { return };
        let gd = inner.gd_mode;
        // GD mode is its own switch: turning it on is the request, so it does
        // not also need auto-answer to be on.
        if !inner.auto && !gd {
            return;
        }
        if !inner.pending.is_empty() {
            inner.pending.push(' ');
        }
        inner.pending.push_str(&segment.text);
        inner.token += 1;
        (inner.token, gd)
    };

    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(if gd { GD_SETTLE } else { SETTLE }).await;

        let question = {
            let state = app.state::<AssistantState>();
            let Ok(mut inner) = state.inner.lock() else { return };
            // A later line arrived while we waited; that task will answer the
            // merged text instead.
            if inner.token != token {
                return;
            }
            std::mem::take(&mut inner.pending)
        };

        // GD mode: every real turn from another participant gets a suggested
        // reply, built from the whole discussion rather than this one line.
        if gd {
            if !prompt::gd_worth_answering(&question) {
                return;
            }
            let topic = app.state::<AssistantState>().gd_topic();
            let request = format!("/gd {topic}").trim().to_string();
            answer_with(&app, request, prompt::Kind::Gd, false, None).await;
            return;
        }

        // Read outside the lock above: a follow-up is judged against whatever
        // was last answered, which the settling window itself never knows.
        let recent = app.state::<AssistantState>().recent_kind();
        let kind = prompt::classify(&question, recent);
        if kind == prompt::Kind::Chatter {
            return;
        }
        let follow_up = prompt::is_follow_up(&question, recent);
        // Opt-in only. A screenshot on every coding question would read the
        // screen during the plain "what is the time complexity" moments too,
        // and each image is quota the user is paying for out of a free tier.
        let shot = if kind == prompt::Kind::Coding && settings::screen_auto(&app) {
            crate::screen::capture(settings::screen_monitor(&app).as_deref())
                .map_err(|e| eprintln!("[screen] auto-capture failed: {e}"))
                .ok()
        } else {
            None
        };
        answer_with(&app, question, kind, follow_up, shot).await;
    });
}

// ---------------------------------------------------------------------------
// Answering
// ---------------------------------------------------------------------------

/// The system instruction for the current session: rules, the candidate, the
/// company and everything prepared before the interview. Built fresh per
/// question so an edit in Settings applies to the very next answer, and shared
/// with the local warm-up so Ollama can reuse its cached copy.
pub fn system_for(app: &AppHandle) -> String {
    let prep = prompt::prep_block(&settings::projects(app), &settings::prep_qa(app));
    prompt::system_instruction(
        &settings::default_language(app),
        &settings::profile(app),
        &settings::company(app),
        &prep,
    )
}

async fn answer(app: &AppHandle, question: String, kind: prompt::Kind, follow_up: bool) {
    answer_with(app, question, kind, follow_up, None).await
}

/// The answer path, optionally carrying a screenshot.
///
/// A shot changes both halves of the request: the user turn becomes one about
/// reading a screen, and the image rides alongside it as a second part. Kind is
/// forced to `Coding` on that path because a screenshot is only ever taken of
/// an editor.
async fn answer_with(
    app: &AppHandle,
    question: String,
    kind: prompt::Kind,
    follow_up: bool,
    shot: Option<crate::screen::Shot>,
) {
    // Before anything else sees it: the overlay shows this text too, and
    // "sequel" on screen next to an answer about SQL looks broken.
    let question = prompt::clean_transcript(&question);
    let local = crate::llm::is_local(app);
    let key = settings::gemini_key(app);
    if key.is_none() && !local {
        let _ = app.emit(
            "answer:error",
            "No Gemini API key yet. Press Ctrl+Shift+, to open Settings and paste one, \
             or switch the answer engine to Local.",
        );
        return;
    }

    let state = app.state::<AssistantState>();
    let Some((id, active)) = state.begin() else { return };

    // Recorded before the request, not after: the next line can arrive while
    // this answer is still streaming, and it still follows this question.
    // A GD request is not a question the interviewer asked, so it must not
    // become the thing the next interviewer line is judged a follow-up of.
    if kind != prompt::Kind::Gd {
        state.note_kind(kind);
    }

    let language = prompt::requested_language(&question);
    let _ = app.emit(
        "answer:start",
        AnswerStart {
            id,
            question: question.clone(),
            kind: match kind {
                prompt::Kind::Coding => "coding",
                prompt::Kind::Gd => "gd",
                _ => "spoken",
            },
            language,
        },
    );

    let context = if kind == prompt::Kind::Gd { state.gd_context() } else { state.context() };
    let default_language = settings::default_language(app);
    let language = language.unwrap_or(&default_language);
    let system = system_for(app);

    // The image goes first: Gemini reads a trailing instruction as applying to
    // the media above it, which is exactly the order we want here.
    let parts = match &shot {
        Some(shot) => vec![
            crate::llm::Part::Image { mime: "image/jpeg".into(), data: shot.base64.clone() },
            crate::llm::Part::Text(prompt::screen_turn(&context, &question, language)),
        ],
        None if kind == prompt::Kind::Gd => vec![crate::llm::Part::Text(prompt::gd_turn(
            &context,
            prompt::gd_topic(&question).unwrap_or(""),
        ))],
        None => vec![crate::llm::Part::Text(prompt::user_turn(
            &context, &question, kind, language, follow_up,
        ))],
    };

    // Code wants to be deterministic; speech wants to sound like a person, and
    // at 0.4 every spoken answer comes out in the same stiff, templated shape.
    let temperature = if kind == prompt::Kind::Coding || shot.is_some() { 0.4 } else { 0.75 };

    if local {
        let model = settings::local_model(app);
        let mut announced = false;
        let result = crate::llm::ollama_stream(
            app,
            &system,
            &parts,
            MAX_OUTPUT_TOKENS,
            temperature,
            &active,
            |text| {
                if !announced {
                    announced = true;
                    let _ = app.emit(
                        "answer:model",
                        AnswerModel { id, model: format!("{model} (local)") },
                    );
                }
                let _ = app.emit("answer:delta", AnswerDelta { id, text: text.to_string() });
            },
        )
        .await;

        match result {
            Ok(()) => {
                if active.load(Ordering::Relaxed) {
                    let _ = app.emit("answer:done", id);
                }
                return;
            }
            // Text already on screen cannot be replaced by a second answer
            // without the candidate losing their place mid-sentence.
            Err(e) if e.emitted || key.is_none() => {
                eprintln!("[answer] local: {}", e.message);
                if active.load(Ordering::Relaxed) {
                    let _ = app.emit("answer:error", e.message);
                }
                return;
            }
            Err(e) => {
                eprintln!("[answer] local failed ({}); falling back to Gemini", e.message);
            }
        }
    }

    let Some(key) = key else { return };
    let parts = crate::llm::gemini_parts(&parts);

    // Walk down the model list while the failures are ones a different model
    // could survive. Falling back costs one extra round trip; waiting out an
    // overloaded model costs the whole answer.
    let mut failure = None;
    let start_at = state.first_choice();
    for (rank, model) in MODELS.iter().enumerate().skip(start_at) {
        match stream(app, &key, id, model, &system, &parts, temperature, &active).await {
            Ok(()) => {
                state.note_choice(rank);
                // A cancelled answer already has a successor on screen, so it
                // must not emit a completion that would clear the new one.
                if active.load(Ordering::Relaxed) {
                    let _ = app.emit("answer:done", id);
                }
                return;
            }
            Err(e) => {
                let last = rank + 1 == MODELS.len();
                eprintln!("[answer] {model}: {}", e.message);
                if !e.transient || last {
                    failure = Some(e);
                    break;
                }
                println!("[answer] {model} unavailable; trying {}", MODELS[rank + 1]);
                failure = Some(e);
            }
        }
    }

    // Everything from here down failed, so the next question should start over
    // at the top rather than inheriting a demotion that did not help.
    state.note_choice(0);
    if let Some(e) = failure {
        if active.load(Ordering::Relaxed) {
            let _ = app.emit("answer:error", e.message);
        }
    }
}

/// POST the turn to one model and forward tokens as they arrive.
async fn stream(
    app: &AppHandle,
    key: &str,
    id: u64,
    model: &str,
    system: &str,
    parts: &serde_json::Value,
    temperature: f32,
    active: &Arc<AtomicBool>,
) -> Result<(), ApiFailure> {
    let body = serde_json::json!({
        "systemInstruction": { "parts": [{ "text": system }] },
        "contents": [{ "role": "user", "parts": parts }],
        "generationConfig": {
            // Low thinking is the single biggest lever on time-to-first-token,
            // and interview answers are recall rather than deduction.
            "thinkingConfig": { "thinkingLevel": "low" },
            "temperature": temperature,
            "maxOutputTokens": MAX_OUTPUT_TOKENS
        }
    });

    let response = client()
        .post(endpoint(model))
        .header("x-goog-api-key", key)
        .json(&body)
        .send()
        .await
        .map_err(|e| ApiFailure {
            // A dead connection is worth retrying elsewhere; a dead network is
            // not, but the next attempt is cheap enough not to tell them apart.
            message: format!("could not reach Gemini: {e}"),
            transient: true,
        })?;

    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            400 | 401 | 403 => ApiFailure {
                message: "Gemini rejected the API key. Re-paste it in Settings                           (Ctrl+Shift+,)."
                    .into(),
                transient: false,
            },
            // Google takes individual models offline under load, so the same
            // key usually works on the next model in the list.
            503 => ApiFailure {
                message: format!("{model} is overloaded right now."),
                transient: true,
            },
            429 => ApiFailure {
                message: format!("Hit the rate limit on {model}."),
                transient: true,
            },
            500..=599 => ApiFailure {
                message: format!("{model} returned {status}."),
                transient: true,
            },
            _ => ApiFailure {
                message: format!(
                    "Gemini returned {status}: {}",
                    response.text().await.unwrap_or_default().trim()
                ),
                transient: false,
            },
        });
    }

    let mut stream = response.bytes_stream();
    // Bytes rather than a String: a chunk boundary can land mid-character, and
    // decoding each chunk on its own would corrupt anything non-ASCII.
    let mut buffer: Vec<u8> = Vec::new();
    // Once any text is on screen, falling back to another model would replay
    // the answer from the start and duplicate what the user is already reading.
    let mut emitted = false;

    while let Some(chunk) = stream.next().await {
        if !active.load(Ordering::Relaxed) {
            return Ok(());
        }
        let chunk = chunk.map_err(|e| ApiFailure {
            message: format!("{model} stream ended early: {e}"),
            transient: !emitted,
        })?;
        buffer.extend_from_slice(&chunk);

        while let Some(newline) = buffer.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=newline).collect();
            let Ok(line) = std::str::from_utf8(&line) else { continue };
            let Some(payload) = line.trim_end().strip_prefix("data:") else {
                continue;
            };
            let payload = payload.trim();
            if payload.is_empty() {
                continue;
            }

            let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
                continue;
            };
            let text: String = value["candidates"][0]["content"]["parts"]
                .as_array()
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect()
                })
                .unwrap_or_default();

            if !text.is_empty() {
                if !emitted {
                    emitted = true;
                    // Tell the UI which model actually answered, so a fallback
                    // is visible rather than silent.
                    let _ = app.emit("answer:model", AnswerModel { id, model: model.to_string() });
                }
                let _ = app.emit("answer:delta", AnswerDelta { id, text });
            }
        }
    }

    // A stream that closes without a single token is the shape a starved token
    // budget takes: 200 OK, no error, nothing to show. Treat it as a failure
    // worth retrying elsewhere rather than leaving "Thinking…" on screen.
    if !emitted {
        return Err(ApiFailure {
            message: format!("{model} returned an empty answer."),
            transient: true,
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Ask something typed into the composer. Always answered, whatever it looks
/// like — the user asked on purpose, so detection does not get a vote.
#[tauri::command]
pub async fn ask(app: AppHandle, question: String) -> Result<(), String> {
    let question = question.trim().to_string();
    if question.is_empty() {
        return Ok(());
    }
    // "/gd" or "/gd <topic>": group-discussion help built from the live
    // transcript, instead of a normal answer.
    if let Some(topic) = prompt::gd_topic(&question) {
        // A typed topic sticks for the rest of the discussion, so the
        // automatic GD replies know it too.
        if !topic.is_empty() {
            app.state::<AssistantState>().set_gd_topic(topic);
        }
        answer(&app, question, prompt::Kind::Gd, false).await;
        return Ok(());
    }
    let recent = app.state::<AssistantState>().recent_kind();
    let kind = match prompt::classify(&question, recent) {
        prompt::Kind::Coding => prompt::Kind::Coding,
        _ => prompt::Kind::Spoken,
    };
    let follow_up = prompt::is_follow_up(&question, recent);
    answer(&app, question, kind, follow_up).await;
    Ok(())
}

/// Read the screen and answer what is on it.
///
/// This is the live-coding path: the problem statement and the candidate's
/// half-written solution are on screen and were never spoken aloud, so no
/// amount of transcript would have caught them. The last interviewer line is
/// still passed along when there is one, because "now make it O(n)" only makes
/// sense together with the code in the shot.
#[tauri::command]
pub async fn answer_screen(app: AppHandle, question: Option<String>) -> Result<(), String> {
    let _ = app.emit("answer:capturing", ());

    let shot = crate::screen::capture(settings::screen_monitor(&app).as_deref())?;
    println!(
        "[screen] captured {} at {}x{}",
        shot.monitor, shot.width, shot.height
    );

    // Whatever the user typed wins; otherwise fall back to the last thing the
    // interviewer said, and if there is nothing at all the prompt tells the
    // model to just solve what it sees.
    let question = question.map(|q| q.trim().to_string()).filter(|q| !q.is_empty());
    let question = question.unwrap_or_else(|| {
        let state = app.state::<AssistantState>();
        state
            .inner
            .lock()
            .ok()
            .and_then(|inner| {
                inner
                    .context
                    .iter()
                    .rev()
                    .find_map(|line| line.strip_prefix("Interviewer: ").map(str::to_string))
            })
            .unwrap_or_default()
    });

    answer_with(&app, question, prompt::Kind::Coding, false, Some(shot)).await;
    Ok(())
}

/// Answer the last thing the interviewer said, even if it did not read as a
/// question. The escape hatch for when detection guesses wrong.
#[tauri::command]
pub async fn answer_last(app: AppHandle) -> Result<(), String> {
    let question = {
        let state = app.state::<AssistantState>();
        let Ok(inner) = state.inner.lock() else {
            return Err("assistant state poisoned".into());
        };
        inner
            .context
            .iter()
            .rev()
            .find_map(|line| line.strip_prefix("Interviewer: ").map(str::to_string))
    };

    let Some(question) = question else {
        return Err("Nothing from the interviewer yet.".into());
    };
    let recent = app.state::<AssistantState>().recent_kind();
    let kind = match prompt::classify(&question, recent) {
        prompt::Kind::Coding => prompt::Kind::Coding,
        _ => prompt::Kind::Spoken,
    };
    let follow_up = prompt::is_follow_up(&question, recent);
    answer(&app, question, kind, follow_up).await;
    Ok(())
}

/// Switch group-discussion mode on or off. Switching on starts a fresh
/// discussion log, so points from a previous GD are never mistaken for points
/// already made in this one.
#[tauri::command]
pub fn set_gd_mode(app: AppHandle, on: bool, topic: Option<String>) -> bool {
    let state = app.state::<AssistantState>();
    let Ok(mut inner) = state.inner.lock() else { return false };
    if on && !inner.gd_mode {
        inner.gd_log.clear();
        inner.pending.clear();
    }
    if !on {
        inner.gd_log.clear();
        inner.gd_topic.clear();
    }
    if let Some(topic) = topic {
        inner.gd_topic = topic.trim().to_string();
    }
    inner.gd_mode = on;
    drop(inner);
    let _ = app.emit("assistant:changed", ());
    on
}

/// Flip GD mode, for the hotkey.
pub fn toggle_gd_mode(app: &AppHandle) -> bool {
    let on = app
        .state::<AssistantState>()
        .inner
        .lock()
        .map(|i| !i.gd_mode)
        .unwrap_or(false);
    set_gd_mode(app.clone(), on, None)
}

#[tauri::command]
pub fn stop_answer(state: tauri::State<'_, AssistantState>) {
    state.cancel();
}

#[tauri::command]
pub fn set_auto_answer(state: tauri::State<'_, AssistantState>, auto: bool) -> bool {
    match state.inner.lock() {
        Ok(mut inner) => {
            inner.auto = auto;
            auto
        }
        Err(_) => false,
    }
}

#[tauri::command]
pub fn assistant_status(
    app: AppHandle,
    state: tauri::State<'_, AssistantState>,
) -> AssistantStatus {
    let (auto, answering, gd_mode, gd_topic) = match state.inner.lock() {
        Ok(inner) => (
            inner.auto,
            inner
                .active
                .as_ref()
                .is_some_and(|a| a.load(Ordering::Relaxed)),
            inner.gd_mode,
            inner.gd_topic.clone(),
        ),
        Err(_) => (false, false, false, String::new()),
    };
    AssistantStatus {
        auto,
        gd_mode,
        gd_topic,
        configured: settings::gemini_key(&app).is_some() || crate::llm::is_local(&app),
        answering,
        model: MODEL,
        default_language: settings::default_language(&app),
        has_profile: !settings::profile(&app).is_empty(),
        answer_model: if crate::llm::is_local(&app) {
            settings::local_model(&app)
        } else {
            MODEL.to_string()
        },
        answer_local: crate::llm::is_local(&app),
        stt_engine: crate::transcribe::engine_name(&app),
    }
}

/// Drop the rolling transcript context, for starting a fresh interview without
/// restarting the app.
#[tauri::command]
pub fn clear_context(state: tauri::State<'_, AssistantState>) {
    if let Ok(mut inner) = state.inner.lock() {
        inner.context.clear();
        inner.gd_log.clear();
        inner.pending.clear();
    }
}

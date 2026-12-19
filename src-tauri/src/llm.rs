//! One door to whichever model writes the text: Gemini over the network, or a
//! local model served by Ollama.
//!
//! Everything that is not the live answer stream goes through [`generate`]:
//! resume and job-description extraction, the prep chat, project analysis.
//! The live answer path in `assistant` keeps its own Gemini streaming loop and
//! uses [`ollama_stream`] for the local case, because that is the one place
//! where first-token latency is the whole point.
//!
//! The local engine falls back to Gemini whenever it cannot serve a request —
//! Ollama not running, the model not pulled, or a PDF it cannot read — as long
//! as a Gemini key exists. A dead local server should cost one failed request,
//! not an unanswered question.

use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::StreamExt;
use serde::Serialize;
use tauri::AppHandle;

use crate::assistant::MODELS;
use crate::settings;

/// Where Ollama listens. 127.0.0.1 rather than `localhost`: on Windows the
/// latter can resolve to ::1 first while Ollama binds IPv4 only, and every
/// request then pays for a failed connection attempt.
const OLLAMA: &str = "http://127.0.0.1:11434";

/// Context window requested from Ollama. It must hold the system prompt with
/// the whole prep pack, the transcript, a screenshot (~2,100 tokens) and the
/// reply. Ollama silently drops the *start* of anything longer — which is the
/// system prompt — so the prep block is budgeted to stay well inside this.
/// Larger windows cost VRAM for the KV cache, and on a 6 GB card that spills
/// layers to the CPU and makes everything slower.
pub const LOCAL_CTX: u32 = 8192;

/// How long Ollama keeps the model in VRAM after a request. Long enough to
/// cover a whole interview, so no question pays the ~4s load.
const KEEP_ALIVE: &str = "90m";

/// One piece of a request.
#[derive(Debug, Clone)]
pub enum Part {
    Text(String),
    /// Base64 image bytes and their MIME type.
    Image { mime: String, data: String },
    /// Base64 PDF. Gemini reads these natively; the local model cannot.
    Pdf(String),
}

pub struct Request {
    pub system: String,
    pub parts: Vec<Part>,
    pub max_tokens: u32,
    /// Ask for a JSON object back.
    pub json: bool,
    pub temperature: f32,
}

fn client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(reqwest::Client::new)
}

pub fn is_local(app: &AppHandle) -> bool {
    settings::answer_engine(app) == "local"
}

/// Generate a whole reply, on whichever engine is selected.
pub async fn generate(app: &AppHandle, request: &Request) -> Result<String, String> {
    let has_pdf = request.parts.iter().any(|p| matches!(p, Part::Pdf(_)));
    let local = is_local(app);

    if local && !has_pdf {
        match ollama_generate(app, request).await {
            Ok(text) => return Ok(text),
            Err(e) => match settings::gemini_key(app) {
                Some(key) => {
                    eprintln!("[llm] local model failed ({e}); falling back to Gemini");
                    return gemini_generate(&key, request).await;
                }
                None => return Err(e),
            },
        }
    }

    let key = settings::gemini_key(app).ok_or_else(|| {
        if has_pdf && local {
            "The local model cannot read PDF files. Paste your resume as text instead, \
             or add a Gemini key on the Key tab."
                .to_string()
        } else {
            "Add a Gemini key on the Key tab, or switch the answer engine to Local.".to_string()
        }
    })?;
    gemini_generate(&key, request).await
}

// ---------------------------------------------------------------------------
// Gemini
// ---------------------------------------------------------------------------

pub fn gemini_parts(parts: &[Part]) -> serde_json::Value {
    serde_json::Value::Array(
        parts
            .iter()
            .map(|part| match part {
                Part::Text(text) => serde_json::json!({ "text": text }),
                Part::Image { mime, data } => {
                    serde_json::json!({ "inlineData": { "mimeType": mime, "data": data } })
                }
                Part::Pdf(data) => serde_json::json!({
                    "inlineData": { "mimeType": "application/pdf", "data": data }
                }),
            })
            .collect(),
    )
}

/// POST one non-streaming turn and return the text. Walks the same model list
/// the answer path uses, for the same reason: Google takes individual models
/// offline under load and the next one down usually serves fine.
pub async fn gemini_generate(key: &str, request: &Request) -> Result<String, String> {
    let mut generation = serde_json::json!({
        // Thinking tokens are drawn from the same budget as the reply, so a
        // high level here can starve a long extraction into an empty response.
        "thinkingConfig": { "thinkingLevel": "low" },
        "temperature": request.temperature,
        "maxOutputTokens": request.max_tokens
    });
    if request.json {
        generation["responseMimeType"] = serde_json::json!("application/json");
    }

    let body = serde_json::json!({
        "systemInstruction": { "parts": [{ "text": request.system }] },
        "contents": [{ "role": "user", "parts": gemini_parts(&request.parts) }],
        "generationConfig": generation
    });

    let mut last = String::from("no model was reachable");
    for model in MODELS {
        let url = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
        );
        let response = match client()
            .post(url)
            .header("x-goog-api-key", key)
            .json(&body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                last = format!("could not reach Gemini: {e}");
                continue;
            }
        };

        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            last = match status.as_u16() {
                // Not worth trying another model: the key is the problem.
                400 | 401 | 403 => {
                    return Err("Gemini rejected the API key. Re-check it on the Key tab.".into())
                }
                429 => format!("{model} is over its quota right now."),
                503 => format!("{model} is overloaded right now."),
                _ => format!("{model} returned {status}: {}", detail.trim()),
            };
            continue;
        }

        let value: serde_json::Value = match response.json().await {
            Ok(value) => value,
            Err(e) => {
                last = format!("{model} returned something unreadable: {e}");
                continue;
            }
        };

        let text: String = value["candidates"][0]["content"]["parts"]
            .as_array()
            .map(|parts| parts.iter().filter_map(|p| p["text"].as_str()).collect())
            .unwrap_or_default();

        if text.trim().is_empty() {
            // The shape a starved token budget takes: 200 OK, nothing in it.
            let reason = value["candidates"][0]["finishReason"]
                .as_str()
                .unwrap_or("unknown");
            last = format!("{model} returned an empty response ({reason}).");
            continue;
        }
        return Ok(text);
    }
    Err(last)
}

// ---------------------------------------------------------------------------
// Ollama
// ---------------------------------------------------------------------------

fn ollama_body(
    model: &str,
    system: &str,
    parts: &[Part],
    max_tokens: u32,
    temperature: f32,
    json: bool,
    stream: bool,
) -> Result<serde_json::Value, String> {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for part in parts {
        match part {
            Part::Text(t) => text.push(t.as_str()),
            // Ollama wants bare base64 and works out the format itself.
            Part::Image { data, .. } => images.push(data.as_str()),
            Part::Pdf(_) => return Err("The local model cannot read PDF files.".into()),
        }
    }

    let mut user = serde_json::json!({ "role": "user", "content": text.join("\n\n") });
    if !images.is_empty() {
        user["images"] = serde_json::json!(images);
    }

    let mut body = serde_json::json!({
        "model": model,
        "stream": stream,
        // Only meaningful for thinking models; harmless on the instruct build
        // and a safety net if someone points this at a thinking tag.
        "think": false,
        "keep_alive": KEEP_ALIVE,
        "options": {
            "temperature": temperature,
            "num_ctx": LOCAL_CTX,
            "num_predict": max_tokens
        },
        "messages": [{ "role": "system", "content": system }, user]
    });
    if json {
        body["format"] = serde_json::json!("json");
    }
    Ok(body)
}

fn connect_error(e: reqwest::Error) -> String {
    if e.is_connect() && !crate::local_setup::ollama_installed() {
        "The local AI is not installed yet. Open Settings (Ctrl+Shift+,) and press \
         Install on the Session tab."
            .into()
    } else if e.is_connect() {
        "Ollama is not running. Open the Ollama app, then try again.".into()
    } else {
        format!("Could not reach Ollama: {e}")
    }
}

/// Turn an Ollama error body into something the user can act on.
async fn http_error(model: &str, response: reqwest::Response) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if body.contains("not found") {
        format!("The local model {model} is not installed. In a terminal run: ollama pull {model}")
    } else {
        format!("Ollama returned {status}: {}", body.trim())
    }
}

pub async fn ollama_generate(app: &AppHandle, request: &Request) -> Result<String, String> {
    let model = settings::local_model(app);
    let body = ollama_body(
        &model,
        &request.system,
        &request.parts,
        request.max_tokens,
        request.temperature,
        request.json,
        false,
    )?;

    let response = client()
        .post(format!("{OLLAMA}/api/chat"))
        .json(&body)
        .send()
        .await
        .map_err(connect_error)?;
    if !response.status().is_success() {
        return Err(http_error(&model, response).await);
    }

    let value: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("Ollama returned something unreadable: {e}"))?;
    let text = value["message"]["content"].as_str().unwrap_or_default();
    if text.trim().is_empty() {
        return Err(format!("{model} returned an empty response."));
    }
    Ok(text.to_string())
}

/// A failed local stream, and whether any text reached the screen before it
/// died — which decides whether falling back to Gemini is still an option.
pub struct StreamFailure {
    pub message: String,
    pub emitted: bool,
}

/// Stream a reply from Ollama, handing each fragment to `on_text` as it lands.
pub async fn ollama_stream(
    app: &AppHandle,
    system: &str,
    parts: &[Part],
    max_tokens: u32,
    temperature: f32,
    active: &AtomicBool,
    mut on_text: impl FnMut(&str),
) -> Result<(), StreamFailure> {
    let fail = |message: String, emitted: bool| StreamFailure { message, emitted };
    let model = settings::local_model(app);
    let body = ollama_body(&model, system, parts, max_tokens, temperature, false, true)
        .map_err(|e| fail(e, false))?;

    let response = client()
        .post(format!("{OLLAMA}/api/chat"))
        .json(&body)
        .send()
        .await
        .map_err(|e| fail(connect_error(e), false))?;
    if !response.status().is_success() {
        return Err(fail(http_error(&model, response).await, false));
    }

    // Ollama streams newline-delimited JSON. Bytes, not a String, for the same
    // reason as the Gemini path: a chunk can end mid-character.
    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut emitted = false;

    while let Some(chunk) = stream.next().await {
        if !active.load(Ordering::Relaxed) {
            return Ok(());
        }
        let chunk = chunk.map_err(|e| fail(format!("Ollama stream ended early: {e}"), emitted))?;
        buffer.extend_from_slice(&chunk);

        while let Some(newline) = buffer.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=newline).collect();
            let Ok(line) = std::str::from_utf8(&line) else { continue };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let Some(error) = value["error"].as_str() {
                return Err(fail(format!("Ollama: {error}"), emitted));
            }
            if let Some(text) = value["message"]["content"].as_str() {
                if !text.is_empty() {
                    emitted = true;
                    on_text(text);
                }
            }
        }
    }

    if !emitted {
        return Err(fail(format!("{model} returned an empty answer."), false));
    }
    Ok(())
}

/// Load the model and push the system prompt through it once, so the first
/// real question neither waits for the ~4s model load nor pays to read a
/// prompt that Ollama can reuse from its cache afterwards.
pub async fn warm_local(app: &AppHandle, system: &str) {
    let model = settings::local_model(app);
    let Ok(body) = ollama_body(
        &model,
        system,
        &[Part::Text("Reply with OK.".into())],
        1,
        0.0,
        false,
        false,
    ) else {
        return;
    };
    let started = std::time::Instant::now();
    match client().post(format!("{OLLAMA}/api/chat")).json(&body).send().await {
        Ok(r) if r.status().is_success() => {
            println!("[llm] warmed {model} in {:.1}s", started.elapsed().as_secs_f32())
        }
        Ok(r) => eprintln!("[llm] warm-up failed: {}", http_error(&model, r).await),
        Err(e) => eprintln!("[llm] warm-up failed: {}", connect_error(e)),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalStatus {
    pub running: bool,
    pub model: String,
    pub installed: bool,
    /// Every model Ollama has, so a typo in the tag is easy to spot.
    pub available: Vec<String>,
}

/// Whether Ollama is up and has the configured model pulled.
#[tauri::command]
pub async fn local_status(app: AppHandle) -> LocalStatus {
    let model = settings::local_model(&app);
    let response = client().get(format!("{OLLAMA}/api/tags")).send().await;
    let Ok(response) = response else {
        return LocalStatus { running: false, model, installed: false, available: Vec::new() };
    };
    let value: serde_json::Value = response.json().await.unwrap_or_default();
    let available: Vec<String> = value["models"]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter_map(|m| m["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    // A tag without an explicit version is stored as ":latest".
    let installed = available
        .iter()
        .any(|name| name == &model || name == &format!("{model}:latest"));
    LocalStatus { running: true, model, installed, available }
}

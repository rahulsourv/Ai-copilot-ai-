//! Persisted, user-editable configuration: API keys and the candidate profile.
//!
//! The app used to read its keys out of a `.env` next to the source tree, which
//! works while you own the checkout and not at all once the app ships as an
//! installer. Everything a distributed copy needs now lives in
//! `%APPDATA%/<identifier>/settings.json`, written from the setup window.
//!
//! Lookup order for a key is settings file -> process env -> `.env`, so a
//! developer's existing environment keeps working untouched and a shipped copy
//! falls straight through to whatever the user pasted.
//!
//! The file is plain JSON in the user's own roaming profile, which is the same
//! protection Tauri's store plugin and most Electron apps give a token. It is
//! not protection against another process running as that same user.

use std::path::PathBuf;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::config::env_var;

/// Coding language used when neither the interviewer nor the profile names one.
pub const FALLBACK_LANGUAGE: &str = "Java";

/// What the model is told about the candidate. Everything here is derived from
/// an uploaded resume and then editable by hand, because extraction is never
/// perfect and the user knows their own history better than the model does.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Profile {
    /// Candidate name, used to address them in the prep chat.
    pub name: String,
    /// One-line "Backend engineer, 4 years, Java/Spring" summary.
    pub headline: String,
    /// The distilled profile card injected into the interview system prompt.
    /// Deliberately short: it rides every answer, so it has to stay cheap.
    pub card: String,
    /// Facts the user added by hand, for anything the resume left out.
    pub facts: Vec<String>,
    /// Full resume text. Only used by the prep chat, never by the answer path.
    pub resume_text: String,
    pub resume_name: String,
    pub imported_at: String,
}

impl Profile {
    pub fn is_empty(&self) -> bool {
        self.card.trim().is_empty() && self.facts.is_empty()
    }
}

/// Who the candidate is interviewing with. Same shape as [`Profile`]: a blob
/// the user pastes, a short card distilled from it that rides the prompt, and
/// hand-written notes for whatever the posting left out.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Company {
    pub name: String,
    /// The role being interviewed for, e.g. "Backend Engineer II".
    pub role: String,
    /// The job description as pasted. Kept for the coach chat only.
    pub source_text: String,
    /// The distilled brief injected into the interview system prompt.
    pub card: String,
    /// Notes the user added by hand: interviewer names, round format, anything.
    pub notes: Vec<String>,
    /// The company's site, read alongside the posting when the brief is built.
    pub website: String,
}

impl Company {
    pub fn is_empty(&self) -> bool {
        self.name.trim().is_empty() && self.card.trim().is_empty() && self.notes.is_empty()
    }
}

/// One prepared question and the answer the candidate would give.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Qa {
    pub q: String,
    pub a: String,
}

/// A project the candidate expects to be grilled on.
///
/// The notes are the candidate's own words; everything else is generated from
/// the repository before the interview, so that "why did you cache this?" has
/// an answer grounded in the actual code instead of one improvised on the spot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Project {
    pub name: String,
    /// A public GitHub URL. Optional: notes alone still produce a brief.
    pub repo: String,
    /// What the candidate built and what their part in it was.
    pub notes: String,
    pub brief: String,
    pub stack: Vec<String>,
    pub qa: Vec<Qa>,
    pub analyzed_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    gemini_key: String,
    deepgram_key: String,
    /// Empty means "fall back to [`FALLBACK_LANGUAGE`]".
    default_language: String,
    profile: Profile,
    company: Company,
    /// Attach a screenshot automatically whenever a coding question is
    /// detected. Off by default: every image costs tokens, and the free tier
    /// is the whole reason this app asks the user for their own key.
    screen_auto: bool,
    /// Monitor to grab, by name. Empty means the primary one. A name survives
    /// replugging a second display, where an index does not.
    screen_monitor: String,
    /// Which engine transcribes: "auto", "gemini" or "deepgram".
    ///
    /// This is a quota lever, not a quality one. Transcription runs
    /// continuously for the whole interview while answers are a few dozen
    /// sparse requests, so speech is what actually exhausts a free tier.
    /// Moving it to a second provider leaves the Gemini budget for the part
    /// where latency matters.
    transcribe_engine: String,
    /// Who writes answers: "gemini" or "local" (Ollama). Empty means Gemini,
    /// which is what every install before this setting existed was using.
    answer_engine: String,
    /// The Ollama model tag used when the engine is local.
    local_model: String,
    projects: Vec<Project>,
    /// Prepared answers to the questions every interview asks — "tell me about
    /// yourself", "why this company" — written from the resume, the projects
    /// and the company before the session starts.
    prep_qa: Vec<Qa>,
    prepared_at: String,
    /// The user cancelled the automatic local-AI install; do not restart it.
    local_setup_declined: bool,
}

#[derive(Default)]
pub struct SettingsState {
    inner: RwLock<Settings>,
}

// ---------------------------------------------------------------------------
// Disk
// ---------------------------------------------------------------------------

fn path(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join("settings.json"))
}

/// Read the settings file into state. Called once at startup; a missing or
/// corrupt file is not an error, it just means "nothing configured yet".
pub fn load(app: &AppHandle) {
    let Some(path) = path(app) else { return };
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    match serde_json::from_str::<Settings>(&text) {
        Ok(settings) => {
            if let Ok(mut guard) = app.state::<SettingsState>().inner.write() {
                *guard = settings;
            }
        }
        // Never print the file itself in this arm: it holds the key.
        Err(e) => eprintln!("[settings] ignoring unreadable settings.json: {e}"),
    }
}

fn read(app: &AppHandle) -> Settings {
    app.state::<SettingsState>()
        .inner
        .read()
        .map(|settings| settings.clone())
        .unwrap_or_default()
}

fn persist(app: &AppHandle) -> Result<(), String> {
    let path = path(app).ok_or("no config directory available")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("could not create {dir:?}: {e}"))?;
    }
    let text = serde_json::to_string_pretty(&read(app)).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| format!("could not write settings: {e}"))
}

fn update<T>(app: &AppHandle, edit: impl FnOnce(&mut Settings) -> T) -> Result<T, String> {
    let out = {
        let state = app.state::<SettingsState>();
        let mut guard = state.inner.write().map_err(|_| "settings state poisoned")?;
        edit(&mut guard)
    };
    persist(app)?;
    // Both windows show settings-derived state (the overlay names the engines
    // in use), so tell them to re-read rather than letting them go stale.
    let _ = app.emit("settings:changed", ());
    Ok(out)
}

// ---------------------------------------------------------------------------
// Lookups used by the rest of the app
// ---------------------------------------------------------------------------

fn stored(app: &AppHandle, pick: impl Fn(&Settings) -> &str) -> Option<String> {
    let settings = read(app);
    let value = pick(&settings).trim().to_string();
    (!value.is_empty()).then_some(value)
}

pub fn gemini_key(app: &AppHandle) -> Option<String> {
    stored(app, |s| &s.gemini_key).or_else(|| env_var("GEMINI_API_KEY"))
}

pub fn deepgram_key(app: &AppHandle) -> Option<String> {
    stored(app, |s| &s.deepgram_key).or_else(|| env_var("DEEPGRAM_API_KEY"))
}

pub fn default_language(app: &AppHandle) -> String {
    stored(app, |s| &s.default_language).unwrap_or_else(|| FALLBACK_LANGUAGE.to_string())
}

pub fn profile(app: &AppHandle) -> Profile {
    read(app).profile
}

pub fn company(app: &AppHandle) -> Company {
    read(app).company
}

pub fn screen_auto(app: &AppHandle) -> bool {
    read(app).screen_auto
}

pub fn screen_monitor(app: &AppHandle) -> Option<String> {
    stored(app, |s| &s.screen_monitor)
}

pub fn transcribe_engine(app: &AppHandle) -> String {
    stored(app, |s| &s.transcribe_engine).unwrap_or_else(|| "auto".to_string())
}

/// Tag the Ollama path uses when nothing else is configured. The instruct
/// build, not the plain `qwen3-vl:4b` tag: that one is the *thinking* variant,
/// which ignores `think: false` and spent 45s reasoning without writing a line
/// of code when tested on a real screenshot.
pub const DEFAULT_LOCAL_MODEL: &str = "qwen3-vl:4b-instruct";

pub fn answer_engine(app: &AppHandle) -> String {
    stored(app, |s| &s.answer_engine).unwrap_or_else(|| "gemini".to_string())
}

pub fn local_model(app: &AppHandle) -> String {
    stored(app, |s| &s.local_model).unwrap_or_else(|| DEFAULT_LOCAL_MODEL.to_string())
}

pub fn projects(app: &AppHandle) -> Vec<Project> {
    read(app).projects
}

pub fn prep_qa(app: &AppHandle) -> Vec<Qa> {
    read(app).prep_qa
}

// ---------------------------------------------------------------------------
// Views handed to the frontend
// ---------------------------------------------------------------------------

/// Never send a key back to the webview. A four-character tail is enough for
/// the user to recognise which key is installed, and nothing downstream needs
/// the value itself.
fn hint(key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    match key.char_indices().nth_back(3) {
        Some((at, _)) => format!("...{}", &key[at..]),
        None => "...".to_string(),
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsView {
    pub gemini_configured: bool,
    pub gemini_hint: String,
    /// "settings", "env" or "none", so the setup window can explain why a key
    /// it does not itself hold is nevertheless working.
    pub gemini_source: &'static str,
    pub deepgram_configured: bool,
    pub deepgram_hint: String,
    pub deepgram_source: &'static str,
    pub default_language: String,
    pub profile: Profile,
    pub company: Company,
    pub screen_auto: bool,
    pub screen_monitor: String,
    pub transcribe_engine: String,
    pub answer_engine: String,
    pub local_model: String,
    pub projects: Vec<Project>,
    pub prep_qa: Vec<Qa>,
    pub prepared_at: String,
    pub config_path: String,
}

fn source(stored: bool, env: bool) -> &'static str {
    if stored {
        "settings"
    } else if env {
        "env"
    } else {
        "none"
    }
}

pub fn view(app: &AppHandle) -> SettingsView {
    let settings = read(app);
    let gemini_stored = !settings.gemini_key.trim().is_empty();
    let deepgram_stored = !settings.deepgram_key.trim().is_empty();
    let gemini_env = env_var("GEMINI_API_KEY").is_some();
    let deepgram_env = env_var("DEEPGRAM_API_KEY").is_some();

    SettingsView {
        gemini_configured: gemini_stored || gemini_env,
        gemini_hint: hint(&settings.gemini_key),
        gemini_source: source(gemini_stored, gemini_env),
        deepgram_configured: deepgram_stored || deepgram_env,
        deepgram_hint: hint(&settings.deepgram_key),
        deepgram_source: source(deepgram_stored, deepgram_env),
        default_language: if settings.default_language.trim().is_empty() {
            FALLBACK_LANGUAGE.to_string()
        } else {
            settings.default_language.clone()
        },
        profile: settings.profile,
        company: settings.company,
        screen_auto: settings.screen_auto,
        screen_monitor: settings.screen_monitor,
        transcribe_engine: if settings.transcribe_engine.trim().is_empty() {
            "auto".to_string()
        } else {
            settings.transcribe_engine.clone()
        },
        answer_engine: answer_engine(app),
        local_model: local_model(app),
        projects: settings.projects,
        prep_qa: settings.prep_qa,
        prepared_at: settings.prepared_at,
        config_path: path(app)
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn settings_view(app: AppHandle) -> SettingsView {
    view(&app)
}

/// One cheap authenticated call, so a bad paste is caught at paste time rather
/// than in the middle of an interview. Listing models costs no tokens.
async fn check_key(key: &str) -> Result<(), String> {
    let response = reqwest::Client::new()
        .get("https://generativelanguage.googleapis.com/v1beta/models")
        .header("x-goog-api-key", key)
        .send()
        .await
        .map_err(|e| format!("Could not reach Google: {e}"))?;

    match response.status().as_u16() {
        200 => Ok(()),
        400 | 401 | 403 => Err("Google rejected that key. Check you copied all of it.".into()),
        429 => Err("That key is over its quota right now. It is valid, but Google is throttling it.".into()),
        other => Err(format!("Google returned {other} while checking the key.")),
    }
}

#[tauri::command]
pub async fn save_gemini_key(app: AppHandle, key: String) -> Result<SettingsView, String> {
    let key = key.trim().to_string();
    if key.is_empty() {
        return Err("Paste a key first.".into());
    }
    check_key(&key).await?;
    update(&app, |s| s.gemini_key = key)?;
    Ok(view(&app))
}

#[tauri::command]
pub fn save_deepgram_key(app: AppHandle, key: String) -> Result<SettingsView, String> {
    update(&app, |s| s.deepgram_key = key.trim().to_string())?;
    Ok(view(&app))
}

#[tauri::command]
pub fn clear_gemini_key(app: AppHandle) -> Result<SettingsView, String> {
    update(&app, |s| s.gemini_key.clear())?;
    Ok(view(&app))
}

#[tauri::command]
pub fn set_default_language(app: AppHandle, language: String) -> Result<SettingsView, String> {
    update(&app, |s| s.default_language = language.trim().to_string())?;
    Ok(view(&app))
}

/// Save the hand-edited card and facts. Extraction writes these too, but the
/// user gets the last word on what the model is told about them.
#[tauri::command]
pub fn save_profile(
    app: AppHandle,
    card: String,
    facts: Vec<String>,
) -> Result<SettingsView, String> {
    update(&app, |s| {
        s.profile.card = card.trim().to_string();
        s.profile.facts = facts
            .into_iter()
            .map(|fact| fact.trim().to_string())
            .filter(|fact| !fact.is_empty())
            .collect();
    })?;
    Ok(view(&app))
}

#[tauri::command]
pub fn clear_profile(app: AppHandle) -> Result<SettingsView, String> {
    update(&app, |s| s.profile = Profile::default())?;
    Ok(view(&app))
}

/// Save the hand-edited company brief and notes.
#[tauri::command]
pub fn save_company(
    app: AppHandle,
    name: String,
    role: String,
    card: String,
    notes: Vec<String>,
) -> Result<SettingsView, String> {
    update(&app, |s| {
        s.company.name = name.trim().to_string();
        s.company.role = role.trim().to_string();
        s.company.card = card.trim().to_string();
        s.company.notes = notes
            .into_iter()
            .map(|note| note.trim().to_string())
            .filter(|note| !note.is_empty())
            .collect();
    })?;
    Ok(view(&app))
}

/// Wipe the company between interviews. The profile is the candidate and
/// outlives any one application; the company is per-interview and should not
/// quietly leak into the next one.
#[tauri::command]
pub fn clear_company(app: AppHandle) -> Result<SettingsView, String> {
    update(&app, |s| s.company = Company::default())?;
    Ok(view(&app))
}

#[tauri::command]
pub fn set_transcribe_engine(app: AppHandle, engine: String) -> Result<SettingsView, String> {
    let engine = engine.trim().to_string();
    if !["auto", "gemini", "deepgram"].contains(&engine.as_str()) {
        return Err(format!("Unknown transcription engine: {engine}"));
    }
    update(&app, |s| s.transcribe_engine = engine)?;
    Ok(view(&app))
}

#[tauri::command]
pub fn set_screen_auto(app: AppHandle, auto: bool) -> Result<SettingsView, String> {
    update(&app, |s| s.screen_auto = auto)?;
    Ok(view(&app))
}

#[tauri::command]
pub fn set_screen_monitor(app: AppHandle, monitor: String) -> Result<SettingsView, String> {
    update(&app, |s| s.screen_monitor = monitor.trim().to_string())?;
    Ok(view(&app))
}

#[tauri::command]
pub fn set_answer_engine(
    app: AppHandle,
    engine: String,
    model: Option<String>,
) -> Result<SettingsView, String> {
    let engine = engine.trim().to_string();
    if !["gemini", "local"].contains(&engine.as_str()) {
        return Err(format!("Unknown answer engine: {engine}"));
    }
    update(&app, |s| {
        s.answer_engine = engine;
        if let Some(model) = model {
            s.local_model = model.trim().to_string();
        }
    })?;
    Ok(view(&app))
}

/// Save the project list as edited. Analysis results already on a project are
/// kept only while its repo and notes are unchanged — edit either and the old
/// prepared answers describe something else, so they are dropped.
#[tauri::command]
pub fn save_projects(app: AppHandle, projects: Vec<Project>) -> Result<SettingsView, String> {
    update(&app, |s| {
        let old = std::mem::take(&mut s.projects);
        s.projects = projects
            .into_iter()
            .filter(|p| !p.name.trim().is_empty() || !p.repo.trim().is_empty())
            .map(|mut p| {
                p.name = p.name.trim().to_string();
                p.repo = p.repo.trim().to_string();
                p.notes = p.notes.trim().to_string();
                let same = old
                    .iter()
                    .find(|o| o.repo == p.repo && o.notes == p.notes && o.name == p.name);
                match same {
                    Some(o) => Project {
                        brief: o.brief.clone(),
                        stack: o.stack.clone(),
                        qa: o.qa.clone(),
                        analyzed_at: o.analyzed_at.clone(),
                        ..p
                    },
                    None => Project {
                        brief: String::new(),
                        stack: Vec::new(),
                        qa: Vec::new(),
                        analyzed_at: String::new(),
                        ..p
                    },
                }
            })
            .collect();
    })?;
    Ok(view(&app))
}

pub fn local_setup_declined(app: &AppHandle) -> bool {
    read(app).local_setup_declined
}

pub fn set_local_setup_declined(app: &AppHandle, declined: bool) -> Result<(), String> {
    update(app, |s| s.local_setup_declined = declined)
}

/// Use the local model when the user never chose an engine. An explicit
/// "gemini" is a choice and stays.
pub fn default_to_local(app: &AppHandle) {
    if stored(app, |s| &s.answer_engine).is_none() {
        let _ = use_local_engine(app);
    }
}

/// Switch answers to the local model, once it has been installed.
pub fn use_local_engine(app: &AppHandle) -> Result<(), String> {
    update(app, |s| s.answer_engine = "local".to_string())
}

/// Write one project's analysis back, matched by position.
pub fn store_project(app: &AppHandle, index: usize, project: Project) -> Result<(), String> {
    update(app, |s| {
        if let Some(slot) = s.projects.get_mut(index) {
            *slot = project;
        }
    })
}

pub fn store_prep(app: &AppHandle, qa: Vec<Qa>, stamp: String) -> Result<(), String> {
    update(app, |s| {
        s.prep_qa = qa;
        s.prepared_at = stamp;
    })
}

/// Replace the whole company after a job-description import.
pub fn store_company(app: &AppHandle, company: Company) -> Result<(), String> {
    update(app, |s| s.company = company)
}

/// Replace the whole profile after an import.
pub fn store_profile(app: &AppHandle, profile: Profile) -> Result<(), String> {
    update(app, |s| s.profile = profile)
}

/// Set the coding language only if the user has not chosen one, so an import
/// can suggest "Python" without overriding a deliberate pick.
pub fn suggest_language(app: &AppHandle, language: &str) {
    let language = language.trim();
    if language.is_empty() {
        return;
    }
    let _ = update(app, |s| {
        if s.default_language.trim().is_empty() {
            s.default_language = language.to_string();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::hint;

    #[test]
    fn hints_show_only_the_tail() {
        assert_eq!(hint("AIzaSyEXAMPLEKEY1234"), "...1234");
        assert_eq!(hint(""), "");
        // Too short to have a four-character tail is still not the key.
        assert_eq!(hint("abc"), "...");
    }
}

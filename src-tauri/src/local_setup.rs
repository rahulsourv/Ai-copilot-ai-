//! Getting the local model onto a machine that has never heard of Ollama.
//!
//! The model cannot ship inside the installer: it is 3.3 GB, past what an NSIS
//! bundle can hold in one file, and it would make every update that size too.
//! So the app installs it on first run instead, in one click from the Session
//! tab:
//!
//! 1. download Ollama's own installer (~1.6 GB) and run it silently — it is an
//!    Inno Setup build that installs per-user, so there is no admin prompt;
//! 2. start the Ollama server;
//! 3. pull the model through Ollama's API, streaming progress to the window;
//! 4. switch the answer engine to local.
//!
//! It starts on its own the first time the app opens, in the background, with
//! progress and a Cancel button on the Session tab. A cancel is remembered, so
//! someone on a metered connection who stops it is not ambushed by the same
//! ~5 GB download on every launch; the Install button still works after that.
//!
//! On every later launch [`auto`] just starts an installed-but-stopped Ollama,
//! so nobody has to remember to open it before an interview.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::StreamExt;
use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::settings;

/// Ollama's own download link. It redirects to the latest GitHub release, so
/// this never needs bumping when Ollama ships a new version.
const INSTALLER_URL: &str = "https://ollama.com/download/OllamaSetup.exe";
const OLLAMA: &str = "http://127.0.0.1:11434";

/// One install at a time: two concurrent runs would fight over the same
/// installer file and pull the same layers twice.
static BUSY: AtomicBool = AtomicBool::new(false);
/// Set by the Cancel button; every download loop checks it between chunks.
static CANCEL: AtomicBool = AtomicBool::new(false);

const CANCELLED: &str = "Cancelled.";

fn cancelled() -> Result<(), String> {
    if CANCEL.load(Ordering::Relaxed) {
        Err(CANCELLED.to_string())
    } else {
        Ok(())
    }
}

/// Where the per-user Ollama install lives.
fn ollama_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Programs").join("Ollama"))
}

pub fn ollama_installed() -> bool {
    ollama_dir().is_some_and(|dir| dir.join("ollama.exe").exists())
}

fn client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    // No overall timeout: a 1.6 GB download on a slow line legitimately takes
    // longer than any sensible fixed limit.
    CLIENT.get_or_init(reqwest::Client::new)
}

async fn server_up() -> bool {
    client()
        .get(format!("{OLLAMA}/api/tags"))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    stage: String,
    done: u64,
    total: u64,
}

fn report(app: &AppHandle, stage: &str, done: u64, total: u64) {
    let _ = app.emit(
        "local:progress",
        Progress { stage: stage.to_string(), done, total },
    );
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSetup {
    pub installed: bool,
    pub running: bool,
    pub model: String,
    pub model_ready: bool,
    pub busy: bool,
}

#[tauri::command]
pub async fn local_setup_status(app: AppHandle) -> LocalSetup {
    let status = crate::llm::local_status(app.clone()).await;
    LocalSetup {
        installed: ollama_installed() || status.running,
        running: status.running,
        model: status.model,
        model_ready: status.installed,
        busy: BUSY.load(Ordering::Relaxed),
    }
}

/// Install Ollama if needed, start it, pull the model, and switch to it.
#[tauri::command]
pub async fn install_local_ai(app: AppHandle) -> Result<settings::SettingsView, String> {
    // Pressing Install is a fresh decision, so it overrides an earlier Cancel.
    settings::set_local_setup_declined(&app, false)?;
    run(&app).await?;
    Ok(settings::view(&app))
}

#[tauri::command]
pub fn cancel_local_install(app: AppHandle) -> Result<(), String> {
    CANCEL.store(true, Ordering::SeqCst);
    settings::set_local_setup_declined(&app, true)
}

async fn run(app: &AppHandle) -> Result<(), String> {
    if BUSY.swap(true, Ordering::SeqCst) {
        return Err("The local AI is already being installed.".into());
    }
    CANCEL.store(false, Ordering::SeqCst);
    let result = install(app).await;
    BUSY.store(false, Ordering::SeqCst);
    report(app, "", 0, 0);
    let _ = app.emit(
        "local:finished",
        result.as_ref().err().cloned().unwrap_or_default(),
    );
    result?;
    settings::use_local_engine(app)
}

async fn install(app: &AppHandle) -> Result<(), String> {
    if !ollama_installed() && !server_up().await {
        install_ollama(app).await?;
    }
    ensure_running(app).await?;
    pull_model(app).await
}

async fn install_ollama(app: &AppHandle) -> Result<(), String> {
    let path = std::env::temp_dir().join("OllamaSetup.exe");
    let response = client()
        .get(INSTALLER_URL)
        .send()
        .await
        .map_err(|e| format!("Could not download Ollama: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("Downloading Ollama failed: {}", response.status()));
    }

    let total = response.content_length().unwrap_or(0);
    let mut file = std::fs::File::create(&path)
        .map_err(|e| format!("Could not save the Ollama installer: {e}"))?;
    let mut done = 0u64;
    let mut last_percent = u64::MAX;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if let Err(e) = cancelled() {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        let chunk = chunk.map_err(|e| format!("The Ollama download broke off: {e}"))?;
        std::io::Write::write_all(&mut file, &chunk)
            .map_err(|e| format!("Could not save the Ollama installer: {e}"))?;
        done += chunk.len() as u64;
        // One event per percent, not per chunk: tens of thousands of events
        // would swamp the webview for no visible gain.
        let percent = if total > 0 { done * 100 / total } else { 0 };
        if percent != last_percent {
            last_percent = percent;
            report(app, "Downloading Ollama", done, total);
        }
    }
    drop(file);
    if total > 0 && done != total {
        return Err("The Ollama download was incomplete. Try again.".into());
    }

    report(app, "Checking the installer", 0, 0);
    if let Err(e) = verify_signature(&path).await {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }

    report(app, "Installing Ollama", 0, 0);
    // Inno Setup's silent flags: no wizard, no message boxes, no reboot.
    let installer = path.clone();
    let status = tauri::async_runtime::spawn_blocking(move || {
        std::process::Command::new(&installer)
            .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/SP-"])
            .status()
    })
    .await
    .map_err(|e| format!("The Ollama installer could not be started: {e}"))?
    .map_err(|e| format!("The Ollama installer could not be started: {e}"))?;
    let _ = std::fs::remove_file(&path);

    if !status.success() || !ollama_installed() {
        return Err(format!(
            "The Ollama installer did not finish ({status}). You can install it by hand \
             from ollama.com, then press Install again to fetch the model."
        ));
    }
    Ok(())
}

/// Refuse to run the downloaded installer unless Windows says it carries a
/// valid Authenticode signature from Ollama Inc. HTTPS proves where the file
/// came from; this proves who built it, which matters before running an
/// executable nobody looked at.
async fn verify_signature(path: &std::path::Path) -> Result<(), String> {
    // Single quotes inside the PowerShell string, doubled for escaping.
    let target = path.display().to_string().replace('\'', "''");
    let script = format!(
        "$s = Get-AuthenticodeSignature -LiteralPath '{target}'; \
         \"$($s.Status)|$($s.SignerCertificate.Subject)\""
    );
    let output = tauri::async_runtime::spawn_blocking(move || {
        let mut command = std::process::Command::new("powershell");
        command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        command.output()
    })
    .await
    .map_err(|e| format!("Could not check the installer's signature: {e}"))?
    .map_err(|e| format!("Could not check the installer's signature: {e}"))?;

    let text = String::from_utf8_lossy(&output.stdout);
    let (status, subject) = text.trim().split_once('|').unwrap_or(("", ""));
    if status == "Valid" && subject.contains("O=Ollama Inc.") {
        Ok(())
    } else {
        Err(format!(
            "The downloaded Ollama installer failed its signature check ({}), so it was \
             deleted and not run. Install Ollama by hand from ollama.com.",
            if status.is_empty() { "no signature" } else { status }
        ))
    }
}

/// Start Ollama's server if it is not already answering.
async fn ensure_running(app: &AppHandle) -> Result<(), String> {
    if server_up().await {
        return Ok(());
    }
    report(app, "Starting Ollama", 0, 0);
    start_ollama()?;
    // First start unpacks runners and probes the GPU, which can take a while.
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if server_up().await {
            return Ok(());
        }
    }
    Err("Ollama was installed but did not start. Open the Ollama app once, then try again.".into())
}

fn start_ollama() -> Result<(), String> {
    let dir = ollama_dir().ok_or("Could not find the Ollama folder.")?;
    // The tray app is what a normal Ollama install runs at login: it starts
    // the server and keeps it alive. The bare server is the fallback.
    let (exe, args): (PathBuf, &[&str]) = if dir.join("ollama app.exe").exists() {
        (dir.join("ollama app.exe"), &[])
    } else {
        (dir.join("ollama.exe"), &["serve"])
    };

    let mut command = std::process::Command::new(&exe);
    command.args(args).current_dir(&dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Detached and windowless: the server must outlive nothing and show
        // no console, least of all during a screen share.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not start Ollama: {e}"))
}

async fn pull_model(app: &AppHandle) -> Result<(), String> {
    let model = settings::local_model(app);
    report(app, &format!("Downloading {model}"), 0, 0);

    let response = client()
        .post(format!("{OLLAMA}/api/pull"))
        .json(&serde_json::json!({ "model": model, "stream": true }))
        .send()
        .await
        .map_err(|e| format!("Could not ask Ollama for the model: {e}"))?;
    if !response.status().is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(format!("Ollama could not download {model}: {}", body.trim()));
    }

    let mut stream = response.bytes_stream();
    let mut buffer: Vec<u8> = Vec::new();
    let mut last_percent = u64::MAX;
    while let Some(chunk) = stream.next().await {
        // Dropping the response closes the connection, which is how Ollama is
        // told to stop; the layers it already has are kept for next time.
        cancelled()?;
        let chunk = chunk.map_err(|e| format!("The model download broke off: {e}"))?;
        buffer.extend_from_slice(&chunk);
        while let Some(newline) = buffer.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buffer.drain(..=newline).collect();
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(&line) else {
                continue;
            };
            if let Some(error) = value["error"].as_str() {
                return Err(format!("Ollama could not download {model}: {error}"));
            }
            let status = value["status"].as_str().unwrap_or_default();
            if status == "success" {
                return Ok(());
            }
            // The model is a few layers; the weights are the one that matters
            // for the progress bar, and each layer reports its own total.
            let total = value["total"].as_u64().unwrap_or(0);
            let done = value["completed"].as_u64().unwrap_or(0);
            let percent = if total > 0 { done * 100 / total } else { 0 };
            if percent != last_percent || total == 0 {
                last_percent = percent;
                let stage = if status.starts_with("pulling") {
                    format!("Downloading {model}")
                } else {
                    status.to_string()
                };
                report(app, &stage, done, total);
            }
        }
    }
    Err(format!("The download of {model} ended without finishing. Press Install again to resume."))
}

/// At launch. With everything installed this only starts Ollama if it is not
/// running. Otherwise it starts the full install on its own — unless the user
/// cancelled it before, in which case the Install button is waiting for them.
pub async fn auto(app: AppHandle) {
    if ollama_installed() && !server_up().await {
        match start_ollama() {
            Ok(()) => println!("[local] started Ollama"),
            Err(e) => eprintln!("[local] {e}"),
        }
        for _ in 0..40 {
            if server_up().await {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    let ready = crate::llm::local_status(app.clone()).await.installed;
    if ready {
        // Installed by hand, or by an earlier run: make it the engine unless
        // the user deliberately picked Gemini.
        settings::default_to_local(&app);
        return;
    }
    if settings::local_setup_declined(&app) {
        return;
    }
    println!("[local] local AI not installed; installing");
    if let Err(e) = run(&app).await {
        eprintln!("[local] automatic install stopped: {e}");
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::verify_signature;

    #[test]
    fn only_ollamas_own_signature_is_accepted() {
        // Signed, but by Microsoft: a valid signature from the wrong company.
        let explorer = std::path::Path::new(r"C:\Windows\explorer.exe");
        let err = tauri::async_runtime::block_on(verify_signature(explorer)).unwrap_err();
        assert!(err.contains("signature"), "{err}");

        // Not signed at all.
        let fake = std::env::temp_dir().join("not-really-ollama-setup.exe");
        std::fs::write(&fake, b"MZ this is not a real installer").unwrap();
        let err = tauri::async_runtime::block_on(verify_signature(&fake)).unwrap_err();
        let _ = std::fs::remove_file(&fake);
        assert!(err.contains("signature"), "{err}");
    }
}

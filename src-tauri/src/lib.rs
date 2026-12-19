mod assistant;
mod audio;
mod config;
mod llm;
mod local_setup;
mod prep;
mod profile;
mod screen;
mod settings;
mod stealth;
mod transcribe;

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, WebviewWindow};

use assistant::AssistantState;
use audio::AudioState;
use settings::SettingsState;
use transcribe::TranscriberState;

/// Distance in physical pixels the overlay moves per nudge hotkey press.
const NUDGE_STEP: i32 = 40;
/// Gap from the screen edge when the overlay is first parked.
const EDGE_MARGIN: i32 = 24;

/// Interactive = click-through disabled, window focusable, input usable.
/// Passive (the default) = clicks pass to the meeting underneath.
static INTERACTIVE: AtomicBool = AtomicBool::new(false);

fn main_window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window("main")
}

/// Switch between passive (click-through) and interactive modes.
fn apply_interactive(window: &WebviewWindow, interactive: bool) {
    let _ = window.set_ignore_cursor_events(!interactive);
    // tao recomputes GWL_EXSTYLE from its own flag model on every window call,
    // which drops styles it does not know about. Re-apply ours afterwards.
    stealth::harden(window);
    stealth::set_focusable(window, interactive);
    if interactive {
        let _ = window.set_focus();
    }
    INTERACTIVE.store(interactive, Ordering::Relaxed);
    // Either way the cursor state was just set wholesale, so the hot zone
    // starts again from "not hovering".
    HOT.store(false, Ordering::Relaxed);
    let _ = window.emit("overlay:interactive", interactive);
}

// ---------------------------------------------------------------------------
// Hot zone
// ---------------------------------------------------------------------------
//
// In passive mode every click falls through the overlay to the meeting, which
// is the point — but it also means a button on the overlay can never be
// pressed. The hot zone is the exception: while the cursor is over the
// screenshot button, and only then, the overlay takes clicks. It stays
// non-activating throughout, so pressing the button does not pull keyboard
// focus out of the code editor the candidate is typing in.

/// The button's rectangle in physical pixels from the overlay's top-left.
static HOT_ZONE: std::sync::Mutex<Option<(i32, i32, i32, i32)>> = std::sync::Mutex::new(None);
/// Whether the overlay is currently taking clicks because of the hot zone.
static HOT: AtomicBool = AtomicBool::new(false);

#[tauri::command]
fn set_hot_zone(x: f64, y: f64, width: f64, height: f64) {
    if let Ok(mut zone) = HOT_ZONE.lock() {
        *zone = (width > 0.0 && height > 0.0)
            .then(|| (x as i32, y as i32, width.ceil() as i32, height.ceil() as i32));
    }
}

#[cfg(windows)]
fn cursor_over(window: &WebviewWindow, (x, y, w, h): (i32, i32, i32, i32)) -> bool {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut point = POINT::default();
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        return false;
    }
    let Ok(origin) = window.inner_position() else { return false };
    let (cx, cy) = (point.x - origin.x, point.y - origin.y);
    cx >= x && cx < x + w && cy >= y && cy < y + h
}

#[cfg(not(windows))]
fn cursor_over(_window: &WebviewWindow, _zone: (i32, i32, i32, i32)) -> bool {
    false
}

/// Poll the cursor and open or close the hot zone. 25 times a second is fast
/// enough that the button responds as the pointer arrives, and the window is
/// only touched when the answer changes.
fn watch_hot_zone(app: AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(40));
        if INTERACTIVE.load(Ordering::Relaxed) {
            continue;
        }
        let Some(window) = main_window(&app) else { continue };
        let zone = HOT_ZONE.lock().ok().and_then(|zone| *zone);
        let over = zone.is_some_and(|zone| cursor_over(&window, zone));
        if over != HOT.load(Ordering::Relaxed) {
            HOT.store(over, Ordering::Relaxed);
            let _ = window.set_ignore_cursor_events(!over);
            // tao rewrites the extended style on every window call; put the
            // stealth flags and non-activation back, exactly as in
            // apply_interactive.
            stealth::harden(&window);
            stealth::set_focusable(&window, false);
        }
    });
}

#[tauri::command]
fn set_interactive(window: WebviewWindow, interactive: bool) {
    apply_interactive(&window, interactive);
}

#[tauri::command]
fn stealth_status(window: WebviewWindow) -> stealth::StealthReport {
    stealth::audit(&window)
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

/// Bring the setup window forward, creating nothing: it is declared in
/// `tauri.conf.json` and starts hidden so the overlay is the only thing on
/// screen for a user who is already configured.
fn show_setup(app: &AppHandle) {
    let Some(window) = app.get_webview_window("setup") else { return };
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
}

#[tauri::command]
fn open_settings(app: AppHandle) {
    show_setup(&app);
}

/// Open the settings window on a particular tab. The overlay uses this to send
/// the candidate to the Session tab when they start listening without one.
#[tauri::command]
fn open_settings_tab(app: AppHandle, tab: String) {
    show_setup(&app);
    let _ = app.emit_to("setup", "setup:tab", tab);
}

#[tauri::command]
fn close_settings(app: AppHandle) {
    if let Some(window) = app.get_webview_window("setup") {
        let _ = window.hide();
    }
}

/// Open an external link from the setup window.
///
/// The allowlist is the point: the webview can ask for the two pages a user
/// actually needs a browser for, and nothing else, so a URL is never taken on
/// trust from page content.
#[tauri::command]
fn open_url(app: AppHandle, url: String) -> Result<(), String> {
    const ALLOWED: &[&str] = &[
        "https://aistudio.google.com/apikey",
        "https://console.deepgram.com/",
    ];
    if !ALLOWED.contains(&url.as_str()) {
        return Err("That link is not one this app opens.".into());
    }
    tauri_plugin_opener::OpenerExt::opener(&app)
        .open_url(url, None::<&str>)
        .map_err(|e| e.to_string())
}

/// Park the overlay against the top-right of the primary monitor's work area.
fn park_top_right(window: &WebviewWindow) {
    let Ok(Some(monitor)) = window.primary_monitor() else { return };
    let Ok(size) = window.outer_size() else { return };

    let screen = monitor.size();
    let origin = monitor.position();
    let x = origin.x + screen.width as i32 - size.width as i32 - EDGE_MARGIN;
    let y = origin.y + EDGE_MARGIN;
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

fn nudge(window: &WebviewWindow, dx: i32, dy: i32) {
    let Ok(pos) = window.outer_position() else { return };
    let _ = window.set_position(PhysicalPosition::new(pos.x + dx, pos.y + dy));
}

fn toggle_visibility(window: &WebviewWindow) {
    let visible = window.is_visible().unwrap_or(false);
    if visible {
        let _ = window.hide();
    } else {
        let _ = window.show();
        // Showing re-asserts tao's flag model, so restore our styles after it.
        let _ = window.set_always_on_top(true);
        apply_interactive(window, INTERACTIVE.load(Ordering::Relaxed));
    }
    let _ = window.emit("overlay:visibility", !visible);
}

#[cfg(desktop)]
fn register_shortcuts(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

    // Ctrl+Shift is an uncommon prefix in meeting clients, so these should not
    // collide with Zoom/Meet's own accelerators.
    let toggle = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Backslash);
    let interact = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space);
    let ask = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Enter);
    let listen = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyL);
    let answer = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyA);
    let hush = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyS);
    let quit_key = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyQ);
    let setup = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Comma);
    // E for "eye": read whatever is on screen right now.
    let eye = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyE);
    let gd = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyG);
    let up = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::ArrowUp);
    let down = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::ArrowDown);
    let left = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::ArrowLeft);
    let right = Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::ArrowRight);

    let all = [
        toggle, interact, ask, listen, answer, hush, quit_key, setup, eye, gd, up, down,
        left, right,
    ];

    app.plugin(
        tauri_plugin_global_shortcut::Builder::new()
            .with_handler(move |app, shortcut, event| {
                if event.state() != ShortcutState::Pressed {
                    return;
                }
                let Some(window) = main_window(app) else { return };

                if shortcut == &toggle {
                    toggle_visibility(&window);
                } else if shortcut == &interact {
                    apply_interactive(&window, !INTERACTIVE.load(Ordering::Relaxed));
                } else if shortcut == &ask {
                    // Surface the composer and let the UI decide what to do.
                    let _ = window.show();
                    apply_interactive(&window, true);
                    let _ = window.emit("overlay:ask", ());
                } else if shortcut == &answer {
                    // Answer whatever the interviewer last said, for when
                    // detection did not think it was a question.
                    let handle = app.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) = assistant::answer_last(handle.clone()).await {
                            let _ = handle.emit("answer:error", e);
                        }
                    });
                } else if shortcut == &hush {
                    let _ = window.emit("overlay:stop-answer", ());
                    assistant::stop_answer(app.state::<AssistantState>());
                } else if shortcut == &listen {
                    // Driven from the frontend so the UI stays the single place
                    // that decides whether to also record a debug WAV.
                    let _ = window.emit("overlay:toggle-listening", ());
                } else if shortcut == &eye {
                    // Capture and answer off the main thread: grabbing a 4K
                    // screen and encoding it would otherwise stall the hotkey
                    // handler, and with it every other shortcut.
                    let handle = app.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Err(e) = assistant::answer_screen(handle.clone(), None).await {
                            let _ = handle.emit("answer:error", e);
                        }
                    });
                } else if shortcut == &gd {
                    // Group-discussion mode on/off. The overlay hears about it
                    // through `assistant:changed`.
                    assistant::toggle_gd_mode(app);
                } else if shortcut == &setup {
                    show_setup(app);
                } else if shortcut == &quit_key {
                    app.exit(0);
                } else if shortcut == &up {
                    nudge(&window, 0, -NUDGE_STEP);
                } else if shortcut == &down {
                    nudge(&window, 0, NUDGE_STEP);
                } else if shortcut == &left {
                    nudge(&window, -NUDGE_STEP, 0);
                } else if shortcut == &right {
                    nudge(&window, NUDGE_STEP, 0);
                }
            })
            .build(),
    )?;

    app.global_shortcut().register_multiple(all)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(SettingsState::default())
        .manage(AudioState::default())
        .manage(TranscriberState::default())
        .manage(AssistantState::default())
        .invoke_handler(tauri::generate_handler![
            set_interactive,
            stealth_status,
            quit,
            open_settings,
            close_settings,
            open_url,
            settings::settings_view,
            settings::save_gemini_key,
            settings::save_deepgram_key,
            settings::clear_gemini_key,
            settings::set_default_language,
            settings::save_profile,
            settings::clear_profile,
            settings::save_company,
            settings::clear_company,
            settings::set_transcribe_engine,
            settings::set_screen_auto,
            settings::set_screen_monitor,
            screen::list_monitors,
            profile::import_job_description,
            assistant::answer_screen,
            profile::import_resume,
            profile::profile_chat,
            profile::add_fact,
            profile::import_resume_text,
            settings::set_answer_engine,
            settings::save_projects,
            llm::local_status,
            local_setup::local_setup_status,
            local_setup::install_local_ai,
            local_setup::cancel_local_install,
            prep::analyze_project,
            prep::prepare_session,
            prep::session_status,
            prep::start_session,
            prep::end_session,
            open_settings_tab,
            set_hot_zone,
            audio::start_listening,
            audio::stop_listening,
            audio::listening_status,
            audio::list_capture_devices,
            transcribe::start_transcribing,
            transcribe::stop_transcribing,
            transcribe::transcription_status,
            assistant::ask,
            assistant::answer_last,
            assistant::stop_answer,
            assistant::set_auto_answer,
            assistant::set_gd_mode,
            assistant::assistant_status,
            assistant::clear_context,
        ])
        .setup(|app| {
            // rustls refuses to pick a crypto provider on its own when the
            // dependency graph could supply more than one, and the failure is a
            // panic on the first TLS handshake rather than a startup error.
            let _ = rustls::crypto::ring::default_provider().install_default();

            // Before anything reads a key: the overlay, the transcriber and
            // the answer path all resolve theirs through this.
            settings::load(app.handle());

            let window = app
                .get_webview_window("main")
                .expect("main window is declared in tauri.conf.json");

            // `contentProtected` in the config already asked for capture
            // exclusion; re-assert it here so the flag is applied after the
            // webview attaches, which is when it reliably sticks.
            let _ = window.set_content_protected(true);

            park_top_right(&window);
            let _ = window.show();

            // Style hardening happens inside apply_interactive, which has to run
            // after show(): tao rewrites GWL_EXSTYLE while processing show and
            // skip-taskbar, clobbering anything set before this point.
            apply_interactive(&window, false);

            let report = stealth::audit(&window);
            if report.protected {
                println!("[stealth] {}", report.detail);
            } else {
                eprintln!("[stealth] WARNING: {}", report.detail);
            }
            println!(
                "[stealth] out of Alt-Tab: {} | never steals focus: {}",
                report.hidden_from_switcher, report.never_activates
            );

            #[cfg(desktop)]
            register_shortcuts(app.handle())?;

            // Every launch is a new interview, and the session starts with the
            // company and the projects -- so the settings window opens first,
            // on its Session tab. It also covers the first run, where the
            // overlay alone would be a click-through ghost panel with nowhere
            // to type a key.
            show_setup(app.handle());

            // Nobody should have to remember to open Ollama before an interview.
            tauri::async_runtime::spawn(local_setup::auto(app.handle().clone()));

            watch_hot_zone(app.handle().clone());

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|handle, event| {
            // Ctrl+Shift+Q calls app.exit(0), which never runs the
            // stop_listening command, so the capture threads would be killed
            // mid-write and the debug WAV left with a zeroed length header.
            if let tauri::RunEvent::Exit = event {
                let state = handle.state::<AudioState>();
                audio::shutdown(handle, &state);
            }
        });
}

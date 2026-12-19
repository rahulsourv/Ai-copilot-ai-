//! Environment / `.env` lookup shared by the transcription and answer paths.
//!
//! Both Gemini and Deepgram keys are found the same way: the process
//! environment first, then a `.env` walked up from the working directory and
//! the executable. The file is gitignored and nothing here ever writes to it.

/// Read `name` from the environment, falling back to a `.env` near the binary
/// or the working directory so keys do not have to be set globally in dev.
pub fn env_var(name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(name) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Some(value);
        }
    }
    dotenv_var(name)
}

fn dotenv_var(name: &str) -> Option<String> {
    let mut roots = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
        }
    }

    let prefix = format!("{name}=");
    for root in roots {
        // `tauri dev` runs from src-tauri/, a bundled build from deep inside
        // target/, so walk up far enough to reach the project root either way.
        for dir in root.ancestors().take(6) {
            let Ok(contents) = std::fs::read_to_string(dir.join(".env")) else {
                continue;
            };
            for line in contents.lines() {
                let line = line.trim();
                if line.starts_with('#') {
                    continue;
                }
                if let Some(value) = line.strip_prefix(&prefix) {
                    let value = value.trim().trim_matches(['"', '\'']).to_string();
                    if !value.is_empty() {
                        return Some(value);
                    }
                }
            }
        }
    }
    None
}

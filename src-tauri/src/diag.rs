use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

static LOG_FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();

pub fn log_path() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home)
            .join("Library")
            .join("Logs")
            .join("Screen Reflection")
            .join("screen-reflection.log"),
        None => PathBuf::from("/tmp/screen-reflection.log"),
    }
}

fn open_log_file() -> Option<File> {
    let path = log_path();
    if let Some(parent) = path.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            eprintln!("diag: failed to create log dir {}: {err}", parent.display());
            return None;
        }
    }
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > MAX_LOG_BYTES {
            let prev = path.with_file_name("screen-reflection.prev.log");
            let _ = fs::rename(&path, &prev);
        }
    }
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => Some(file),
        Err(err) => {
            eprintln!("diag: failed to open {}: {err}", path.display());
            None
        }
    }
}

fn logger() -> &'static Mutex<Option<File>> {
    LOG_FILE.get_or_init(|| Mutex::new(open_log_file()))
}

fn timestamp_parts() -> (u64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs(), d.subsec_millis()),
        Err(_) => (0, 0),
    }
}

pub fn init() {
    let _ = logger();
    log(
        "INFO",
        "app",
        format!(
            "startup version={} pid={} log={}",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            log_path().display()
        ),
    );
}

pub fn log(level: &str, component: &str, message: impl std::fmt::Display) {
    let (secs, millis) = timestamp_parts();
    let line = format!(
        "[{secs}.{millis:03} pid={} {level} {component}] {message}",
        std::process::id()
    );
    eprintln!("{line}");
    let mut guard = logger().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(file) = guard.as_mut() {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

#[tauri::command]
pub fn log_frontend(level: String, message: String) {
    let normalized = match level.as_str() {
        "ERROR" | "WARN" | "INFO" | "DEBUG" => level.as_str(),
        _ => "INFO",
    };
    log(normalized, "frontend", message);
}

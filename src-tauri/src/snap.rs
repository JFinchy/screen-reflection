use serde::Serialize;
use std::process::Command;
use tauri::{AppHandle, Manager};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapError {
    pub kind: String, // "accessibility_permission" | "no_target" | "other"
    pub message: String,
}

fn to_other<E: std::fmt::Display>(e: E) -> SnapError {
    SnapError {
        kind: "other".into(),
        message: e.to_string(),
    }
}

#[tauri::command]
pub fn check_accessibility_permission() -> bool {
    // Any System Events GUI-scripting call requires Accessibility permission,
    // so this harmless query doubles as a live permission probe.
    Command::new("osascript")
        .arg("-e")
        .arg(r#"tell application "System Events" to get name of first process whose frontmost is true"#)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[tauri::command]
pub fn open_accessibility_settings() {
    let _ = Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        .spawn();
}

#[tauri::command]
pub fn list_target_windows() -> Result<Vec<String>, String> {
    let script = r#"tell application "System Events"
        set procNames to {}
        repeat with p in (every process whose background only is false)
            try
                if (count of windows of p) > 0 then
                    set end of procNames to (name of p)
                end if
            end try
        end repeat
    end tell
    set AppleScript's text item delimiters to linefeed
    return procNames as text"#;

    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|e| e.to_string())?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).to_string());
    }

    let names = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("turbot"))
        .collect();
    Ok(names)
}

fn escape_applescript_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[tauri::command]
pub fn snap_target_window(app: AppHandle, process_name: String) -> Result<String, SnapError> {
    let guide = app.get_webview_window("guide").ok_or_else(|| SnapError {
        kind: "other".into(),
        message: "guide window not found".into(),
    })?;

    let scale = guide.scale_factor().map_err(to_other)?;
    let pos = guide.outer_position().map_err(to_other)?; // physical px
    let size = guide.outer_size().map_err(to_other)?; // physical px

    // Physical px -> points, since AXUIElement/System Events use points.
    let x = (pos.x as f64 / scale).round() as i64;
    let y = (pos.y as f64 / scale).round() as i64;
    let w = (size.width as f64 / scale).round() as i64;
    let h = (size.height as f64 / scale).round() as i64;

    let escaped_name = escape_applescript_string(&process_name);

    let script = format!(
        r#"tell application "System Events"
            tell process "{escaped_name}"
                set frontmost to true
                set position of window 1 to {{{x}, {y}}}
                set size of window 1 to {{{w}, {h}}}
            end tell
        end tell
        return "{escaped_name}""#
    );

    let output = Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .output()
        .map_err(to_other)?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let lower = stderr.to_lowercase();
        if stderr.contains("-1743") || lower.contains("not allowed assistive access") {
            Err(SnapError {
                kind: "accessibility_permission".into(),
                message: stderr,
            })
        } else if stderr.contains("-1728") || lower.contains("no such window") {
            Err(SnapError {
                kind: "no_target".into(),
                message: stderr,
            })
        } else {
            Err(SnapError {
                kind: "other".into(),
                message: stderr,
            })
        }
    }
}

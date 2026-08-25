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

    // Dev builds report the process name as the raw binary ("screen-reflection");
    // a bundled .app reports the display name ("Screen Reflection") instead.
    let names = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && l.to_lowercase().replace(' ', "-") != "screen-reflection")
        .collect();
    Ok(names)
}

fn escape_applescript_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn classify_osascript_error(stderr: String) -> SnapError {
    let lower = stderr.to_lowercase();
    if stderr.contains("-1743") || lower.contains("not allowed assistive access") {
        SnapError {
            kind: "accessibility_permission".into(),
            message: stderr,
        }
    } else if stderr.contains("-1728") || lower.contains("no such window") {
        SnapError {
            kind: "no_target".into(),
            message: stderr,
        }
    } else {
        SnapError {
            kind: "other".into(),
            message: stderr,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The inverse of `snap_target_window`: reads the target app's current
/// window bounds instead of setting them, so the guide can be fit around
/// wherever that app already is instead of moving the app to the guide.
#[tauri::command]
pub fn get_window_bounds(process_name: String) -> Result<WindowBounds, SnapError> {
    let escaped_name = escape_applescript_string(&process_name);

    let script = format!(
        r#"tell application "System Events"
            tell process "{escaped_name}"
                set p to position of window 1
                set s to size of window 1
                return ((item 1 of p) as text) & "," & ((item 2 of p) as text) & "," & ((item 1 of s) as text) & "," & ((item 2 of s) as text)
            end tell
        end tell"#
    );

    let output = Command::new("osascript").arg("-e").arg(&script).output().map_err(to_other)?;

    if !output.status.success() {
        return Err(classify_osascript_error(String::from_utf8_lossy(&output.stderr).to_string()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<f64> = stdout.trim().split(',').filter_map(|s| s.trim().parse().ok()).collect();
    let [x, y, width, height] = parts[..] else {
        return Err(SnapError {
            kind: "other".into(),
            message: format!("unexpected osascript output: {stdout}"),
        });
    };

    Ok(WindowBounds { x, y, width, height })
}

#[tauri::command]
pub fn snap_target_window(app: AppHandle, process_name: String) -> Result<String, SnapError> {
    let top = app.get_webview_window("guide-top").ok_or_else(|| SnapError {
        kind: "other".into(),
        message: "guide-top window not found".into(),
    })?;
    let bottom = app.get_webview_window("guide-bottom").ok_or_else(|| SnapError {
        kind: "other".into(),
        message: "guide-bottom window not found".into(),
    })?;

    let scale = top.scale_factor().map_err(to_other)?;
    let top_pos = top.outer_position().map_err(to_other)?; // physical px
    let top_size = top.outer_size().map_err(to_other)?; // physical px
    let bottom_pos = bottom.outer_position().map_err(to_other)?;
    let bottom_size = bottom.outer_size().map_err(to_other)?;

    // The overall frame spans from guide-top's top edge to guide-bottom's
    // bottom edge, since the four border-strip windows form its outline.
    // Physical px -> points, since AXUIElement/System Events use points.
    let x = (top_pos.x as f64 / scale).round() as i64;
    let y = (top_pos.y as f64 / scale).round() as i64;
    let w = (top_size.width as f64 / scale).round() as i64;
    let h = (((bottom_pos.y + bottom_size.height as i32) as f64) / scale).round() as i64 - y;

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
        Err(classify_osascript_error(String::from_utf8_lossy(&output.stderr).to_string()))
    }
}

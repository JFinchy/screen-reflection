use crate::diag;
use screencapturekit::shareable_content::SCShareableContent;
use serde::Serialize;
use std::collections::BTreeSet;
use std::process::Command;
use tauri::{AppHandle, Manager};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapError {
    pub kind: String, // "accessibility_permission" | "automation_permission" | "no_target" | "other"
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
    let trusted = unsafe { AXIsProcessTrusted() != 0 };
    diag::log(
        "INFO",
        "snap",
        format!("check_accessibility_permission AXIsProcessTrusted={trusted}"),
    );
    trusted
}

#[tauri::command]
pub fn open_accessibility_settings() {
    let _ = Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        .spawn();
}

fn is_self_app_name(name: &str) -> bool {
    name.to_lowercase().replace(' ', "-") == "screen-reflection"
}

fn list_target_windows_via_sck() -> Result<Vec<String>, String> {
    let content = SCShareableContent::create()
        .with_on_screen_windows_only(true)
        .with_exclude_desktop_windows(true)
        .get()
        .map_err(|e| e.to_string())?;
    let current_pid = i32::try_from(std::process::id()).ok();
    let mut names = BTreeSet::new();
    for window in content.windows() {
        if !window.is_on_screen() || window.window_layer() != 0 {
            continue;
        }
        let Some(app) = window.owning_application() else {
            continue;
        };
        if current_pid.is_some_and(|pid| app.process_id() == pid) {
            continue;
        }
        let name = app.application_name();
        let trimmed = name.trim();
        if trimmed.is_empty()
            || is_self_app_name(trimmed)
            || matches!(
                trimmed,
                "Window Server" | "Dock" | "Control Center" | "Notification Center"
            )
        {
            continue;
        }
        names.insert(trimmed.to_string());
    }
    Ok(names.into_iter().collect())
}

#[tauri::command]
pub async fn list_target_windows() -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(list_target_windows_blocking)
        .await
        .map_err(|e| e.to_string())?
}

fn list_target_windows_blocking() -> Result<Vec<String>, String> {
    let trusted = unsafe { AXIsProcessTrusted() != 0 };
    diag::log(
        "INFO",
        "snap",
        format!("list_target_windows start AXIsProcessTrusted={trusted}"),
    );

    match list_target_windows_via_sck() {
        Ok(sck_names) if !sck_names.is_empty() => {
            diag::log(
                "INFO",
                "snap",
                format!("list_target_windows SCK ok: count={}", sck_names.len()),
            );
            return Ok(sck_names);
        }
        Ok(_) => {
            diag::log(
                "INFO",
                "snap",
                "list_target_windows SCK returned empty list; falling back to System Events",
            );
        }
        Err(err) => {
            diag::log(
                "WARN",
                "snap",
                format!("list_target_windows SCK failed ({err}); falling back to System Events"),
            );
        }
    }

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

    let output = Command::new("osascript").arg("-e").arg(script).output().map_err(|err| {
        let msg = err.to_string();
        diag::log("WARN", "snap", format!("list_target_windows osascript spawn failed: {msg}"));
        msg
    })?;

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let names: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty() && !is_self_app_name(l))
        .collect();
    diag::log(
        if output.status.success() { "INFO" } else { "WARN" },
        "snap",
        format!(
            "list_target_windows osascript fallback status={} count={} stderr={:?}",
            output.status,
            names.len(),
            stderr
        ),
    );
    if output.status.success() {
        Ok(names)
    } else {
        Err(stderr)
    }
}

fn escape_applescript_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn classify_osascript_error(stderr: String) -> SnapError {
    let lower = stderr.to_lowercase();
    if stderr.contains("-1743") || lower.contains("not authorized to send apple events") {
        SnapError {
            kind: "automation_permission".into(),
            message: stderr,
        }
    } else if lower.contains("not allowed assistive access")
        || stderr.contains("-1719")
        || stderr.contains("-25211")
    {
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

fn select_target_window_frame(
    frames: &[(f64, f64, f64, f64)],
) -> Option<(f64, f64, f64, f64)> {
    if let Some(&frame) = frames.iter().find(|&&(_, _, w, h)| w >= 100.0 && h >= 100.0) {
        return Some(frame);
    }
    frames
        .iter()
        .copied()
        .filter(|&(_, _, w, h)| w > 0.0 && h > 0.0)
        .max_by(|a, b| (a.2 * a.3).total_cmp(&(b.2 * b.3)))
}

fn get_window_bounds_via_sck(process_name: &str) -> Result<Option<WindowBounds>, String> {
    let content = SCShareableContent::create()
        .with_on_screen_windows_only(true)
        .with_exclude_desktop_windows(true)
        .get()
        .map_err(|e| e.to_string())?;
    let target = process_name.trim();
    let frames: Vec<(f64, f64, f64, f64)> = content
        .windows()
        .into_iter()
        .filter(|w| {
            w.is_on_screen()
                && w.window_layer() == 0
                && w.owning_application()
                    .is_some_and(|app| app.application_name().trim().eq_ignore_ascii_case(target))
        })
        .map(|w| {
            let f = w.frame();
            (f.origin.x, f.origin.y, f.size.width, f.size.height)
        })
        .collect();

    let Some((x, y, width, height)) = select_target_window_frame(&frames) else {
        return Ok(None);
    };
    let bounds = WindowBounds {
        x,
        y,
        width,
        height,
    };
    diag::log(
        "INFO",
        "snap",
        format!(
            "get_window_bounds SCK ok app={process_name:?} bounds=({x:.0},{y:.0} {width:.0}x{height:.0})"
        ),
    );
    Ok(Some(bounds))
}

/// The inverse of `snap_target_window`: reads the target app's current
/// window bounds instead of setting them, so the guide can be fit around
/// wherever that app already is instead of moving the app to the guide.
#[tauri::command]
pub async fn get_window_bounds(process_name: String) -> Result<WindowBounds, SnapError> {
    tauri::async_runtime::spawn_blocking(move || get_window_bounds_blocking(process_name))
        .await
        .map_err(to_other)?
}

fn get_window_bounds_blocking(process_name: String) -> Result<WindowBounds, SnapError> {
    match get_window_bounds_via_sck(&process_name) {
        Ok(Some(bounds)) => return Ok(bounds),
        Ok(None) => {
            diag::log(
                "INFO",
                "snap",
                format!("get_window_bounds SCK found no matching window for {process_name:?}; falling back to osascript"),
            );
        }
        Err(err) => {
            diag::log(
                "WARN",
                "snap",
                format!("get_window_bounds SCK failed for {process_name:?} ({err}); falling back to osascript"),
            );
        }
    }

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
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let classified = classify_osascript_error(stderr.clone());
        diag::log(
            "WARN",
            "snap",
            format!(
                "get_window_bounds failed app={process_name:?} kind={} stderr={:?}",
                classified.kind,
                stderr.trim()
            ),
        );
        return Err(classified);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parts: Vec<f64> = stdout.trim().split(',').filter_map(|s| s.trim().parse().ok()).collect();
    let [x, y, width, height] = parts[..] else {
        diag::log(
            "ERROR",
            "snap",
            format!("get_window_bounds unexpected output app={process_name:?}: {stdout:?}"),
        );
        return Err(SnapError {
            kind: "other".into(),
            message: format!("unexpected osascript output: {stdout}"),
        });
    };

    diag::log(
        "INFO",
        "snap",
        format!("get_window_bounds app={process_name:?} bounds=({x:.0},{y:.0} {width:.0}x{height:.0})"),
    );
    Ok(WindowBounds { x, y, width, height })
}

const MIN_GUIDE_DIMENSION: i64 = 36; // BORDER * 2

#[allow(clippy::too_many_arguments)]
fn compute_guide_frame_points(
    top_visible: bool,
    bottom_visible: bool,
    top_pos: (i32, i32),
    top_size: (u32, u32),
    top_scale: f64,
    bottom_pos: (i32, i32),
    bottom_size: (u32, u32),
    bottom_scale: f64,
) -> Result<(i64, i64, i64, i64), SnapError> {
    if !top_visible || !bottom_visible {
        return Err(SnapError {
            kind: "other".into(),
            message: "Show the guide first.".into(),
        });
    }
    if !top_scale.is_finite() || top_scale <= 0.0 || !bottom_scale.is_finite() || bottom_scale <= 0.0
    {
        return Err(SnapError {
            kind: "other".into(),
            message: "Invalid display scale factor.".into(),
        });
    }

    // The overall frame spans from guide-top's top edge to guide-bottom's
    // bottom edge, since the four border-strip windows form its outline.
    // Unscale each window using its own display's scale factor, because
    // mixed-DPI straddles give guide-top and guide-bottom different scales.
    let x = (top_pos.0 as f64 / top_scale).round() as i64;
    let y = (top_pos.1 as f64 / top_scale).round() as i64;
    let w = (top_size.0 as f64 / top_scale).round() as i64;
    let bottom_edge = ((bottom_pos.1 as f64 + bottom_size.1 as f64) / bottom_scale).round() as i64;
    let h = bottom_edge - y;
    if w <= MIN_GUIDE_DIMENSION || h <= MIN_GUIDE_DIMENSION {
        return Err(SnapError {
            kind: "other".into(),
            message: "Show the guide first.".into(),
        });
    }
    Ok((x, y, w, h))
}

#[tauri::command]
pub async fn snap_target_window(app: AppHandle, process_name: String) -> Result<String, SnapError> {
    let top = app.get_webview_window("guide-top").ok_or_else(|| SnapError {
        kind: "other".into(),
        message: "guide-top window not found".into(),
    })?;
    let bottom = app.get_webview_window("guide-bottom").ok_or_else(|| SnapError {
        kind: "other".into(),
        message: "guide-bottom window not found".into(),
    })?;

    let top_visible = top.is_visible().map_err(to_other)?;
    let bottom_visible = bottom.is_visible().map_err(to_other)?;
    let top_scale = top.scale_factor().map_err(to_other)?;
    let bottom_scale = bottom.scale_factor().map_err(to_other)?;
    let top_pos = top.outer_position().map_err(to_other)?; // physical px
    let top_size = top.outer_size().map_err(to_other)?; // physical px
    let bottom_pos = bottom.outer_position().map_err(to_other)?;
    let bottom_size = bottom.outer_size().map_err(to_other)?;

    let (x, y, w, h) = compute_guide_frame_points(
        top_visible,
        bottom_visible,
        (top_pos.x, top_pos.y),
        (top_size.width, top_size.height),
        top_scale,
        (bottom_pos.x, bottom_pos.y),
        (bottom_size.width, bottom_size.height),
        bottom_scale,
    )?;

    tauri::async_runtime::spawn_blocking(move || {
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
            let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
            diag::log(
                "INFO",
                "snap",
                format!("snap_target_window succeeded app={name:?} rect=({x},{y} {w}x{h})"),
            );
            Ok(name)
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            let classified = classify_osascript_error(stderr.clone());
            diag::log(
                "WARN",
                "snap",
                format!(
                    "snap_target_window failed app={process_name:?} rect=({x},{y} {w}x{h}) kind={} stderr={:?}",
                    classified.kind,
                    stderr.trim()
                ),
            );
            Err(classified)
        }
    })
    .await
    .map_err(to_other)?
}

#[cfg(test)]
mod tests {
    use super::{
        classify_osascript_error, compute_guide_frame_points, select_target_window_frame,
    };

    #[test]
    fn osascript_errors_separate_automation_from_accessibility() {
        assert_eq!(
            classify_osascript_error("execution error: (-1743)".into()).kind,
            "automation_permission"
        );
        assert_eq!(
            classify_osascript_error("Not authorized to send Apple events to System Events.".into())
                .kind,
            "automation_permission"
        );
        assert_eq!(
            classify_osascript_error("osascript is not allowed assistive access.".into()).kind,
            "accessibility_permission"
        );
        assert_eq!(
            classify_osascript_error("execution error: (-1719)".into()).kind,
            "accessibility_permission"
        );
        assert_eq!(
            classify_osascript_error("execution error: (-25211)".into()).kind,
            "accessibility_permission"
        );
        assert_eq!(
            classify_osascript_error("execution error: (-1728)".into()).kind,
            "no_target"
        );
        assert_eq!(
            classify_osascript_error("No such window".into()).kind,
            "no_target"
        );
        assert_eq!(
            classify_osascript_error("unexpected failure".into()).kind,
            "other"
        );
    }

    #[test]
    fn guide_frame_points_validates_visibility_size_and_mixed_dpi() {
        // Hidden guide rejected.
        let hidden = compute_guide_frame_points(
            false,
            true,
            (0, 0),
            (400, 36),
            2.0,
            (0, 400),
            (400, 36),
            2.0,
        );
        assert_eq!(hidden.unwrap_err().message, "Show the guide first.");

        let hidden_bottom = compute_guide_frame_points(
            true,
            false,
            (0, 0),
            (400, 36),
            2.0,
            (0, 400),
            (400, 36),
            2.0,
        );
        assert_eq!(hidden_bottom.unwrap_err().message, "Show the guide first.");

        // Default uninitialized 200x18 strip rejected.
        let collapsed = compute_guide_frame_points(
            true,
            true,
            (100, 100),
            (200, 18),
            1.0,
            (100, 100),
            (200, 18),
            1.0,
        );
        assert_eq!(collapsed.unwrap_err().message, "Show the guide first.");

        // Mixed-DPI: 2x top (y=900pt -> 1800px) + 1x bottom (y=1300pt, h=18pt).
        assert_eq!(
            compute_guide_frame_points(
                true,
                true,
                (200, 1800),
                (1600, 36),
                2.0,
                (100, 1300),
                (800, 18),
                1.0,
            )
            .ok(),
            Some((100, 900, 800, 418))
        );

        // Mixed-DPI: 1x top (y=-100pt) + 2x bottom (y=382pt, h=18pt -> 764px, 36px).
        assert_eq!(
            compute_guide_frame_points(
                true,
                true,
                (100, -100),
                (800, 18),
                1.0,
                (200, 764),
                (1600, 36),
                2.0,
            )
            .ok(),
            Some((100, -100, 800, 500))
        );
    }

    #[test]
    fn target_window_selection_prefers_first_normal_sized_window() {
        let frames = [
            (10.0, 20.0, 24.0, 24.0),
            (100.0, 120.0, 900.0, 640.0),
            (200.0, 220.0, 1200.0, 800.0),
        ];
        assert_eq!(
            select_target_window_frame(&frames),
            Some((100.0, 120.0, 900.0, 640.0))
        );
    }

    #[test]
    fn target_window_selection_falls_back_to_largest_small_window_or_none() {
        let small = [(0.0, 0.0, 40.0, 40.0), (10.0, 10.0, 80.0, 60.0)];
        assert_eq!(select_target_window_frame(&small), Some((10.0, 10.0, 80.0, 60.0)));
        assert_eq!(select_target_window_frame(&[]), None);
        assert_eq!(select_target_window_frame(&[(0.0, 0.0, 0.0, 50.0)]), None);
    }
}

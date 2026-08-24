use serde::Serialize;
use tauri::WebviewWindow;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub name: Option<String>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
    pub is_primary: bool,
}

#[tauri::command]
pub fn list_monitors(window: WebviewWindow) -> Result<Vec<MonitorInfo>, String> {
    let monitors = window.available_monitors().map_err(|e| e.to_string())?;
    let primary_pos = window
        .primary_monitor()
        .map_err(|e| e.to_string())?
        .map(|m| *m.position());

    Ok(monitors
        .into_iter()
        .map(|m| {
            let pos = *m.position();
            let size = *m.size();
            MonitorInfo {
                name: m.name().cloned(),
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
                scale_factor: m.scale_factor(),
                is_primary: Some(pos) == primary_pos,
            }
        })
        .collect())
}

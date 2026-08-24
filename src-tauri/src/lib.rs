mod monitors;
mod snap;
mod tray;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            tray::setup_tray(app.handle())?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            monitors::list_monitors,
            snap::check_accessibility_permission,
            snap::open_accessibility_settings,
            snap::list_target_windows,
            snap::snap_target_window,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

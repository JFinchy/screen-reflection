mod capture;
mod monitors;
mod native_mirror;
mod snap;
mod tray;

use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(capture::CaptureState::default())
        .setup(|app| {
            tray::setup_tray(app.handle())?;

            // The mirror window has a normal close button; without this, closing
            // it destroys the window but leaves the capture stream running in
            // the background with nowhere to send frames (see capture::stop_capture).
            if let Some(mirror) = app.get_webview_window("mirror") {
                let handle = app.handle().clone();
                mirror.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = capture::stop_capture(&handle);
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            monitors::list_monitors,
            snap::check_accessibility_permission,
            snap::open_accessibility_settings,
            snap::list_target_windows,
            snap::snap_target_window,
            snap::get_window_bounds,
            capture::check_screen_recording_permission,
            capture::open_screen_recording_settings,
            capture::start_mirror,
            capture::update_mirror_region,
            capture::stop_mirror,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

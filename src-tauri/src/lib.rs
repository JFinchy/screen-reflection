mod capture;
mod diag;
mod monitors;
mod native_mirror;
mod snap;
mod tray;

use tauri::Manager;

pub(crate) fn show_controls(app: &tauri::AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(capture::CaptureState::default())
        .setup(|app| {
            diag::init();
            tray::setup_tray(app.handle())?;

            // Keep the Controls window alive when closed via its red button so
            // clicking the Dock icon or tray "Show Controls" always reopens it.
            if let Some(main_win) = app.get_webview_window("main") {
                let win = main_win.clone();
                main_win.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        diag::log("INFO", "app", "main controls CloseRequested; hiding window");
                        api.prevent_close();
                        let _ = win.hide();
                    }
                });
            }

            // The mirror window has a normal close button; without this, closing
            // it destroys the window but leaves the capture stream running in
            // the background with nowhere to send frames (see capture::stop_capture).
            if let Some(mirror) = app.get_webview_window("mirror") {
                let handle = app.handle().clone();
                mirror.on_window_event(move |event| {
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        diag::log("INFO", "mirror", "window CloseRequested; stopping capture");
                        api.prevent_close();
                        let _ = capture::stop_capture(&handle);
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            diag::log_frontend,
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
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                diag::log("INFO", "app", "macOS Reopen (Dock icon click); showing controls");
                show_controls(app_handle);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app_handle, event);
        });
}

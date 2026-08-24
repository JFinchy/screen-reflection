use tauri::{
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
    AppHandle, Manager,
};

pub fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let show_panel = MenuItem::with_id(app, "show_panel", "Show Turbot", true, None::<&str>)?;
    let show_guide = MenuItem::with_id(app, "show_guide", "Show Guide", true, None::<&str>)?;
    let hide_guide = MenuItem::with_id(app, "hide_guide", "Hide Guide", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Turbot", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &show_panel,
            &PredefinedMenuItem::separator(app)?,
            &show_guide,
            &hide_guide,
            &PredefinedMenuItem::separator(app)?,
            &quit,
        ],
    )?;

    let icon = Image::from_bytes(include_bytes!("../icons/tray-icon.png"))?;

    let tray = TrayIconBuilder::new()
        .icon(icon)
        .icon_as_template(true)
        .menu(&menu)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show_panel" => {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            "show_guide" => {
                if let Some(w) = app.get_webview_window("guide") {
                    let _ = w.show();
                }
            }
            "hide_guide" => {
                if let Some(w) = app.get_webview_window("guide") {
                    let _ = w.hide();
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;

    // TrayIcon removes its status item on drop, so it must be kept alive
    // for the app's lifetime rather than dropped at the end of this function.
    app.manage(tray);

    Ok(())
}

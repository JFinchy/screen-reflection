use base64::{engine::general_purpose::STANDARD, Engine};
use screencapturekit::cv::CVPixelBufferLockFlags;
use screencapturekit::prelude::*;
use serde::Serialize;
use std::process::Command;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, LogicalSize, Manager};

#[derive(Default)]
pub struct CaptureState(Mutex<Option<SCStream>>);

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MirrorFrame {
    data: String,
    width: u32,
    height: u32,
}

// Points inset from the guide's true bounds so its own red border line
// (drawn right at the frame's outer edge) never bleeds into the capture.
const CAPTURE_INSET: f64 = 4.0;
const CAPTURE_FPS: u32 = 15;

#[tauri::command]
pub fn check_screen_recording_permission() -> bool {
    match SCShareableContent::get() {
        Ok(content) => !content.displays().is_empty(),
        Err(_) => false,
    }
}

#[tauri::command]
pub fn open_screen_recording_settings() {
    let _ = Command::new("open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        .spawn();
}

fn find_display(x: f64, y: f64) -> Result<SCDisplay, String> {
    let content = SCShareableContent::get().map_err(|e| e.to_string())?;
    content
        .displays()
        .into_iter()
        .find(|d| {
            let f = d.frame();
            x >= f.origin.x && x < f.origin.x + f.size.width && y >= f.origin.y && y < f.origin.y + f.size.height
        })
        .ok_or_else(|| "no display found under the guide".to_string())
}

fn source_rect_for(display: &SCDisplay, x: f64, y: f64, width: f64, height: f64) -> CGRect {
    let origin = display.frame().origin;
    CGRect::new(
        x - origin.x + CAPTURE_INSET,
        y - origin.y + CAPTURE_INSET,
        (width - CAPTURE_INSET * 2.0).max(1.0),
        (height - CAPTURE_INSET * 2.0).max(1.0),
    )
}

fn build_config(display: &SCDisplay, x: f64, y: f64, width: f64, height: f64, scale_factor: f64) -> SCStreamConfiguration {
    let rect = source_rect_for(display, x, y, width, height);
    SCStreamConfiguration::new()
        .with_source_rect(rect)
        .with_width((rect.size.width * scale_factor).round() as u32)
        .with_height((rect.size.height * scale_factor).round() as u32)
        .with_pixel_format(PixelFormat::BGRA)
        .with_fps(CAPTURE_FPS)
}

fn encode_frame(sample: &CMSampleBuffer) -> Option<(String, u32, u32)> {
    let pixel_buffer = sample.image_buffer()?;
    let guard = pixel_buffer.lock(CVPixelBufferLockFlags::READ_ONLY).ok()?;
    let width = guard.width() as u32;
    let height = guard.height() as u32;
    let stride = guard.bytes_per_row();
    let data = guard.as_slice();

    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for row_idx in 0..height as usize {
        let row_start = row_idx * stride;
        let row = &data[row_start..row_start + width as usize * 4];
        for px in row.chunks_exact(4) {
            // Source is BGRA; JPEG encoding below wants RGB.
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
    }

    let img = image::RgbImage::from_raw(width, height, rgb)?;
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
        .encode_image(&img)
        .ok()?;
    Some((STANDARD.encode(&jpeg), width, height))
}

#[tauri::command]
pub fn start_mirror(app: AppHandle, x: f64, y: f64, width: f64, height: f64, scale_factor: f64) -> Result<(), String> {
    let display = find_display(x, y)?;
    let filter = SCContentFilter::create().with_display(&display).with_excluding_windows(&[]).build();
    let config = build_config(&display, x, y, width, height, scale_factor);

    let mut stream = SCStream::new(&filter, &config);
    let handle = app.clone();
    stream.add_output_handler(
        move |sample: CMSampleBuffer, of_type: SCStreamOutputType| {
            if !matches!(of_type, SCStreamOutputType::Screen) {
                return;
            }
            if let Some((data, width, height)) = encode_frame(&sample) {
                // Targeted at just the mirror window — a plain `emit` would
                // broadcast this (large, per-frame) payload to every window,
                // including the four guide strips and the control panel,
                // none of which have a listener for it.
                let _ = handle.emit_to("mirror", "mirror-frame", MirrorFrame { data, width, height });
            }
        },
        SCStreamOutputType::Screen,
    );
    stream.start_capture().map_err(|e| e.to_string())?;

    *app.state::<CaptureState>().0.lock().unwrap() = Some(stream);

    if let Some(mirror) = app.get_webview_window("mirror") {
        let _ = mirror.set_size(LogicalSize::new(width, height));
        let _ = mirror.show();
        let _ = mirror.set_focus();
    }

    Ok(())
}

#[tauri::command]
pub fn update_mirror_region(app: AppHandle, x: f64, y: f64, width: f64, height: f64, scale_factor: f64) -> Result<(), String> {
    let state = app.state::<CaptureState>();
    let guard = state.0.lock().unwrap();
    let Some(stream) = guard.as_ref() else {
        return Ok(());
    };

    let display = find_display(x, y)?;
    let config = build_config(&display, x, y, width, height, scale_factor);
    stream.update_configuration(&config).map_err(|e| e.to_string())?;
    drop(guard);

    if let Some(mirror) = app.get_webview_window("mirror") {
        let _ = mirror.set_size(LogicalSize::new(width, height));
    }
    Ok(())
}

#[tauri::command]
pub fn stop_mirror(app: AppHandle) -> Result<(), String> {
    stop_capture(&app)
}

/// Stops the capture stream and hides the mirror window, then tells the
/// control panel so its "Stop Mirroring" button/status don't go stale.
/// Shared by the `stop_mirror` command and the mirror window's close-request
/// handler (src/lib.rs) — without the latter, closing the mirror window via
/// its titlebar button left the capture stream running forever in the
/// background with nowhere to send its frames.
pub fn stop_capture(app: &AppHandle) -> Result<(), String> {
    let stream = app.state::<CaptureState>().0.lock().unwrap().take();
    if let Some(stream) = stream {
        stream.stop_capture().map_err(|e| e.to_string())?;
    }
    if let Some(mirror) = app.get_webview_window("mirror") {
        let _ = mirror.hide();
    }
    let _ = app.emit_to("main", "mirror-stopped", ());
    Ok(())
}

use crate::native_mirror::{self, RendererAccess};
use objc2::MainThreadMarker;
use screencapturekit::cv::CVPixelBufferLockFlags;
use screencapturekit::prelude::*;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tauri::ipc::{Channel, Response};
use tauri::{AppHandle, Emitter, EventId, Listener, LogicalSize, Manager};

#[derive(Clone, Copy, PartialEq)]
struct MirrorRegion {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale_factor: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionMode {
    Native,
    Jpeg,
}

#[derive(Clone, Copy)]
enum NativePreference {
    Auto,
    ForceJpeg,
}

/// Sendable state for one complete capture session. Native AppKit and
/// AVFoundation objects remain in native_mirror's main-thread thread-local;
/// only its narrowly synchronized renderer access is shared with SCK.
struct CaptureSession {
    stream: SCStream,
    frame_ack_listener: Option<EventId>,
    channel: Channel<Response>,
    latest_applied_region: MirrorRegion,
    mode: SessionMode,
    request_id: String,
    generation: u64,
    active: Arc<AtomicBool>,
    fallback_requested: Arc<AtomicBool>,
    renderer_access: Option<Arc<Mutex<RendererAccess>>>,
}

#[derive(Default)]
struct CaptureStateInner {
    generation: u64,
    request_id: Option<String>,
    session: Option<CaptureSession>,
}

struct InvalidatedCapture {
    request_id: Option<String>,
    previous: Option<CaptureSession>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MirrorStoppedEvent {
    request_id: Option<String>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MirrorErrorEvent {
    request_id: String,
    message: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MirrorFramePresented {
    request_id: String,
}

#[derive(Default)]
pub struct CaptureState {
    inner: Mutex<CaptureStateInner>,
}

struct PreparedCapture {
    filter: SCContentFilter,
    config: SCStreamConfiguration,
}

impl PreparedCapture {
    fn new(region: MirrorRegion) -> Result<Self, String> {
        let display = find_display(region.x, region.y)?;
        let filter = SCContentFilter::create()
            .with_display(&display)
            .with_excluding_windows(&[])
            .build();
        let config = build_config(
            &display,
            region.x,
            region.y,
            region.width,
            region.height,
            region.scale_factor,
        );
        Ok(Self { filter, config })
    }
}

// Points inset from the guide's true bounds so its own red border line
// (drawn right at the frame's outer edge) never bleeds into the capture.
const CAPTURE_INSET: f64 = 4.0;
const CAPTURE_FPS: u32 = 15;
// A shared video tile never benefits from more than ~1080p, but a guide
// drawn on a large/Retina display can otherwise ask ScreenCaptureKit for
// several times that many pixels — every one of them has to be BGRA->RGB
// converted and JPEG-encoded per frame, so an uncapped resolution is the
// single biggest lever on encode latency.
const MAX_CAPTURE_DIMENSION: f64 = 1920.0;

fn lock_capture_state(state: &CaptureState) -> MutexGuard<'_, CaptureStateInner> {
    // Lifecycle cleanup must continue even if unrelated code panicked while
    // holding this mutex. No stream operation is performed under the guard.
    state.inner.lock().unwrap_or_else(PoisonError::into_inner)
}

fn main_thread_marker() -> Result<MainThreadMarker, String> {
    MainThreadMarker::new()
        .ok_or_else(|| "mirror capture commands must run on the main thread".to_string())
}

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
            x >= f.origin.x
                && x < f.origin.x + f.size.width
                && y >= f.origin.y
                && y < f.origin.y + f.size.height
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

fn build_config(
    display: &SCDisplay,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale_factor: f64,
) -> SCStreamConfiguration {
    let rect = source_rect_for(display, x, y, width, height);
    let physical_w = rect.size.width * scale_factor;
    let physical_h = rect.size.height * scale_factor;
    // ScreenCaptureKit will scale down for us when width/height are set
    // smaller than the source rect's native pixel size — we just have to
    // ask for it, which is what keeps a giant guide on a big display from
    // costing proportionally more CPU per frame.
    let downscale = (MAX_CAPTURE_DIMENSION / physical_w.max(physical_h)).min(1.0);
    let out_width = (physical_w * downscale).round().max(1.0) as u32;
    let out_height = (physical_h * downscale).round().max(1.0) as u32;

    SCStreamConfiguration::new()
        .with_source_rect(rect)
        .with_width(out_width)
        .with_height(out_height)
        .with_pixel_format(PixelFormat::BGRA)
        .with_fps(CAPTURE_FPS)
        // Apple's default (8). Explicit queueing matters: depth 1 starved
        // delivery in testing, and consumers drop rather than backlog.
        .with_queue_depth(8)
}

fn encode_frame(sample: &CMSampleBuffer) -> Option<Vec<u8>> {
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
    // No need to carry width/height alongside the bytes — the JPEG header
    // already encodes its own dimensions, and the frontend decodes via
    // `createImageBitmap`, which reads them directly.
    Some(jpeg)
}

/// Increment the generation and take the old complete session while holding
/// the state lock. Invalidating first makes every queued fallback from an old
/// SCK callback a no-op. All stream and native teardown happens after release.
fn invalidate_session(app: &AppHandle, next_request_id: Option<String>) -> InvalidatedCapture {
    let state = app.state::<CaptureState>();
    let mut inner = lock_capture_state(&state);
    inner.generation = inner.generation.wrapping_add(1);
    let request_id = std::mem::replace(&mut inner.request_id, next_request_id);
    let previous = inner.session.take();
    if let Some(previous) = &previous {
        previous.active.store(false, Ordering::Release);
    }
    InvalidatedCapture {
        request_id,
        previous,
    }
}

/// Atomically invalidate only the named request. Checking and invalidating in
/// separate lock acquisitions would let a newer session publish in between and
/// then be stopped by this older cleanup.
fn invalidate_session_for_request(
    app: &AppHandle,
    expected_request_id: &str,
) -> Option<InvalidatedCapture> {
    let state = app.state::<CaptureState>();
    let mut inner = lock_capture_state(&state);
    if inner.request_id.as_deref() != Some(expected_request_id) {
        return None;
    }
    inner.generation = inner.generation.wrapping_add(1);
    let request_id = inner.request_id.take();
    let previous = inner.session.take();
    if let Some(previous) = &previous {
        previous.active.store(false, Ordering::Release);
    }
    Some(InvalidatedCapture {
        request_id,
        previous,
    })
}

fn generation_is_current(app: &AppHandle, generation: u64) -> bool {
    let state = app.state::<CaptureState>();
    let is_current = lock_capture_state(&state).generation == generation;
    is_current
}

fn acknowledgement_matches(payload: &str, expected_request_id: &str) -> bool {
    serde_json::from_str::<MirrorFramePresented>(payload)
        .is_ok_and(|acknowledgement| acknowledgement.request_id == expected_request_id)
}

fn emit_mirror_error(app: &AppHandle, request_id: String, message: String) {
    // Broadcast the small lifecycle event so both the control panel and mirror
    // can invalidate their matching request-scoped state. JPEG bytes remain
    // targeted to the mirror's Channel and never use this broadcast path.
    let _ = app.emit(
        "mirror-error",
        MirrorErrorEvent {
            request_id,
            message,
        },
    );
}

fn emit_mirror_stopped(app: &AppHandle, request_id: Option<String>) {
    let _ = app.emit("mirror-stopped", MirrorStoppedEvent { request_id });
}

/// Disable callbacks/listeners before stopping SCK, stop without any state or
/// renderer lock held, then flush/detach native UI on the main thread. Native
/// cleanup runs even when ScreenCaptureKit reports a stop error.
fn teardown_session(
    app: &AppHandle,
    mtm: MainThreadMarker,
    previous: CaptureSession,
) -> Result<(), String> {
    previous.active.store(false, Ordering::Release);
    if let Some(listener) = previous.frame_ack_listener {
        app.unlisten(listener);
    }
    if let Some(access) = &previous.renderer_access {
        native_mirror::disable_renderer(access);
    }

    let result = previous
        .stream
        .stop_capture()
        .map_err(|error| error.to_string());
    native_mirror::flush_and_detach(mtm, previous.generation);
    result
}

/// Clean a stream which was never published into CaptureState. This is used
/// for handler/start failures and the defensive generation-conflict path.
fn cleanup_unpublished_session(
    app: &AppHandle,
    mtm: MainThreadMarker,
    generation: u64,
    stream: &SCStream,
    active: &AtomicBool,
    frame_ack_listener: Option<EventId>,
    renderer_access: Option<&Arc<Mutex<RendererAccess>>>,
    stop_stream: bool,
) -> Option<String> {
    active.store(false, Ordering::Release);
    if let Some(listener) = frame_ack_listener {
        app.unlisten(listener);
    }
    if let Some(access) = renderer_access {
        native_mirror::disable_renderer(access);
    }
    let stop_error = if stop_stream {
        stream.stop_capture().err().map(|error| error.to_string())
    } else {
        None
    };
    native_mirror::flush_and_detach(mtm, generation);
    stop_error
}

#[allow(clippy::too_many_arguments)]
fn start_fresh_capture(
    app: &AppHandle,
    channel: Channel<Response>,
    request_id: String,
    region: MirrorRegion,
    preference: NativePreference,
    prepared: PreparedCapture,
    mtm: MainThreadMarker,
) -> Result<(), String> {
    let generation = {
        let state = app.state::<CaptureState>();
        let inner = lock_capture_state(&state);
        if inner.session.is_some() || inner.request_id.as_deref() != Some(request_id.as_str()) {
            return Err("capture start was superseded by another request".to_string());
        }
        inner.generation
    };

    let (mode, renderer_access) = match preference {
        NativePreference::Auto if native_mirror::is_supported() => {
            match native_mirror::attach(app, mtm, generation) {
                Ok(access) => (SessionMode::Native, Some(access)),
                Err(error) => {
                    eprintln!("Native mirror setup failed; using JPEG for this session: {error}");
                    (SessionMode::Jpeg, None)
                }
            }
        }
        _ => (SessionMode::Jpeg, None),
    };

    let active = Arc::new(AtomicBool::new(true));
    let fallback_requested = Arc::new(AtomicBool::new(false));
    let delegate_active = Arc::clone(&active);
    let delegate_handle = app.clone();
    let delegate_request_id = request_id.clone();
    let delegate = ErrorHandler::new(move |error| {
        request_terminal_cleanup(
            &delegate_handle,
            generation,
            &delegate_active,
            &delegate_request_id,
            error.to_string(),
        );
    });
    let mut stream = SCStream::new_with_delegate(&prepared.filter, &prepared.config, delegate);

    // JPEG mode retains the existing end-to-end one-frame backpressure. Native
    // mode deliberately installs no ACK listener: AVSampleBufferVideoRenderer's
    // own readiness flag is its backpressure signal.
    let (frame_ack_listener, jpeg_frame_in_flight) = if mode == SessionMode::Jpeg {
        let frame_in_flight = Arc::new(AtomicBool::new(false));
        let acknowledge = Arc::clone(&frame_in_flight);
        let expected_request_id = request_id.clone();
        let listener = app.listen("mirror-frame-presented", move |event| {
            if acknowledgement_matches(event.payload(), &expected_request_id) {
                acknowledge.store(false, Ordering::Release);
            }
        });
        (Some(listener), Some(frame_in_flight))
    } else {
        (None, None)
    };

    let registration = match mode {
        SessionMode::Native => {
            let callback_access = Arc::clone(
                renderer_access
                    .as_ref()
                    .expect("native mode always has renderer access"),
            );
            let callback_active = Arc::clone(&active);
            let callback_fallback = Arc::clone(&fallback_requested);
            let handle = app.clone();
            stream.add_output_handler(
                move |sample: CMSampleBuffer, of_type: SCStreamOutputType| {
                    if !matches!(of_type, SCStreamOutputType::Screen)
                        || !callback_active.load(Ordering::Acquire)
                        || callback_fallback.load(Ordering::Acquire)
                    {
                        return;
                    }
                    if let Err(diagnostic) =
                        native_mirror::enqueue_sample(&callback_access, &sample)
                    {
                        request_runtime_fallback(
                            &handle,
                            generation,
                            &callback_active,
                            &callback_fallback,
                            &callback_access,
                            diagnostic,
                        );
                    }
                },
                SCStreamOutputType::Screen,
            )
        }
        SessionMode::Jpeg => {
            let frame_in_flight = Arc::clone(
                jpeg_frame_in_flight
                    .as_ref()
                    .expect("JPEG mode always has an ACK gate"),
            );
            let callback_active = Arc::clone(&active);
            let callback_channel = channel.clone();
            stream.add_output_handler(
                move |sample: CMSampleBuffer, of_type: SCStreamOutputType| {
                    if !matches!(of_type, SCStreamOutputType::Screen)
                        || !callback_active.load(Ordering::Acquire)
                    {
                        return;
                    }
                    // At most one frame may be encoding, crossing IPC, decoding,
                    // or painting. The mirror acknowledges each painted frame.
                    if frame_in_flight.swap(true, Ordering::AcqRel) {
                        return;
                    }

                    let Some(bytes) = encode_frame(&sample) else {
                        frame_in_flight.store(false, Ordering::Release);
                        return;
                    };
                    if !callback_active.load(Ordering::Acquire) {
                        frame_in_flight.store(false, Ordering::Release);
                        return;
                    }
                    if callback_channel.send(Response::new(bytes)).is_err() {
                        frame_in_flight.store(false, Ordering::Release);
                    }
                },
                SCStreamOutputType::Screen,
            )
        }
    };

    if registration.is_none() {
        cleanup_unpublished_session(
            app,
            mtm,
            generation,
            &stream,
            &active,
            frame_ack_listener,
            renderer_access.as_ref(),
            false,
        );
        return Err("ScreenCaptureKit rejected the mirror output handler".to_string());
    }

    // Anchor the native first-frame watchdog at actual stream start.
    if let Some(access) = &renderer_access {
        native_mirror::note_stream_started(access);
    }
    // Starting is blocking inside screencapturekit, but no CaptureState or
    // renderer mutex is held. Runtime fallback only schedules asynchronously,
    // so a native callback never waits for this main thread.
    if let Err(error) = stream.start_capture() {
        cleanup_unpublished_session(
            app,
            mtm,
            generation,
            &stream,
            &active,
            frame_ack_listener,
            renderer_access.as_ref(),
            false,
        );
        return Err(error.to_string());
    }

    // Publish only a completely started session. If a future re-entrant caller
    // invalidated this generation during startup, stop this stream outside the
    // lock rather than overwriting its newer session.
    let mut watchdog_session: Option<(
        Arc<Mutex<RendererAccess>>,
        Arc<AtomicBool>,
        Arc<AtomicBool>,
    )> = None;
    let state = app.state::<CaptureState>();
    let mut inner = lock_capture_state(&state);
    if inner.generation == generation
        && inner.request_id.as_deref() == Some(request_id.as_str())
        && inner.session.is_none()
    {
        if mode == SessionMode::Native {
            watchdog_session = renderer_access.as_ref().map(|access| {
                (
                    Arc::clone(access),
                    Arc::clone(&active),
                    Arc::clone(&fallback_requested),
                )
            });
        }
        inner.session = Some(CaptureSession {
            stream,
            frame_ack_listener,
            channel,
            latest_applied_region: region,
            mode,
            request_id,
            generation,
            active,
            fallback_requested,
            renderer_access,
        });
        drop(inner);
    } else {
        drop(inner);
        let stop_error = cleanup_unpublished_session(
            app,
            mtm,
            generation,
            &stream,
            &active,
            frame_ack_listener,
            renderer_access.as_ref(),
            true,
        );
        return Err(match stop_error {
            Some(error) => {
                format!("capture start was superseded; stopping it also failed: {error}")
            }
            None => "capture start was superseded by another lifecycle operation".to_string(),
        });
    }

    if generation_is_current(app, generation) {
        if let Some(mirror) = app.get_webview_window("mirror") {
            let _ = mirror.set_size(LogicalSize::new(region.width, region.height));
            let _ = mirror.show();
            let _ = mirror.set_focus();
        }
        // The native layer was framed at attach time, before this resize/show.
        native_mirror::sync_layer_frame(mtm, generation);
    }

    // Timer-based watchdog: covers a stream that delivers no callbacks at all
    // (the in-callback check in enqueue_sample can never fire then). It only
    // ever requests the generation-checked JPEG fallback.
    if let Some((access, watchdog_active, watchdog_fallback)) = watchdog_session {
        let handle = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(native_mirror::FIRST_FRAME_TIMEOUT + std::time::Duration::from_millis(500));
            if watchdog_active.load(Ordering::Acquire)
                && !watchdog_fallback.load(Ordering::Acquire)
                && native_mirror::watchdog_expired(&access)
            {
                request_runtime_fallback(
                    &handle,
                    generation,
                    &watchdog_active,
                    &watchdog_fallback,
                    &access,
                    "native renderer produced no frame after stream start (timer watchdog)"
                        .to_string(),
                );
            }
        });
    }

    Ok(())
}

/// A native failure never changes the running callback into a JPEG encoder.
/// It disables native enqueueing and schedules only Sendable generation +
/// diagnostic data. The main thread verifies both before creating a new JPEG
/// session with the original channel and last applied region.
fn request_runtime_fallback(
    app: &AppHandle,
    generation: u64,
    active: &AtomicBool,
    fallback_requested: &AtomicBool,
    renderer_access: &Arc<Mutex<RendererAccess>>,
    diagnostic: String,
) {
    if !active.load(Ordering::Acquire)
        || fallback_requested
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return;
    }
    native_mirror::disable_renderer(renderer_access);

    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        restart_with_jpeg(&handle, generation, diagnostic);
    }) {
        // There is no safe off-main UI teardown alternative. This can only
        // occur while the event loop is disappearing; explicit stop still
        // remains generation-safe if the loop is running again.
        eprintln!("Could not schedule native mirror JPEG fallback: {error}");
    }
}

fn verified_fallback_request(
    app: &AppHandle,
    generation: u64,
) -> Option<(Channel<Response>, MirrorRegion, String)> {
    let state = app.state::<CaptureState>();
    let inner = lock_capture_state(&state);
    let session = inner.session.as_ref()?;
    if inner.generation == generation
        && inner.request_id.as_ref() == Some(&session.request_id)
        && session.generation == generation
        && session.mode == SessionMode::Native
        && session.fallback_requested.load(Ordering::Acquire)
    {
        Some((
            session.channel.clone(),
            session.latest_applied_region,
            session.request_id.clone(),
        ))
    } else {
        None
    }
}

fn fallback_failed(app: &AppHandle, request_id: &str, diagnostic: &str, error: String) {
    if let Some(mirror) = app.get_webview_window("mirror") {
        let _ = mirror.hide();
    }
    emit_mirror_error(
        app,
        request_id.to_string(),
        format!("Native mirror failed ({diagnostic}); JPEG fallback failed: {error}"),
    );
}

fn restart_with_jpeg(app: &AppHandle, failed_generation: u64, diagnostic: String) {
    let Some((channel, region, request_id)) = verified_fallback_request(app, failed_generation)
    else {
        return;
    };
    let Some(mtm) = MainThreadMarker::new() else {
        emit_mirror_error(
            app,
            request_id,
            "Native mirror fallback could not run on the main thread".to_string(),
        );
        return;
    };

    // Internal teardown does not emit mirror-stopped: the mirror remains
    // logically running while its implementation changes to a fresh stream.
    let invalidated = invalidate_session(app, Some(request_id.clone()));
    let Some(previous) = invalidated.previous else {
        return;
    };
    if let Err(error) = teardown_session(app, mtm, previous) {
        fallback_failed(app, &request_id, &diagnostic, error);
        return;
    }

    let prepared = match PreparedCapture::new(region) {
        Ok(prepared) => prepared,
        Err(error) => {
            fallback_failed(app, &request_id, &diagnostic, error);
            return;
        }
    };
    if let Err(error) = start_fresh_capture(
        app,
        channel,
        request_id.clone(),
        region,
        NativePreference::ForceJpeg,
        prepared,
        mtm,
    ) {
        fallback_failed(app, &request_id, &diagnostic, error);
        return;
    }
    eprintln!("Native mirror failed ({diagnostic}); restarted with JPEG rendering");
}

/// ScreenCaptureKit reports unexpected terminal errors on its delegate queue.
/// Do not perform AppKit teardown or a blocking stream stop there: suppress
/// frames immediately and schedule only Sendable request/error data.
fn request_terminal_cleanup(
    app: &AppHandle,
    generation: u64,
    active: &AtomicBool,
    request_id: &str,
    diagnostic: String,
) {
    if !active.swap(false, Ordering::AcqRel) {
        return;
    }
    let handle = app.clone();
    let request_id = request_id.to_string();
    if let Err(error) = app.run_on_main_thread(move || {
        handle_terminal_stream_error(&handle, generation, request_id, diagnostic);
    }) {
        eprintln!("Could not schedule terminal capture cleanup: {error}");
    }
}

fn handle_terminal_stream_error(
    app: &AppHandle,
    generation: u64,
    request_id: String,
    diagnostic: String,
) {
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("Terminal capture cleanup was not scheduled on the main thread");
        return;
    };
    let is_current = {
        let state = app.state::<CaptureState>();
        let inner = lock_capture_state(&state);
        inner.generation == generation
            && inner.request_id.as_deref() == Some(request_id.as_str())
            && inner.session.as_ref().is_some_and(|session| {
                session.generation == generation && session.request_id == request_id
            })
    };
    if !is_current {
        return;
    }

    let invalidated = invalidate_session(app, None);
    let cleanup_error = invalidated.previous.and_then(|previous| {
        teardown_session(app, mtm, previous)
            .err()
            .map(|error| error.to_string())
    });
    hide_mirror(app);
    let message = match cleanup_error {
        Some(error) => format!("{diagnostic}; capture cleanup also failed: {error}"),
        None => diagnostic,
    };
    emit_mirror_error(app, request_id, message);
}

#[tauri::command]
pub fn start_mirror(
    app: AppHandle,
    channel: Channel<Response>,
    request_id: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale_factor: f64,
) -> Result<(), String> {
    let mtm = main_thread_marker()?;
    let region = MirrorRegion {
        x,
        y,
        width,
        height,
        scale_factor,
    };
    // Resolve display/config before disrupting a working old session.
    let prepared = PreparedCapture::new(region)?;

    let invalidated = invalidate_session(&app, Some(request_id.clone()));
    if let Some(previous) = invalidated.previous {
        if let Err(error) = teardown_session(&app, mtm, previous) {
            // The old session is already disabled/detached, but a failed stop
            // makes starting a replacement unsafe.
            hide_mirror(&app);
            return Err(format!("could not stop the previous capture: {error}"));
        }
    }

    let result = start_fresh_capture(
        &app,
        channel,
        request_id,
        region,
        NativePreference::Auto,
        prepared,
        mtm,
    );
    if result.is_err() {
        hide_mirror(&app);
    }
    result
}

#[tauri::command]
pub fn update_mirror_region(
    app: AppHandle,
    request_id: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale_factor: f64,
) -> Result<(), String> {
    let mtm = main_thread_marker()?;
    let region = MirrorRegion {
        x,
        y,
        width,
        height,
        scale_factor,
    };
    let (generation, latest_applied_region, channel, mode) = {
        let state = app.state::<CaptureState>();
        let inner = lock_capture_state(&state);
        let Some(session) = inner.session.as_ref().filter(|session| {
            inner.request_id.as_ref() == Some(&session.request_id)
                && session.request_id == request_id
        }) else {
            return Ok(());
        };
        (
            session.generation,
            session.latest_applied_region,
            session.channel.clone(),
            session.mode,
        )
    };

    // ScreenCaptureKit's update_configuration stalled frame delivery in
    // testing (callbacks stopped after a few frames), including for the
    // unchanged-region reconcile issued right after start. So: near-identical
    // regions (rounding jitter from guide reads) are a no-op beyond window
    // sync, and real changes restart the stream session instead.
    let near_identical = (region.x - latest_applied_region.x).abs() <= 2.0
        && (region.y - latest_applied_region.y).abs() <= 2.0
        && (region.width - latest_applied_region.width).abs() <= 2.0
        && (region.height - latest_applied_region.height).abs() <= 2.0
        && region.scale_factor == latest_applied_region.scale_factor;
    if near_identical {
        if let Some(mirror) = app.get_webview_window("mirror") {
            let _ = mirror.set_size(LogicalSize::new(width, height));
        }
        native_mirror::sync_layer_frame(mtm, generation);
        return Ok(());
    }

    let prepared = PreparedCapture::new(region)?;
    let invalidated = invalidate_session(&app, Some(request_id.clone()));
    let Some(previous) = invalidated.previous else {
        return Ok(());
    };
    teardown_session(&app, mtm, previous)?;
    let preference = match mode {
        SessionMode::Native => NativePreference::Auto,
        SessionMode::Jpeg => NativePreference::ForceJpeg,
    };
    start_fresh_capture(&app, channel, request_id, region, preference, prepared, mtm)
}

#[tauri::command]
pub fn stop_mirror(app: AppHandle, request_id: String) -> Result<(), String> {
    let mtm = main_thread_marker()?;
    // A delayed stop for an old request must never tear down its replacement.
    // The identity check and invalidation happen under one lock acquisition.
    let Some(invalidated) = invalidate_session_for_request(&app, &request_id) else {
        return Ok(());
    };
    finish_stop(&app, mtm, invalidated)
}

fn hide_mirror(app: &AppHandle) {
    if let Some(mirror) = app.get_webview_window("mirror") {
        let _ = mirror.hide();
    }
}

/// Stops the capture stream and hides the mirror window, then tells the
/// control panel so its "Stop Mirroring" button/status don't go stale.
/// Shared by the `stop_mirror` command and the mirror window's close-request
/// handler (src/lib.rs). Cleanup continues even if SCK's stop call fails.
fn finish_stop(
    app: &AppHandle,
    mtm: MainThreadMarker,
    invalidated: InvalidatedCapture,
) -> Result<(), String> {
    let result = if let Some(previous) = invalidated.previous {
        teardown_session(app, mtm, previous)
    } else {
        Ok(())
    };
    hide_mirror(app);
    // A redundant close with no active request must not broadcast a null ID
    // that a delayed listener could mistake for its newer session.
    if invalidated.request_id.is_some() {
        emit_mirror_stopped(app, invalidated.request_id);
    }
    result
}

pub fn stop_capture(app: &AppHandle) -> Result<(), String> {
    let mtm = main_thread_marker()?;
    let invalidated = invalidate_session(app, None);
    finish_stop(app, mtm, invalidated)
}

#[cfg(test)]
mod tests {
    use super::acknowledgement_matches;

    #[test]
    fn jpeg_acknowledgements_are_scoped_to_their_request() {
        assert!(acknowledgement_matches(
            r#"{"requestId":"request-42"}"#,
            "request-42"
        ));
        assert!(!acknowledgement_matches(
            r#"{"requestId":"request-41"}"#,
            "request-42"
        ));
        assert!(!acknowledgement_matches("null", "request-42"));
        assert!(!acknowledgement_matches("not-json", "request-42"));
    }
}

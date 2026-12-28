use crate::diag;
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

#[derive(Debug, PartialEq, Eq)]
enum SelfExclusion<A, W> {
    Applications(Vec<A>),
    Windows(Vec<W>),
    None,
}

fn resolve_self_exclusion<A, W>(
    apps: impl IntoIterator<Item = A>,
    windows: impl FnOnce() -> Vec<W>,
    current_pid: u32,
    mut app_pid: impl FnMut(&A) -> i32,
    mut window_pid: impl FnMut(&W) -> Option<i32>,
) -> SelfExclusion<A, W> {
    let Ok(pid) = i32::try_from(current_pid) else {
        return SelfExclusion::None;
    };
    let matched_apps: Vec<A> = apps.into_iter().filter(|a| app_pid(a) == pid).collect();
    if !matched_apps.is_empty() {
        return SelfExclusion::Applications(matched_apps);
    }
    let matched_windows: Vec<W> = windows()
        .into_iter()
        .filter(|w| window_pid(w) == Some(pid))
        .collect();
    if !matched_windows.is_empty() {
        return SelfExclusion::Windows(matched_windows);
    }
    SelfExclusion::None
}

/// Exclude Screen Reflection's own process from display capture so overlapping
/// the mirror window, guide border strips, or control panel on the framed zone
/// never produces recursive mirror-in-mirror frames. Application-level
/// exclusion applies dynamically even when the mirror window is still hidden
/// during stream preparation.
fn build_content_filter(
    content: &SCShareableContent,
    display: &SCDisplay,
    current_pid: u32,
) -> SCContentFilter {
    match resolve_self_exclusion(
        content.applications(),
        || content.windows(),
        current_pid,
        SCRunningApplication::process_id,
        |window| window.owning_application().map(|app| app.process_id()),
    ) {
        SelfExclusion::Applications(apps) => {
            let names: Vec<String> = apps
                .iter()
                .map(|app| format!("{}({})", app.application_name(), app.process_id()))
                .collect();
            diag::log(
                "INFO",
                "capture",
                format!(
                    "self-exclusion: Applications({}) [{}]",
                    apps.len(),
                    names.join(", ")
                ),
            );
            let app_refs: Vec<&SCRunningApplication> = apps.iter().collect();
            SCContentFilter::create()
                .with_display(display)
                .with_excluding_applications(&app_refs, &[])
                .build()
        }
        SelfExclusion::Windows(windows) => {
            diag::log(
                "INFO",
                "capture",
                format!("self-exclusion: Windows({}) for pid={current_pid}", windows.len()),
            );
            let window_refs: Vec<&SCWindow> = windows.iter().collect();
            SCContentFilter::create()
                .with_display(display)
                .with_excluding_windows(&window_refs)
                .build()
        }
        SelfExclusion::None => {
            diag::log(
                "WARN",
                "capture",
                format!(
                    "self-exclusion: None (pid {current_pid} not found in SCShareableContent)"
                ),
            );
            SCContentFilter::create()
                .with_display(display)
                .with_excluding_windows(&[])
                .build()
        }
    }
}

impl PreparedCapture {
    fn new(region: MirrorRegion) -> Result<Self, String> {
        if region.width < MIN_CAPTURE_DIMENSION || region.height < MIN_CAPTURE_DIMENSION {
            let message = format!(
                "capture region is too small ({:.0}x{:.0}pt); show or enlarge the guide first",
                region.width, region.height
            );
            diag::log("WARN", "capture", &message);
            return Err(message);
        }
        let content = SCShareableContent::get().map_err(|e| {
            let msg = e.to_string();
            diag::log("ERROR", "capture", format!("SCShareableContent::get failed: {msg}"));
            msg
        })?;
        let display = find_display(&content, region)?;
        let df = display.frame();
        let filter = build_content_filter(&content, &display, std::process::id());
        let rect = source_rect_for(&display, region.x, region.y, region.width, region.height);
        let config = build_config(
            &display,
            region.x,
            region.y,
            region.width,
            region.height,
            region.scale_factor,
        );
        diag::log(
            "INFO",
            "capture",
            format!(
                "prepared capture: display_id={} display_frame=({:.0},{:.0} {:.0}x{:.0}) \
                 region=({:.1},{:.1} {:.1}x{:.1} @{:.2}x) source_rect=({:.1},{:.1} {:.1}x{:.1}) \
                 out={}x{} fps={} queue_depth=8",
                display.display_id(),
                df.origin.x,
                df.origin.y,
                df.size.width,
                df.size.height,
                region.x,
                region.y,
                region.width,
                region.height,
                region.scale_factor,
                rect.origin.x,
                rect.origin.y,
                rect.size.width,
                rect.size.height,
                config.width(),
                config.height(),
                CAPTURE_FPS,
            ),
        );
        Ok(Self { filter, config })
    }
}

// Points inset from the guide's true bounds so its own red border line
// (drawn right at the frame's outer edge) never bleeds into the capture.
const CAPTURE_INSET: f64 = 4.0;
const MIN_CAPTURE_DIMENSION: f64 = 32.0;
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

fn select_display_index(
    frames: &[(f64, f64, f64, f64)],
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Option<usize> {
    let cx = x + width / 2.0;
    let cy = y + height / 2.0;
    if let Some(idx) = frames.iter().position(|&(fx, fy, fw, fh)| {
        cx >= fx && cx < fx + fw && cy >= fy && cy < fy + fh
    }) {
        return Some(idx);
    }
    frames
        .iter()
        .enumerate()
        .filter_map(|(idx, &(fx, fy, fw, fh))| {
            let overlap_w = (x + width).min(fx + fw) - x.max(fx);
            let overlap_h = (y + height).min(fy + fh) - y.max(fy);
            (overlap_w > 0.0 && overlap_h > 0.0).then_some((idx, overlap_w * overlap_h))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(idx, _)| idx)
}

fn find_display(content: &SCShareableContent, region: MirrorRegion) -> Result<SCDisplay, String> {
    let displays = content.displays();
    let frames: Vec<(f64, f64, f64, f64)> = displays
        .iter()
        .map(|d| {
            let f = d.frame();
            (f.origin.x, f.origin.y, f.size.width, f.size.height)
        })
        .collect();
    let idx = select_display_index(&frames, region.x, region.y, region.width, region.height)
        .ok_or_else(|| "no display found under the guide".to_string())?;
    Ok(displays.into_iter().nth(idx).expect("index came from displays"))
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

fn bgra_to_rgb(data: &[u8], width: u32, height: u32, stride: usize) -> Option<Vec<u8>> {
    if width == 0 || height == 0 {
        return None;
    }
    let width_usize = usize::try_from(width).ok()?;
    let height_usize = usize::try_from(height).ok()?;
    let row_bytes = width_usize.checked_mul(4)?;
    if stride < row_bytes {
        return None;
    }
    let rgb_len = width_usize.checked_mul(height_usize)?.checked_mul(3)?;
    let mut rgb = Vec::with_capacity(rgb_len);
    for row_idx in 0..height_usize {
        let row_start = row_idx.checked_mul(stride)?;
        let row_end = row_start.checked_add(row_bytes)?;
        let row = data.get(row_start..row_end)?;
        for px in row.chunks_exact(4) {
            // Source is BGRA; JPEG encoding below wants RGB.
            rgb.push(px[2]);
            rgb.push(px[1]);
            rgb.push(px[0]);
        }
    }
    Some(rgb)
}

struct FrameInFlightGuard<'a> {
    flag: &'a AtomicBool,
    armed: bool,
}

impl<'a> FrameInFlightGuard<'a> {
    fn try_acquire(flag: &'a AtomicBool) -> Option<Self> {
        if flag.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self { flag, armed: true })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for FrameInFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(false, Ordering::Release);
        }
    }
}

fn encode_frame(sample: &CMSampleBuffer) -> Option<Vec<u8>> {
    let pixel_buffer = sample.image_buffer()?;
    if PixelFormat::from(pixel_buffer.pixel_format()) != PixelFormat::BGRA {
        return None;
    }
    let guard = pixel_buffer.lock(CVPixelBufferLockFlags::READ_ONLY).ok()?;
    let width = u32::try_from(guard.width()).ok()?;
    let height = u32::try_from(guard.height()).ok()?;
    let stride = guard.bytes_per_row();
    let data = guard.as_slice();
    let rgb = bgra_to_rgb(data, width, height, stride)?;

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
    diag::log(
        "INFO",
        "capture",
        format!(
            "teardown_session gen={} req={} mode={}",
            previous.generation,
            previous.request_id,
            match previous.mode {
                SessionMode::Native => "native",
                SessionMode::Jpeg => "jpeg",
            }
        ),
    );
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
    if let Err(ref error) = result {
        diag::log(
            "WARN",
            "capture",
            format!("stop_capture failed during teardown gen={}: {error}", previous.generation),
        );
    }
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
    focus_mirror: bool,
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
                    diag::log(
                        "WARN",
                        "capture",
                        format!("Native mirror setup failed; using JPEG for gen={generation}: {error}"),
                    );
                    (SessionMode::Jpeg, None)
                }
            }
        }
        _ => (SessionMode::Jpeg, None),
    };
    diag::log(
        "INFO",
        "capture",
        format!(
            "start_fresh_capture gen={generation} req={request_id} mode={} focus={focus_mirror}",
            match mode {
                SessionMode::Native => "native",
                SessionMode::Jpeg => "jpeg",
            }
        ),
    );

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
            let jpeg_stats = Mutex::new((0u64, 0u64, std::time::Instant::now()));
            stream.add_output_handler(
                move |sample: CMSampleBuffer, of_type: SCStreamOutputType| {
                    if !matches!(of_type, SCStreamOutputType::Screen)
                        || !callback_active.load(Ordering::Acquire)
                    {
                        return;
                    }
                    // At most one frame may be encoding, crossing IPC, decoding,
                    // or painting. The mirror acknowledges each painted frame.
                    // The RAII guard guarantees the latch clears on early return
                    // or unwind if SCK catches a panic inside the callback.
                    let Some(mut in_flight_guard) = FrameInFlightGuard::try_acquire(&frame_in_flight)
                    else {
                        return;
                    };

                    let Some(bytes) = encode_frame(&sample) else {
                        return;
                    };
                    if !callback_active.load(Ordering::Acquire) {
                        return;
                    }
                    let byte_len = bytes.len();
                    if callback_channel.send(Response::new(bytes)).is_err() {
                        return;
                    }
                    in_flight_guard.disarm();
                    if let Ok(mut stats) = jpeg_stats.lock() {
                        stats.0 += 1;
                        stats.1 += byte_len as u64;
                        if stats.0 == 1
                            || stats.0 % 30 == 0
                            || stats.2.elapsed() >= std::time::Duration::from_secs(5)
                        {
                            diag::log(
                                "INFO",
                                "capture",
                                format!(
                                    "jpeg sent frames={} last_bytes={byte_len} total_kb={}",
                                    stats.0,
                                    stats.1 / 1024
                                ),
                            );
                            stats.2 = std::time::Instant::now();
                        }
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
        diag::log(
            "ERROR",
            "capture",
            format!("stream.start_capture failed gen={generation}: {error}"),
        );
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
    diag::log(
        "INFO",
        "capture",
        format!("stream.start_capture succeeded gen={generation}"),
    );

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
            let size_res = mirror.set_size(LogicalSize::new(region.width, region.height));
            let show_res = mirror.show();
            let focus_res = if focus_mirror { mirror.set_focus() } else { Ok(()) };
            diag::log(
                "INFO",
                "capture",
                format!(
                    "mirror window updated gen={generation} size={:.0}x{:.0} set_size={size_res:?} show={show_res:?} focus={focus_mirror}:{focus_res:?}",
                    region.width, region.height
                ),
            );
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
    diag::log(
        "WARN",
        "capture",
        format!("request_runtime_fallback gen={generation}: {diagnostic}"),
    );
    native_mirror::disable_renderer(renderer_access);

    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        restart_with_jpeg(&handle, generation, diagnostic);
    }) {
        // There is no safe off-main UI teardown alternative. This can only
        // occur while the event loop is disappearing; explicit stop still
        // remains generation-safe if the loop is running again.
        diag::log(
            "ERROR",
            "capture",
            format!("Could not schedule native mirror JPEG fallback: {error}"),
        );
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
        false,
    ) {
        fallback_failed(app, &request_id, &diagnostic, error);
        return;
    }
    diag::log(
        "WARN",
        "capture",
        format!("Native mirror failed ({diagnostic}); restarted with JPEG rendering"),
    );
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
    diag::log(
        "ERROR",
        "capture",
        format!("SCK terminal error callback gen={generation} req={request_id}: {diagnostic}"),
    );
    let handle = app.clone();
    let request_id = request_id.to_string();
    if let Err(error) = app.run_on_main_thread(move || {
        handle_terminal_stream_error(&handle, generation, request_id, diagnostic);
    }) {
        diag::log(
            "ERROR",
            "capture",
            format!("Could not schedule terminal capture cleanup: {error}"),
        );
    }
}

fn handle_terminal_stream_error(
    app: &AppHandle,
    generation: u64,
    request_id: String,
    diagnostic: String,
) {
    let Some(mtm) = MainThreadMarker::new() else {
        diag::log(
            "ERROR",
            "capture",
            "Terminal capture cleanup was not scheduled on the main thread",
        );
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
    diag::log(
        "ERROR",
        "capture",
        format!("handle_terminal_stream_error req={request_id}: {message}"),
    );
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
    diag::log(
        "INFO",
        "capture",
        format!("start_mirror req={request_id} rect=({x:.1},{y:.1} {width:.1}x{height:.1} @{scale_factor:.2}x)"),
    );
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
        true,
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
        diag::log(
            "DEBUG",
            "capture",
            format!(
                "update_mirror_region skipped (near_identical) req={request_id} gen={generation} \
                 size={width:.1}x{height:.1}"
            ),
        );
        if let Some(mirror) = app.get_webview_window("mirror") {
            let _ = mirror.set_size(LogicalSize::new(width, height));
        }
        native_mirror::sync_layer_frame(mtm, generation);
        return Ok(());
    }

    diag::log(
        "INFO",
        "capture",
        format!(
            "update_mirror_region restarting req={request_id} old=({:.1},{:.1} {:.1}x{:.1} @{:.2}x) \
             new=({:.1},{:.1} {:.1}x{:.1} @{:.2}x)",
            latest_applied_region.x,
            latest_applied_region.y,
            latest_applied_region.width,
            latest_applied_region.height,
            latest_applied_region.scale_factor,
            region.x,
            region.y,
            region.width,
            region.height,
            region.scale_factor,
        ),
    );

    let prepared = PreparedCapture::new(region)?;
    let invalidated = invalidate_session(&app, Some(request_id.clone()));
    let Some(previous) = invalidated.previous else {
        return Ok(());
    };
    if let Err(err) = teardown_session(&app, mtm, previous) {
        diag::log(
            "ERROR",
            "capture",
            format!("update_mirror_region teardown failed req={request_id}: {err}"),
        );
        let _ = invalidate_session_for_request(&app, &request_id);
        hide_mirror(&app);
        emit_mirror_error(&app, request_id, err.clone());
        return Err(err);
    }
    let preference = match mode {
        SessionMode::Native => NativePreference::Auto,
        SessionMode::Jpeg => NativePreference::ForceJpeg,
    };
    if let Err(err) =
        start_fresh_capture(&app, channel, request_id.clone(), region, preference, prepared, mtm, false)
    {
        diag::log(
            "ERROR",
            "capture",
            format!("update_mirror_region restart failed req={request_id}: {err}"),
        );
        let _ = invalidate_session_for_request(&app, &request_id);
        hide_mirror(&app);
        emit_mirror_error(&app, request_id, err.clone());
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
pub fn stop_mirror(app: AppHandle, request_id: String) -> Result<(), String> {
    diag::log("INFO", "capture", format!("stop_mirror req={request_id}"));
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
    diag::log("INFO", "capture", "stop_capture (window close)");
    let mtm = main_thread_marker()?;
    let invalidated = invalidate_session(app, None);
    finish_stop(app, mtm, invalidated)
}

#[cfg(test)]
mod tests {
    use super::{
        acknowledgement_matches, bgra_to_rgb, resolve_self_exclusion, select_display_index,
        FrameInFlightGuard, SelfExclusion,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn bgra_to_rgb_rejects_invalid_bounds_and_converts_padded_rows() {
        assert_eq!(bgra_to_rgb(&[], 4, 4, 16), None);
        assert_eq!(bgra_to_rgb(&[0; 16], 4, 4, 12), None);
        assert_eq!(bgra_to_rgb(&[0; 16], 0, 4, 0), None);
        assert_eq!(bgra_to_rgb(&[0; 16], 4, 0, 16), None);
        // Truncated second row.
        assert_eq!(bgra_to_rgb(&[0; 19], 2, 2, 12), None);

        // 2x2 BGRA with 4-byte row padding (stride = 12).
        let data = [
            10, 20, 30, 255, 40, 50, 60, 255, 99, 99, 99, 99, // row 0 + padding
            70, 80, 90, 255, 100, 110, 120, 255, 88, 88, 88, 88, // row 1 + padding
        ];
        assert_eq!(
            bgra_to_rgb(&data, 2, 2, 12),
            Some(vec![30, 20, 10, 60, 50, 40, 90, 80, 70, 120, 110, 100])
        );
    }

    #[test]
    fn frame_in_flight_guard_clears_on_drop_and_unwind_unless_disarmed() {
        let flag = AtomicBool::new(false);
        {
            let guard = FrameInFlightGuard::try_acquire(&flag).expect("should acquire");
            assert!(flag.load(Ordering::Acquire));
            assert!(FrameInFlightGuard::try_acquire(&flag).is_none());
            drop(guard);
        }
        assert!(!flag.load(Ordering::Acquire));

        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = FrameInFlightGuard::try_acquire(&flag).expect("should acquire");
            panic!("simulated encode panic");
        }));
        assert!(unwind.is_err());
        assert!(!flag.load(Ordering::Acquire));

        {
            let mut guard = FrameInFlightGuard::try_acquire(&flag).expect("should acquire");
            guard.disarm();
        }
        assert!(flag.load(Ordering::Acquire));
    }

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

    #[test]
    fn self_exclusion_prefers_matching_application_without_scanning_windows() {
        let result = resolve_self_exclusion(
            [(100, "other"), (4242, "self"), (4242, "self-dup")],
            || -> Vec<(u32, Option<i32>)> {
                panic!("windows() should not be queried when matching application exists")
            },
            4242,
            |app| app.0,
            |win| win.1,
        );
        assert_eq!(
            result,
            SelfExclusion::Applications(vec![(4242, "self"), (4242, "self-dup")])
        );
    }

    #[test]
    fn self_exclusion_falls_back_to_matching_windows_when_app_is_missing() {
        let result = resolve_self_exclusion(
            [(100, "other"), (200, "another")],
            || vec![(1, Some(100)), (2, Some(4242)), (3, None), (4, Some(4242))],
            4242,
            |app| app.0,
            |win| win.1,
        );
        assert_eq!(
            result,
            SelfExclusion::Windows(vec![(2, Some(4242)), (4, Some(4242))])
        );
    }

    #[test]
    fn self_exclusion_returns_none_when_unmatched_or_pid_overflows() {
        let unmatched = resolve_self_exclusion(
            [(100, "other")],
            || vec![(1, Some(100)), (2, None)],
            4242,
            |app| app.0,
            |win| win.1,
        );
        assert_eq!(unmatched, SelfExclusion::None);

        let overflow = resolve_self_exclusion(
            [(100, "other")],
            || -> Vec<(u32, Option<i32>)> {
                panic!("windows() should not be queried when PID overflows i32")
            },
            u32::MAX,
            |app| app.0,
            |win| win.1,
        );
        assert_eq!(overflow, SelfExclusion::None);
    }

    #[test]
    fn display_selection_prefers_center_and_falls_back_to_largest_overlap() {
        let displays = [(0.0, 0.0, 1800.0, 1169.0), (1800.0, 0.0, 1920.0, 1080.0)];

        // Center on secondary display even though top-left edge starts on primary.
        assert_eq!(
            select_display_index(&displays, 1750.0, 100.0, 400.0, 300.0),
            Some(1)
        );
        // Top-left slightly above primary display top edge; center is still on primary.
        assert_eq!(
            select_display_index(&displays, 200.0, -20.0, 400.0, 300.0),
            Some(0)
        );
        // Center off-screen above displays, but bottom overlaps secondary display most.
        assert_eq!(
            select_display_index(&displays, 1750.0, -250.0, 400.0, 300.0),
            Some(1)
        );
        // Completely off all displays.
        assert_eq!(
            select_display_index(&displays, 5000.0, 5000.0, 400.0, 300.0),
            None
        );
    }
}

use crate::diag;
use objc2::runtime::AnyClass;
use objc2::{available, sel, MainThreadMarker};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView};
use objc2_av_foundation::{
    AVLayerVideoGravityResizeAspect, AVQueuedSampleBufferRendering,
    AVQueuedSampleBufferRenderingStatus, AVSampleBufferDisplayLayer, AVSampleBufferVideoRenderer,
};
use objc2_core_graphics::CGColor;
use objc2_core_media::CMSampleBuffer as CoreMediaSampleBuffer;
use objc2_quartz_core::{CAAutoresizingMask, CACurrentMediaTime};
use screencapturekit::cm::{CMSampleBufferExt, CMSampleBufferSCExt, SCFrameStatus};
use screencapturekit::prelude::{CMSampleBuffer, CMTime, PixelFormat};
use std::cell::RefCell;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tauri::{AppHandle, Manager};

/// The only capture-thread access to native rendering state.
///
/// The raw pointer is kept alive by the main-thread `NativeMirror` owner. Every
/// dereference is serialized by this mutex and guarded by `accepting`; teardown
/// clears that flag before stopping SCK, flushes while holding the same mutex,
/// and only then drops the retaining owner. No NSView or CALayer pointer is
/// stored here.
pub struct RendererAccess {
    renderer: NonNull<AVSampleBufferVideoRenderer>,
    accepting: bool,
    /// Watchdog state: if no frame reaches the renderer shortly after the
    /// stream starts, the native path is silently black and must fall back
    /// to JPEG instead of dropping frames forever.
    started_at: std::time::Instant,
    last_heartbeat: std::time::Instant,
    first_callback_logged: bool,
    frames_enqueued: u64,
    frames_seen: u64,
    retime_failures: u32,
    dropped_status: u64,
    dropped_idle: u64,
    dropped_invalid: u64,
    dropped_not_ready: u64,
    dropped_renderer_busy: u64,
    flushed_for_resume: u64,
}

// SAFETY: Apple specifically documents `AVSampleBufferDisplayLayer`'s
// `sampleBufferRenderer` as safe for enqueueing sample buffers from a
// background thread (unlike the display layer itself). This wrapper contains
// no main-thread UI object. The retaining owner remains alive until teardown
// has excluded callbacks with `accepting = false`, stopped SCK, and flushed
// under this same mutex. This Send impl does not assert that the view or layer
// is thread-safe.
unsafe impl Send for RendererAccess {}

struct NativeMirror {
    generation: u64,
    host: RetainedHost,
    access: Arc<Mutex<RendererAccess>>,
    // These retained objects own the native backing layer and the renderer
    // referenced by `access`. They never leave the main thread.
    _layer: RetainedLayer,
    _renderer: RetainedRenderer,
}

// Aliases keep the ownership-only fields above explicit without exposing any
// native object in the Sendable capture state.
type RetainedHost = objc2::rc::Retained<NSView>;
type RetainedLayer = objc2::rc::Retained<AVSampleBufferDisplayLayer>;
type RetainedRenderer = objc2::rc::Retained<AVSampleBufferVideoRenderer>;

thread_local! {
    /// Main-thread-only native UI ownership. Capture threads receive only a
    /// clone of the narrowly synchronized `RendererAccess` inside this value.
    static NATIVE_MIRROR: RefCell<Option<NativeMirror>> = const { RefCell::new(None) };
}

fn lock_renderer(access: &Mutex<RendererAccess>) -> MutexGuard<'_, RendererAccess> {
    // A panic in one callback must not make teardown skip its safety checks.
    access.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn is_supported() -> bool {
    available!(macos = 14.0)
}

pub fn disable_renderer(access: &Arc<Mutex<RendererAccess>>) {
    lock_renderer(access).accepting = false;
}

/// Attach a layer-hosting sibling above Wry's WKWebView.
///
/// Objective-C exceptions are not generally recoverable; the explicit class,
/// selector, handle, and post-attachment invariant checks below are safeguards,
/// not an exception-handling mechanism. Any Rust-detectable partial setup is
/// flushed and detached before this returns an error.
pub fn attach(
    app: &AppHandle,
    mtm: MainThreadMarker,
    generation: u64,
) -> Result<Arc<Mutex<RendererAccess>>, String> {
    if !available!(macos = 14.0) {
        return Err("native mirror requires macOS 14.0 or later".to_string());
    }
    if NATIVE_MIRROR.with(|slot| slot.borrow().is_some()) {
        return Err("a native mirror host is already attached".to_string());
    }

    let layer_class = AnyClass::get(c"AVSampleBufferDisplayLayer")
        .ok_or("AVSampleBufferDisplayLayer is unavailable")?;
    for selector in [
        sel!(sampleBufferRenderer),
        sel!(setVideoGravity:),
        sel!(setPreventsCapture:),
    ] {
        if !layer_class.responds_to(selector) {
            return Err(format!(
                "AVSampleBufferDisplayLayer does not respond to {selector}"
            ));
        }
    }
    let renderer_class = AnyClass::get(c"AVSampleBufferVideoRenderer")
        .ok_or("AVSampleBufferVideoRenderer is unavailable")?;
    for selector in [
        sel!(status),
        sel!(error),
        sel!(requiresFlushToResumeDecoding),
        sel!(isReadyForMoreMediaData),
        sel!(enqueueSampleBuffer:),
        sel!(flush),
    ] {
        if !renderer_class.responds_to(selector) {
            return Err(format!(
                "AVSampleBufferVideoRenderer does not respond to {selector}"
            ));
        }
    }

    let mirror = app
        .get_webview_window("mirror")
        .ok_or("the mirror window is unavailable")?;
    let parent_pointer = mirror
        .ns_view()
        .map_err(|error| format!("could not access the mirror NSView: {error}"))?;
    if parent_pointer.is_null() {
        return Err("the mirror NSView is null".to_string());
    }
    // SAFETY: Tauri/Wry returns its live WryWebViewParent as an NSView pointer.
    // The window is owned by the running app, and this function executes on its
    // main thread. We only borrow the pointer for this attachment operation; we
    // deliberately do not create an owning Retained from this borrowed pointer.
    let parent: &NSView = unsafe { &*parent_pointer.cast::<NSView>() };

    // SAFETY: The OS gate and class/selector checks above establish that this
    // API is available. Layer creation and configuration are performed on the
    // main thread as part of AppKit view ownership.
    let layer = unsafe { AVSampleBufferDisplayLayer::layer() };
    // SAFETY: Same availability and main-thread invariants as layer creation.
    // Apple documents this renderer, rather than the layer's own protocol
    // methods, as the background-enqueue entry point.
    let renderer = unsafe { layer.sampleBufferRenderer() };
    let renderer_pointer = NonNull::new(objc2::rc::Retained::as_ptr(&renderer).cast_mut())
        .ok_or("AVSampleBufferDisplayLayer returned a null renderer")?;
    let now_instant = std::time::Instant::now();
    let access = Arc::new(Mutex::new(RendererAccess {
        renderer: renderer_pointer,
        accepting: true,
        started_at: now_instant,
        last_heartbeat: now_instant,
        first_callback_logged: false,
        frames_enqueued: 0,
        frames_seen: 0,
        retime_failures: 0,
        dropped_status: 0,
        dropped_idle: 0,
        dropped_invalid: 0,
        dropped_not_ready: 0,
        dropped_renderer_busy: 0,
        flushed_for_resume: 0,
    }));

    // SAFETY: This weak-linked NSString constant is read only after the macOS
    // 14 availability gate; a missing symbol is represented by None.
    let gravity = unsafe { AVLayerVideoGravityResizeAspect }
        .ok_or("AVLayerVideoGravityResizeAspect is unavailable")?;
    // SAFETY: The selector was checked above and the layer is configured on
    // the main thread before any capture callback can access its renderer.
    unsafe {
        layer.setVideoGravity(gravity);
        layer.setPreventsCapture(false);
    }
    layer.setOpaque(true);
    let black = CGColor::new_generic_rgb(0.0, 0.0, 0.0, 1.0);
    layer.setBackgroundColor(Some(&black));

    // Use the parent's own NSRect throughout, avoiding a CGRect/NSRect
    // conversion. The host is a sibling of WKWebView inside Wry's parent, not
    // a replacement contentView or a modification of WebKit's view hierarchy.
    let parent_bounds = parent.bounds();
    let host = NSView::initWithFrame(mtm.alloc(), parent_bounds);
    host.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    // Layer-hosting view contract: assign the custom backing layer before
    // enabling wantsLayer.
    host.setLayer(Some(&layer));
    host.setWantsLayer(true);
    layer.setFrame(parent_bounds);
    // The NSView autoresizes, but a custom backing layer needs its own mask
    // or it can keep the attach-time (possibly stale/zero) frame on resize.
    layer.setAutoresizingMask(
        CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
    );
    let host_bounds = host.bounds();
    let layer_frame = layer.frame();
    diag::log(
        "INFO",
        "native_mirror",
        format!(
            "attach gen={generation} parent_bounds=({:.0},{:.0} {:.0}x{:.0}) \
             host_bounds=({:.0},{:.0} {:.0}x{:.0}) layer_frame=({:.0},{:.0} {:.0}x{:.0})",
            parent_bounds.origin.x,
            parent_bounds.origin.y,
            parent_bounds.size.width,
            parent_bounds.size.height,
            host_bounds.origin.x,
            host_bounds.origin.y,
            host_bounds.size.width,
            host_bounds.size.height,
            layer_frame.origin.x,
            layer_frame.origin.y,
            layer_frame.size.width,
            layer_frame.size.height,
        ),
    );

    let backing_layer = host.layer();
    if backing_layer.as_ref().is_none_or(|attached| {
        !std::ptr::eq(
            objc2::rc::Retained::as_ptr(attached).cast::<std::ffi::c_void>(),
            objc2::rc::Retained::as_ptr(&layer).cast::<std::ffi::c_void>(),
        )
    }) {
        discard_partial_renderer(&access);
        return Err("the native mirror host did not retain its backing layer".to_string());
    }

    // addSubview places the opaque host above the existing WKWebView sibling.
    // Leaving the canvas underneath makes native detachment reveal JPEG mode.
    parent.addSubview(&host);
    // SAFETY: `host` is a live NSView on the main thread. `superview` returns a
    // borrowed AppKit relation which objc2 retains for this short invariant
    // check; no borrowed pointer escapes the operation.
    let actual_parent = unsafe { host.superview() };
    if actual_parent.as_ref().is_none_or(|actual| {
        !std::ptr::eq(
            objc2::rc::Retained::as_ptr(actual).cast::<std::ffi::c_void>(),
            (parent as *const NSView).cast::<std::ffi::c_void>(),
        )
    }) {
        host.removeFromSuperview();
        discard_partial_renderer(&access);
        return Err("the native mirror host could not join the mirror view".to_string());
    }

    let retained_access = Arc::clone(&access);
    NATIVE_MIRROR.with(|slot| {
        *slot.borrow_mut() = Some(NativeMirror {
            generation,
            host,
            access,
            _layer: layer,
            _renderer: renderer,
        });
    });
    Ok(retained_access)
}

/// Flush and detach only the native UI belonging to `generation`.
///
/// Called on the main thread after renderer access has been disabled and SCK
/// has stopped. Taking the thread-local owner first keeps all native objects
/// alive through the mutex-protected flush; removing the host then reveals the
/// untouched JPEG canvas underneath.
pub fn flush_and_detach(mtm: MainThreadMarker, generation: u64) {
    let _ = mtm;
    if !available!(macos = 14.0) {
        return;
    }
    let native = NATIVE_MIRROR.with(|slot| {
        if slot
            .borrow()
            .as_ref()
            .is_some_and(|native| native.generation == generation)
        {
            slot.borrow_mut().take()
        } else {
            None
        }
    });
    if let Some(native) = native {
        {
            let access = lock_renderer(&native.access);
            diag::log(
                "INFO",
                "native_mirror",
                format!(
                    "flush_and_detach gen={} seen={} enqueued={} drops(status={} idle={} invalid={} not_ready={} busy={}) flushes={}",
                    native.generation,
                    access.frames_seen,
                    access.frames_enqueued,
                    access.dropped_status,
                    access.dropped_idle,
                    access.dropped_invalid,
                    access.dropped_not_ready,
                    access.dropped_renderer_busy,
                    access.flushed_for_resume,
                ),
            );
        }
        discard_partial_renderer(&native.access);
        native.host.removeFromSuperview();
        // `native` drops here on the main thread, after the renderer can no
        // longer be used by a callback and after its final flush.
    }
}

/// Flush a not-yet-published or being-torn-down renderer while its Retained
/// owner is still alive. All renderer operations use the same mutex as enqueue.
fn discard_partial_renderer(access: &Arc<Mutex<RendererAccess>>) {
    let mut access = lock_renderer(access);
    access.accepting = false;
    // SAFETY: The main-thread NativeMirror/local attachment owner still retains
    // the renderer. The mutex excludes enqueueing, and accepting is false for
    // any callback that acquires it later. `flush` is part of the same renderer
    // API that Apple permits to be used with background enqueueing.
    unsafe { access.renderer.as_ref().flush() };
}

/// How long the native path may go without enqueueing a single frame before
/// it is treated as permanently black and restarted on the JPEG path.
pub(crate) const FIRST_FRAME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Anchor the first-frame watchdog clock at actual stream start (called just
/// before `start_capture`), not at renderer attach time.
pub fn note_stream_started(access: &Arc<Mutex<RendererAccess>>) {
    let mut access = lock_renderer(access);
    let now = std::time::Instant::now();
    access.started_at = now;
    access.last_heartbeat = now;
    access.first_callback_logged = false;
    access.frames_enqueued = 0;
    access.frames_seen = 0;
    access.retime_failures = 0;
    access.dropped_status = 0;
    access.dropped_idle = 0;
    access.dropped_invalid = 0;
    access.dropped_not_ready = 0;
    access.dropped_renderer_busy = 0;
    access.flushed_for_resume = 0;
}

/// True when the session is still accepting frames but none has been
/// enqueued within the timeout—used by both the in-callback check and the
/// timer-based watchdog (which also covers a stream that delivers nothing).
pub fn watchdog_expired(access: &Arc<Mutex<RendererAccess>>) -> bool {
    let access = lock_renderer(access);
    access.accepting
        && access.frames_enqueued == 0
        && access.started_at.elapsed() > FIRST_FRAME_TIMEOUT
}

fn enqueued_count(access: &Arc<Mutex<RendererAccess>>) -> u64 {
    lock_renderer(access).frames_enqueued
}

fn record_drop(access: &Arc<Mutex<RendererAccess>>, counter: impl FnOnce(&mut RendererAccess)) {
    let mut guard = lock_renderer(access);
    guard.frames_seen += 1;
    counter(&mut guard);
}

/// Returns true when retime failures are persistent enough to be fatal.
fn record_retime_failure(access: &Arc<Mutex<RendererAccess>>) -> bool {
    let mut access = lock_renderer(access);
    access.retime_failures += 1;
    access.retime_failures >= 5
}

fn should_drop_imageless_sample(frame_status: Option<SCFrameStatus>) -> bool {
    matches!(
        frame_status,
        None | Some(
            SCFrameStatus::Idle
                | SCFrameStatus::Blank
                | SCFrameStatus::Suspended
                | SCFrameStatus::Stopped
        )
    )
}

/// Enqueue the original SCK sample's IOSurface pixels. The one deliberate
/// rewrite is timing: ScreenCaptureKit presentation timestamps are not on the
/// host/CACurrentMediaTime clock AVFoundation presents against, so each sample
/// is retimed to "now" before enqueueing. `Ok(())` includes intentional drops
/// for blank/suspended/invalid/backpressured frames. `Err` requests a fresh
/// JPEG session because the native path cannot safely render this session.
pub fn enqueue_sample(
    access: &Arc<Mutex<RendererAccess>>,
    sample: &CMSampleBuffer,
) -> Result<(), String> {
    if !available!(macos = 14.0) {
        return Err("native renderer became unavailable on this OS".to_string());
    }

    let frame_status = sample.frame_status();
    let is_valid = sample.is_valid();
    let data_ready_initial = sample.data_is_ready();
    let should_log_first = {
        let mut guard = lock_renderer(access);
        if !guard.first_callback_logged {
            guard.first_callback_logged = true;
            true
        } else {
            false
        }
    };
    if should_log_first {
        let img = sample.image_buffer();
        let (has_img, fmt, iosurf) = match &img {
            Some(pb) => (
                true,
                format!("{}", PixelFormat::from(pb.pixel_format())),
                pb.is_backed_by_io_surface(),
            ),
            None => (false, "none".to_string(), false),
        };
        let orig_pts = sample.presentation_timestamp();
        let host_now = host_media_time();
        diag::log(
            "INFO",
            "native_mirror",
            format!(
                "first callback: status={frame_status:?} valid={is_valid} data_ready={data_ready_initial} \
                 has_img={has_img} fmt={fmt} iosurface={iosurf} \
                 orig_pts={}/{} host_now={}/{}",
                orig_pts.value,
                orig_pts.timescale,
                host_now.value,
                host_now.timescale,
            ),
        );
    }

    // Validation runs before the renderer lock: make_data_ready can block on
    // the producer, and holding the lock across it would stall teardown.
    // Blank/suspended/stopped samples carry no new pixels. Idle samples are
    // only useful before the first frame (they may still carry the initial
    // image); after a frame has been enqueued they have nothing new to show.
    match frame_status {
        Some(SCFrameStatus::Blank | SCFrameStatus::Suspended | SCFrameStatus::Stopped) => {
            record_drop(access, |g| g.dropped_status += 1);
            return Ok(());
        }
        Some(SCFrameStatus::Idle) if enqueued_count(access) > 0 => {
            record_drop(access, |g| g.dropped_idle += 1);
            return Ok(());
        }
        _ => {}
    }
    if !is_valid {
        record_drop(access, |g| g.dropped_invalid += 1);
        return Ok(());
    }
    if !data_ready_initial {
        // SCK sometimes delivers a buffer before its data is marked ready;
        // asking for readiness here is cheaper than losing the first frame.
        let _ = sample.make_data_ready();
        if !sample.data_is_ready() {
            record_drop(access, |g| g.dropped_not_ready += 1);
            return Ok(());
        }
    }

    let Some(pixel_buffer) = sample.image_buffer() else {
        // screencapturekit 8.0.1 returns `None` for frame_status() on macOS 26
        // even for normal Idle/Blank/Suspended callbacks without pixels. Only
        // genuinely active status values missing an image buffer are fatal;
        // silent/black streams remain covered by FIRST_FRAME_TIMEOUT + timer.
        if should_drop_imageless_sample(frame_status) {
            record_drop(access, |g| g.dropped_idle += 1);
            return Ok(());
        }
        diag::log(
            "WARN",
            "native_mirror",
            format!("content-bearing sample has no image buffer (status={frame_status:?})"),
        );
        return Err("content-bearing sample has no image buffer".to_string());
    };
    let actual_format = PixelFormat::from(pixel_buffer.pixel_format());
    if actual_format != PixelFormat::BGRA {
        diag::log(
            "WARN",
            "native_mirror",
            format!("unexpected pixel format {actual_format}"),
        );
        return Err(format!(
            "native renderer requires BGRA, received {actual_format}"
        ));
    }
    if !pixel_buffer.is_backed_by_io_surface() {
        diag::log(
            "WARN",
            "native_mirror",
            "image buffer is not backed by IOSurface",
        );
        return Err("native renderer requires an IOSurface-backed image buffer".to_string());
    }
    let pb_width = pixel_buffer.width();
    let pb_height = pixel_buffer.height();

    // Retime to the host media clock. Without this the renderer interprets
    // SCK's timestamps against CACurrentMediaTime and can queue every frame
    // in the far past/future, leaving the layer permanently black.
    let now = host_media_time();
    if !usable_output_presentation_timestamp(&now) {
        return Err("could not build a usable host presentation timestamp".to_string());
    }
    if let Err(status) = sample.set_output_presentation_timestamp(now) {
        diag::log(
            "WARN",
            "native_mirror",
            format!("set_output_presentation_timestamp failed: OSStatus {status}"),
        );
        // A single retime failure drops one frame; only persistent failures
        // are session-fatal.
        if record_retime_failure(access) {
            return Err(format!(
                "failed to retime sample for native renderer repeatedly: OSStatus {status}"
            ));
        }
        return Ok(());
    }
    mark_display_immediately(sample);

    let mut access = lock_renderer(access);
    if !access.accepting {
        return Ok(());
    }
    access.frames_seen += 1;
    access.retime_failures = 0;
    // In-callback watchdog, evaluated only for candidate frames that passed
    // validation. (The timer-based watchdog in capture.rs covers the case
    // where no callbacks arrive at all.)
    if access.frames_enqueued == 0 && access.started_at.elapsed() > FIRST_FRAME_TIMEOUT {
        let msg = format!(
            "native renderer received no presentable frame within {FIRST_FRAME_TIMEOUT:?} \
             (seen={}, status={frame_status:?})",
            access.frames_seen,
        );
        diag::log("WARN", "native_mirror", &msg);
        return Err(msg);
    }
    // SAFETY: The main-thread owner keeps this renderer retained until it has
    // cleared accepting, stopped SCK, and acquired this mutex for its flush.
    // Holding the mutex and observing accepting therefore guarantees a live
    // renderer for every call below. No view or layer is dereferenced here.
    let renderer = unsafe { access.renderer.as_ref() };

    // SAFETY: Same renderer lifetime and background-renderer invariants.
    // Check this first: the documented trigger sets requiresFlush together
    // with Failed status, and the remedy is flush-and-continue, not teardown.
    if unsafe { renderer.requiresFlushToResumeDecoding() } {
        // SAFETY: Same invariants as enqueue below.
        unsafe { renderer.flush() };
        access.flushed_for_resume += 1;
        diag::log(
            "WARN",
            "native_mirror",
            format!(
                "renderer required flush to resume decoding (count={})",
                access.flushed_for_resume
            ),
        );
        return Ok(());
    }
    // SAFETY: `renderer` is live and exclusively accessed through this mutex;
    // Apple permits this renderer API on the SCK background output queue.
    let status = unsafe { renderer.status() };
    if status == AVQueuedSampleBufferRenderingStatus::Failed {
        // SAFETY: Same renderer lifetime and threading invariants as `status`.
        // Copy the diagnostic into a Rust String before releasing the lock or
        // scheduling fallback; no NSError object crosses to the main thread.
        let diagnostic = unsafe { renderer.error() }
            .map(|error| error.localizedDescription().to_string())
            .unwrap_or_else(|| "unknown renderer error".to_string());
        access.accepting = false;
        diag::log(
            "ERROR",
            "native_mirror",
            format!("AVSampleBufferVideoRenderer Failed: {diagnostic}"),
        );
        return Err(format!("AVSampleBufferVideoRenderer failed: {diagnostic}"));
    }
    if status != AVQueuedSampleBufferRenderingStatus::Unknown
        && status != AVQueuedSampleBufferRenderingStatus::Rendering
    {
        access.accepting = false;
        diag::log(
            "ERROR",
            "native_mirror",
            format!("AVSampleBufferVideoRenderer unexpected status {}", status.0),
        );
        return Err(format!(
            "AVSampleBufferVideoRenderer has unexpected status {}",
            status.0
        ));
    }
    // SAFETY: Same renderer lifetime and background-renderer invariants.
    if !unsafe { renderer.isReadyForMoreMediaData() } {
        // Live preview policy: drop this frame rather than retaining a pending
        // sample or allowing AVFoundation's queue to add latency.
        access.dropped_renderer_busy += 1;
        return Ok(());
    }

    let sample_pointer = sample.as_ptr().cast::<CoreMediaSampleBuffer>();
    if sample_pointer.is_null() {
        return Err("sample buffer pointer is null".to_string());
    }
    // SAFETY: ScreenCaptureKit's owned CMSampleBuffer wraps a non-null valid
    // CMSampleBufferRef (checked above). The owned SCK value remains alive for
    // this synchronous call, so temporarily borrowing the +0 pointer as objc2's
    // zero-sized CF wrapper is valid. We do not construct an owning retained
    // wrapper; the renderer retains whatever it needs and receives the original
    // timestamps.
    let core_media_sample = unsafe { &*sample_pointer };
    // SAFETY: The renderer is live and mutex-protected as described above, and
    // Apple explicitly supports background enqueueing through this object.
    unsafe { renderer.enqueueSampleBuffer(core_media_sample) };
    access.frames_enqueued += 1;
    let post_status = unsafe { renderer.status() };
    if access.frames_enqueued == 1 {
        diag::log(
            "INFO",
            "native_mirror",
            format!(
                "first frame enqueued after {}ms: pb={}x{} renderer_status={}",
                access.started_at.elapsed().as_millis(),
                pb_width,
                pb_height,
                post_status.0,
            ),
        );
    } else if access.last_heartbeat.elapsed() >= std::time::Duration::from_secs(5) {
        access.last_heartbeat = std::time::Instant::now();
        diag::log(
            "INFO",
            "native_mirror",
            format!(
                "heartbeat seen={} enqueued={} pb={}x{} status={} \
                 drops(status={} idle={} invalid={} not_ready={} busy={}) flushes={}",
                access.frames_seen,
                access.frames_enqueued,
                pb_width,
                pb_height,
                post_status.0,
                access.dropped_status,
                access.dropped_idle,
                access.dropped_invalid,
                access.dropped_not_ready,
                access.dropped_renderer_busy,
                access.flushed_for_resume,
            ),
        );
    }
    Ok(())
}

/// Mark the sample for immediate display. For a live preview this is the
/// right presentation policy: the newest frame replaces queued ones
/// regardless of timestamps, and replaced sample buffers (and their
/// IOSurfaces) are released promptly instead of being held by the renderer
/// queue—holding them can starve ScreenCaptureKit's surface pool and stall
/// the stream after a few frames. Per CoreMedia docs this attachment must be
/// set via the sample attachments array + CFDictionarySetValue.
unsafe fn first_cfarray_value(array: *const std::ffi::c_void) -> Option<*mut std::ffi::c_void> {
    extern "C" {
        fn CFArrayGetCount(array: *const std::ffi::c_void) -> isize;
        fn CFArrayGetValueAtIndex(
            array: *const std::ffi::c_void,
            idx: isize,
        ) -> *const std::ffi::c_void;
    }
    if array.is_null() || CFArrayGetCount(array) <= 0 {
        return None;
    }
    let value = CFArrayGetValueAtIndex(array, 0).cast_mut();
    (!value.is_null()).then_some(value)
}

fn mark_display_immediately(sample: &CMSampleBuffer) {
    unsafe {
        extern "C" {
            fn CMSampleBufferGetSampleAttachmentsArray(
                sbuf: *const std::ffi::c_void,
                create_if_necessary: bool,
            ) -> *const std::ffi::c_void;
            fn CFDictionarySetValue(
                dict: *mut std::ffi::c_void,
                key: *const std::ffi::c_void,
                value: *const std::ffi::c_void,
            );
            static kCMSampleAttachmentKey_DisplayImmediately: *const std::ffi::c_void;
            static kCFBooleanTrue: *const std::ffi::c_void;
        }
        let sbuf = sample.as_ptr().cast::<std::ffi::c_void>();
        if sbuf.is_null() {
            return;
        }
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sbuf, true);
        let Some(dict) = first_cfarray_value(attachments) else {
            return;
        };
        CFDictionarySetValue(
            dict,
            kCMSampleAttachmentKey_DisplayImmediately,
            kCFBooleanTrue,
        );
    }
}

fn usable_output_presentation_timestamp(time: &CMTime) -> bool {
    // Check CoreMedia's actual flag bits directly instead of apple-cf's
    // `is_indefinite()`: it tests bit 0x2, which is HasBeenRounded, so it
    // rejects ordinary rounded timestamps. Implied-value flags are
    // PositiveInfinity (0x4), NegativeInfinity (0x8), and Indefinite (0x10).
    time.flags & 0x1 != 0 && time.flags & 0x1c == 0 && time.timescale > 0
}

/// Current host media time—the clock `AVSampleBufferVideoRenderer` presents
/// against when no custom control timebase is installed.
fn host_media_time() -> CMTime {
    // Microsecond timescale is far more precision than frame timing needs.
    CMTime::from_seconds(CACurrentMediaTime(), 1_000_000)
}

/// Re-assert the display layer's frame from its host view's bounds. Called
/// after the mirror window is shown/resized so a custom backing layer cannot
/// keep an attach-time frame.
pub fn sync_layer_frame(mtm: MainThreadMarker, generation: u64) {
    let _ = mtm;
    if MainThreadMarker::new().is_none() || !available!(macos = 14.0) {
        return;
    }
    // Clone the retained handles and drop the thread-local borrow before any
    // AppKit calls, so a reentrant layout callback cannot panic on RefCell.
    let handles = NATIVE_MIRROR.with(|slot| {
        let slot = slot.borrow();
        slot.as_ref().and_then(|native| {
            (native.generation == generation)
                .then(|| (native.host.clone(), native._layer.clone()))
        })
    });
    if let Some((host, layer)) = handles {
        let bounds = host.bounds();
        layer.setFrame(bounds);
        let layer_frame = layer.frame();
        diag::log(
            "INFO",
            "native_mirror",
            format!(
                "sync_layer_frame gen={generation} host_bounds=({:.0},{:.0} {:.0}x{:.0}) \
                 layer_frame=({:.0},{:.0} {:.0}x{:.0})",
                bounds.origin.x,
                bounds.origin.y,
                bounds.size.width,
                bounds.size.height,
                layer_frame.origin.x,
                layer_frame.origin.y,
                layer_frame.size.width,
                layer_frame.size.height,
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        first_cfarray_value, host_media_time, should_drop_imageless_sample,
        usable_output_presentation_timestamp,
    };
    use screencapturekit::cm::SCFrameStatus;
    use screencapturekit::prelude::CMTime;

    #[test]
    fn first_cfarray_value_handles_null_and_empty_arrays() {
        unsafe {
            assert_eq!(first_cfarray_value(std::ptr::null()), None);

            extern "C" {
                fn CFArrayCreate(
                    allocator: *const std::ffi::c_void,
                    values: *const *const std::ffi::c_void,
                    num_values: isize,
                    call_backs: *const std::ffi::c_void,
                ) -> *const std::ffi::c_void;
                fn CFRelease(cf: *const std::ffi::c_void);
            }
            let empty = CFArrayCreate(std::ptr::null(), std::ptr::null(), 0, std::ptr::null());
            assert!(!empty.is_null());
            assert_eq!(first_cfarray_value(empty), None);
            CFRelease(empty);
        }
    }

    #[test]
    fn imageless_samples_drop_benign_and_unknown_statuses_only() {
        assert!(should_drop_imageless_sample(None));
        assert!(should_drop_imageless_sample(Some(SCFrameStatus::Idle)));
        assert!(should_drop_imageless_sample(Some(SCFrameStatus::Blank)));
        assert!(should_drop_imageless_sample(Some(SCFrameStatus::Suspended)));
        assert!(should_drop_imageless_sample(Some(SCFrameStatus::Stopped)));
        assert!(!should_drop_imageless_sample(Some(SCFrameStatus::Started)));
        assert!(!should_drop_imageless_sample(Some(SCFrameStatus::Complete)));
    }

    #[test]
    fn output_timestamp_must_be_finite_valid_and_have_a_timescale() {
        assert!(usable_output_presentation_timestamp(&CMTime::new(15, 15)));
        assert!(!usable_output_presentation_timestamp(&CMTime::INVALID));
        // Real CoreMedia indefinite: Valid | Indefinite (0x1 | 0x10). (apple-cf's
        // `CMTime::indefinite()` sets bit 0x2 instead—see the validator comment.)
        assert!(!usable_output_presentation_timestamp(&CMTime {
            value: 0,
            timescale: 1,
            flags: 0x11,
            epoch: 0,
        }));
        assert!(!usable_output_presentation_timestamp(
            &CMTime::positive_infinity()
        ));
        assert!(!usable_output_presentation_timestamp(
            &CMTime::negative_infinity()
        ));
        assert!(!usable_output_presentation_timestamp(&CMTime::new(15, 0)));
    }

    #[test]
    fn host_media_time_is_usable() {
        let time = host_media_time();
        assert!(
            usable_output_presentation_timestamp(&time),
            "host media time not usable: {time:?} valid={} indefinite={} pos_inf={} neg_inf={}",
            time.is_valid(),
            time.is_indefinite(),
            time.is_positive_infinity(),
            time.is_negative_infinity(),
        );
    }
}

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
    frames_enqueued: u64,
    frames_seen: u64,
    retime_failures: u32,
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
    let access = Arc::new(Mutex::new(RendererAccess {
        renderer: renderer_pointer,
        accepting: true,
        started_at: std::time::Instant::now(),
        frames_enqueued: 0,
        frames_seen: 0,
        retime_failures: 0,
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
    let host = NSView::initWithFrame(mtm.alloc(), parent.bounds());
    host.setAutoresizingMask(
        NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    host.setWantsLayer(true);
    host.setLayer(Some(&layer));
    layer.setFrame(parent.bounds());
    // The NSView autoresizes, but a custom backing layer needs its own mask
    // or it can keep the attach-time (possibly stale/zero) frame on resize.
    layer.setAutoresizingMask(
        CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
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
    access.started_at = std::time::Instant::now();
    access.frames_enqueued = 0;
    access.frames_seen = 0;
    access.retime_failures = 0;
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

/// Returns true when retime failures are persistent enough to be fatal.
fn record_retime_failure(access: &Arc<Mutex<RendererAccess>>) -> bool {
    let mut access = lock_renderer(access);
    access.retime_failures += 1;
    access.retime_failures >= 5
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

    // Validation runs before the renderer lock: make_data_ready can block on
    // the producer, and holding the lock across it would stall teardown.
    // Blank/suspended/stopped samples carry no new pixels. Idle samples are
    // only useful before the first frame (they may still carry the initial
    // image); after a frame has been enqueued they have nothing new to show.
    match sample.frame_status() {
        Some(SCFrameStatus::Blank | SCFrameStatus::Suspended | SCFrameStatus::Stopped) => {
            return Ok(());
        }
        Some(SCFrameStatus::Idle) if enqueued_count(access) > 0 => return Ok(()),
        _ => {}
    }
    if !sample.is_valid() {
        return Ok(());
    }
    if !sample.data_is_ready() {
        // SCK sometimes delivers a buffer before its data is marked ready;
        // asking for readiness here is cheaper than losing the first frame.
        let _ = sample.make_data_ready();
        if !sample.data_is_ready() {
            return Ok(());
        }
    }

    let Some(pixel_buffer) = sample.image_buffer() else {
        // Only idle samples may legitimately lack pixels. Any other status
        // arriving without an image buffer means the stream changed under us;
        // fall back rather than freezing on the last frame.
        if matches!(sample.frame_status(), Some(SCFrameStatus::Idle)) {
            return Ok(());
        }
        return Err("content-bearing sample has no image buffer".to_string());
    };
    let actual_format = PixelFormat::from(pixel_buffer.pixel_format());
    if actual_format != PixelFormat::BGRA {
        return Err(format!(
            "native renderer requires BGRA, received {actual_format}"
        ));
    }
    if !pixel_buffer.is_backed_by_io_surface() {
        return Err("native renderer requires an IOSurface-backed image buffer".to_string());
    }

    // Retime to the host media clock. Without this the renderer interprets
    // SCK's timestamps against CACurrentMediaTime and can queue every frame
    // in the far past/future, leaving the layer permanently black.
    let now = host_media_time();
    if !usable_output_presentation_timestamp(&now) {
        return Err("could not build a usable host presentation timestamp".to_string());
    }
    if let Err(status) = sample.set_output_presentation_timestamp(now) {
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
        return Err(format!(
            "native renderer received no presentable frame within {FIRST_FRAME_TIMEOUT:?} \
             (seen={}, status={:?})",
            access.frames_seen,
            sample.frame_status(),
        ));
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
        return Err(format!("AVSampleBufferVideoRenderer failed: {diagnostic}"));
    }
    if status != AVQueuedSampleBufferRenderingStatus::Unknown
        && status != AVQueuedSampleBufferRenderingStatus::Rendering
    {
        access.accepting = false;
        return Err(format!(
            "AVSampleBufferVideoRenderer has unexpected status {}",
            status.0
        ));
    }
    // SAFETY: Same renderer lifetime and background-renderer invariants.
    if !unsafe { renderer.isReadyForMoreMediaData() } {
        // Live preview policy: drop this frame rather than retaining a pending
        // sample or allowing AVFoundation's queue to add latency.
        return Ok(());
    }

    let sample_pointer = sample.as_ptr().cast::<CoreMediaSampleBuffer>();
    // SAFETY: ScreenCaptureKit's owned CMSampleBuffer wraps a valid
    // CMSampleBufferRef. The owned SCK value remains alive for this synchronous
    // call, so temporarily borrowing the +0 pointer as objc2's zero-sized CF
    // wrapper is valid. We do not construct an owning retained wrapper; the
    // renderer retains whatever it needs and receives the original timestamps.
    let core_media_sample = unsafe { &*sample_pointer };
    // SAFETY: The renderer is live and mutex-protected as described above, and
    // Apple explicitly supports background enqueueing through this object.
    unsafe { renderer.enqueueSampleBuffer(core_media_sample) };
    access.frames_enqueued += 1;
    Ok(())
}

/// Mark the sample for immediate display. For a live preview this is the
/// right presentation policy: the newest frame replaces queued ones
/// regardless of timestamps, and replaced sample buffers (and their
/// IOSurfaces) are released promptly instead of being held by the renderer
/// queue—holding them can starve ScreenCaptureKit's surface pool and stall
/// the stream after a few frames. Per CoreMedia docs this attachment must be
/// set via the sample attachments array + CFDictionarySetValue.
fn mark_display_immediately(sample: &CMSampleBuffer) {
    unsafe {
        extern "C" {
            fn CMSampleBufferGetSampleAttachmentsArray(
                sbuf: *const std::ffi::c_void,
                create_if_necessary: bool,
            ) -> *const std::ffi::c_void;
            fn CFArrayGetValueAtIndex(
                array: *const std::ffi::c_void,
                idx: isize,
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
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sbuf, true);
        if attachments.is_null() {
            return;
        }
        let dict = CFArrayGetValueAtIndex(attachments, 0).cast_mut();
        if dict.is_null() {
            return;
        }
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
    }
}

#[cfg(test)]
mod tests {
    use super::{host_media_time, usable_output_presentation_timestamp};
    use screencapturekit::prelude::CMTime;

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

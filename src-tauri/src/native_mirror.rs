use objc2::runtime::AnyClass;
use objc2::{available, sel, MainThreadMarker};
use objc2_app_kit::{NSAutoresizingMaskOptions, NSView};
use objc2_av_foundation::{
    AVLayerVideoGravityResizeAspect, AVQueuedSampleBufferRendering,
    AVQueuedSampleBufferRenderingStatus, AVSampleBufferDisplayLayer, AVSampleBufferVideoRenderer,
};
use objc2_core_graphics::CGColor;
use objc2_core_media::CMSampleBuffer as CoreMediaSampleBuffer;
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

/// Enqueue the original SCK sample without rewriting its timestamps or
/// attachments. `Ok(())` includes intentional drops for idle, invalid,
/// not-ready, inactive, or backpressured frames. `Err` requests a fresh JPEG
/// session because the native path cannot safely render this session.
pub fn enqueue_sample(
    access: &Arc<Mutex<RendererAccess>>,
    sample: &CMSampleBuffer,
) -> Result<(), String> {
    if !available!(macos = 14.0) {
        return Err("native renderer became unavailable on this OS".to_string());
    }
    if !matches!(
        sample.frame_status(),
        Some(SCFrameStatus::Started | SCFrameStatus::Complete)
    ) {
        return Ok(());
    }
    // Invalid and not-yet-ready samples are normal transients, not evidence
    // that the native renderer is incompatible with the stream.
    if !sample.is_valid() || !sample.data_is_ready() {
        return Ok(());
    }

    let pixel_buffer = sample
        .image_buffer()
        .ok_or("content-bearing sample has no image buffer")?;
    let actual_format = PixelFormat::from(pixel_buffer.pixel_format());
    if actual_format != PixelFormat::BGRA {
        return Err(format!(
            "native renderer requires BGRA, received {actual_format}"
        ));
    }
    if !pixel_buffer.is_backed_by_io_surface() {
        return Err("native renderer requires an IOSurface-backed image buffer".to_string());
    }
    let output_pts = sample.output_presentation_timestamp();
    if !usable_output_presentation_timestamp(&output_pts) {
        return Err(format!(
            "native renderer received an unusable output presentation timestamp: {output_pts:?}"
        ));
    }

    let mut access = lock_renderer(access);
    if !access.accepting {
        return Ok(());
    }
    // SAFETY: The main-thread owner keeps this renderer retained until it has
    // cleared accepting, stopped SCK, and acquired this mutex for its flush.
    // Holding the mutex and observing accepting therefore guarantees a live
    // renderer for every call below. No view or layer is dereferenced here.
    let renderer = unsafe { access.renderer.as_ref() };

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
    if unsafe { renderer.requiresFlushToResumeDecoding() } {
        access.accepting = false;
        return Err("AVSampleBufferVideoRenderer requires a flush to resume".to_string());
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
    Ok(())
}

fn usable_output_presentation_timestamp(time: &CMTime) -> bool {
    time.is_valid()
        && !time.is_indefinite()
        && !time.is_positive_infinity()
        && !time.is_negative_infinity()
        && time.timescale > 0
}

#[cfg(test)]
mod tests {
    use super::usable_output_presentation_timestamp;
    use screencapturekit::prelude::CMTime;

    #[test]
    fn output_timestamp_must_be_finite_valid_and_have_a_timescale() {
        assert!(usable_output_presentation_timestamp(&CMTime::new(15, 15)));
        assert!(!usable_output_presentation_timestamp(&CMTime::INVALID));
        assert!(!usable_output_presentation_timestamp(&CMTime::indefinite()));
        assert!(!usable_output_presentation_timestamp(
            &CMTime::positive_infinity()
        ));
        assert!(!usable_output_presentation_timestamp(
            &CMTime::negative_infinity()
        ));
        assert!(!usable_output_presentation_timestamp(&CMTime::new(15, 0)));
    }
}

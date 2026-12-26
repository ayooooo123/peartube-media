//! The Apple platform backend (macOS 11+, iOS 16): one
//! `AVSampleBufferRenderSynchronizer` per playback driving an
//! `AVSampleBufferAudioRenderer` and the `AVSampleBufferDisplayLayer`, so
//! video is shown on the audio clock and the engine reads that clock from
//! the synchronizer's timebase.

pub mod audio;
pub mod clock;
#[cfg(feature = "dav1d")]
pub mod dav1d;
pub mod subtitles;
pub(crate) mod trace;
pub mod util;
pub mod video;
pub(crate) mod vt_caps;

#[cfg(test)]
mod video_tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[cfg(any(target_os = "macos", target_os = "ios"))]
use dispatch2::run_on_main;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2_app_kit::NSView;
#[cfg(target_os = "ios")]
use objc2_ui_kit::UIView;
use objc2_av_foundation::{AVSampleBufferAudioRenderer, AVSampleBufferRenderSynchronizer};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_quartz_core::{CALayer, CATransaction};
#[cfg(target_os = "macos")]
use objc2_quartz_core::CAAutoresizingMask;

use crate::apple::audio::AppleAudioSink;
use crate::apple::clock::AppleClock;
use crate::apple::subtitles::{aspect_fit_subrect, AppleSubtitleSink, SubtitlePlacement};
use crate::apple::util::SendSync;
use crate::apple::video::AppleVideoSink;
use crate::backend::{AudioSink, Backend, Clock, SubtitleSink, VideoSink};

/// A view container with the two stacked layers: the video
/// (`AVSampleBufferDisplayLayer`) below, the subtitle layer above. Attached
/// to the app's view hierarchy by `attach`.
///
/// On macOS `attach` takes an `NSView*`; on iOS a `UIView*` (retained by
/// the caller for the lifetime of the backend — the backend only adds a
/// sublayer to it).
pub struct AppleBackend {
    /// The current playback's synchronizer (see `PlaybackSlot`).
    playback: PlaybackSlot,
    main: DispatchRetained<DispatchQueue>,
    /// Container layer added to the parent view.
    container: Mutex<Option<SendSync<Retained<CALayer>>>>,
    video_layer: SendSync<Retained<objc2_av_foundation::AVSampleBufferDisplayLayer>>,
    subtitle_layer: SendSync<Retained<CALayer>>,
    subtitle_image_layer: SendSync<Retained<CALayer>>,
    subtitle_placement: Arc<Mutex<Option<SubtitlePlacement>>>,
    frame: Mutex<[f64; 4]>,
    /// Audio renderers made from now on are muted (see `set_muted`).
    muted: Arc<AtomicBool>,
    layer_lease: Arc<parking_lot::Mutex<video::LayerLeaseState>>,
}

/// The current playback's synchronizer: `Backend::audio` makes it, the
/// video sink made after it joins it, and the audio sink clears it when the
/// playback lets go of it.
pub(crate) type PlaybackSlot = Arc<Mutex<Option<SendSync<Retained<AVSampleBufferRenderSynchronizer>>>>>;

// SAFETY: AVF/CoreMedia objects here are documented thread-safe, and all
// AppKit/UIKit view/layer work is dispatched onto `main`.
unsafe impl Send for AppleBackend {}
unsafe impl Sync for AppleBackend {}

/// The main queue with a +1 retain, callable from any thread.
fn main_queue() -> DispatchRetained<DispatchQueue> {
    // SAFETY: dispatch_get_main_queue's object lives forever.
    unsafe { DispatchRetained::retain(std::ptr::NonNull::from(DispatchQueue::main())) }
}

impl AppleBackend {
    /// Creates the backend. Must be called on the main thread (AppKit/
    /// UIKit layer creation).
    pub fn new() -> std::sync::Arc<Self> {
        // SAFETY: plain allocation on the main thread.
        let video_layer = unsafe { objc2_av_foundation::AVSampleBufferDisplayLayer::new() };
        video_layer.setOpaque(true);
        // Keep the layer collared in SDR (`preferredDynamicRange = "standard"`, `wantsEDR = false`)
        // until an actual HDR/Dolby Vision stream spreads it open: on macOS 26+, `AVSampleBufferDisplayLayer`
        // defaults `preferredDynamicRange` to `"high"`, which bypasses SDR clamping even when `wantsEDR` is false.
        unsafe {
            set_layer_edr_raw(&video_layer, false);
            let sleep_sel = objc2::sel!(setPreventsDisplaySleepDuringVideoPlayback:);
            if objc2::msg_send![&*video_layer, respondsToSelector: sleep_sel] {
                let _: () =
                    objc2::msg_send![&*video_layer, setPreventsDisplaySleepDuringVideoPlayback: true];
            }
            let pse_ok = video::prime_and_disable_pse_mitigation_on_layer(&video_layer);
            trace::ptrace!(None, "layer_new edr=0 pse_ok={}", u8::from(pse_ok));
        }
        let subtitle_layer = CALayer::new();
        subtitle_layer.setMasksToBounds(true);
        subtitle_layer.setHidden(true);
        let subtitle_image_layer = CALayer::new();
        subtitle_image_layer.setHidden(true);
        subtitle_layer.addSublayer(&subtitle_image_layer);
        let main = main_queue();
        std::sync::Arc::new(Self {
            playback: Arc::new(Mutex::new(None)),
            main,
            container: Mutex::new(None),
            video_layer: SendSync(video_layer),
            subtitle_layer: SendSync(subtitle_layer),
            subtitle_image_layer: SendSync(subtitle_image_layer),
            subtitle_placement: Arc::new(Mutex::new(None)),
            frame: Mutex::new([0.0; 4]),
            muted: Arc::new(AtomicBool::new(false)),
            layer_lease: Arc::new(parking_lot::Mutex::new(video::LayerLeaseState::new())),
        })
    }

    /// Attaches the container layer to `parent` (an `NSView*` on macOS).
    /// The caller retains the parent; the backend only adds a sublayer.
    ///
    /// # Safety
    /// `parent` must point to a live NSView.
    #[cfg(target_os = "macos")]
    pub unsafe fn attach(&self, parent: *mut std::ffi::c_void) {
        let parent: *mut NSView = parent.cast();
        assert!(!parent.is_null(), "null NSView");
        let view = unsafe { Retained::retain(parent) }.expect("parent must be a live NSView");
        self.attach_to_view(&view);
    }

    /// Attaches the container layer to `parent` (a `UIView*` on iOS).
    ///
    /// # Safety
    /// `parent` must point to a live UIView.
    #[cfg(target_os = "ios")]
    pub unsafe fn attach(&self, parent: *mut std::ffi::c_void) {
        let parent: *mut UIView = parent.cast();
        assert!(!parent.is_null(), "null UIView");
        let view = unsafe { Retained::retain(parent) }.expect("parent must be a live UIView");
        self.attach_to_view_ios(&view);
    }

    #[cfg(target_os = "macos")]
    fn attach_to_view(&self, view: &NSView) {
        let autoresize = CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable;
        let container = CALayer::new();
        container.setMasksToBounds(true);
        container.setOpaque(true);
        container.setBackgroundColor(Some(&black_background()));
        container.setAutoresizingMask(autoresize);
        self.video_layer.setAutoresizingMask(autoresize);
        self.subtitle_layer.setAutoresizingMask(autoresize);
        container.addSublayer(&*self.video_layer);
        container.addSublayer(&*self.subtitle_layer);
        view.setWantsLayer(true);
        if let Some(view_layer) = view.layer() {
            view_layer.setOpaque(true);
            view_layer.setBackgroundColor(Some(&black_background()));
            view_layer.addSublayer(&container);
        }
        let frame = *self.frame.lock().expect("frame lock");
        self.apply_frame_now(&container, frame);
        *self.container.lock().expect("container lock") = Some(SendSync(container));
    }

    #[cfg(target_os = "ios")]
    fn attach_to_view_ios(&self, view: &UIView) {
        let container = CALayer::new();
        container.setMasksToBounds(true);
        container.setBackgroundColor(Some(&black_background()));
        container.addSublayer(&*self.video_layer);
        container.addSublayer(&*self.subtitle_layer);
        view.layer().addSublayer(&container);
        let frame = *self.frame.lock().expect("frame lock");
        self.apply_frame_now(&container, frame);
        *self.container.lock().expect("container lock") = Some(SendSync(container));
    }

    /// Sets the container's frame in parent coordinates (points).
    pub fn set_frame(&self, rect: [f64; 4]) {
        {
            let mut guard = self.frame.lock().expect("frame lock");
            if *guard == rect {
                return;
            }
            *guard = rect;
        }
        let container = self
            .container
            .lock()
            .expect("container lock")
            .as_ref()
            .map(|c| SendSync(c.0.clone()));
        if let Some(container) = container {
            self.apply_frame_now(&container, rect);
        }
    }

    fn apply_frame_now(&self, container: &CALayer, rect: [f64; 4]) {
        let cg = CGRect {
            origin: CGPoint { x: rect[0], y: rect[1] },
            size: CGSize { width: rect[2], height: rect[3] },
        };
        let content = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: cg.size,
        };
        // Disable implicit Core Animation layer actions during frame updates.
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        container.setFrame(cg);
        self.video_layer.setFrame(content);
        self.subtitle_layer.setFrame(content);
        if let Some(placement) = *self.subtitle_placement.lock().expect("subtitle placement lock") {
            let sub = aspect_fit_subrect(content, self.subtitle_layer.isGeometryFlipped(), placement);
            self.subtitle_image_layer.setFrame(sub);
        }
        CATransaction::commit();
        let _ = &self.main;
    }

    /// Removes the container layer from its parent and drops playback
    /// objects. Safe to call from any thread; layer work lands on main.
    pub fn detach(&self) {
        let container = self.container.lock().expect("container lock").take();
        let video_ptr = SendPtr(Retained::into_raw(self.video_layer.0.clone()));
        let container_ptr = container.map(|c| SendPtr(Retained::into_raw(c.0)));
        self.main.exec_async(move || unsafe {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            let vlayer = Retained::from_raw(video_ptr.get()).expect("video layer null");
            set_layer_edr_raw(&vlayer, false);
            trace::ptrace!(
                None,
                "layer_detach edr=0 container={}",
                u8::from(container_ptr.is_some())
            );
            if let Some(ptr) = container_ptr {
                // SAFETY: non-null by construction; +1 held until here.
                let layer = Retained::from_raw(ptr.get()).expect("layer null");
                layer.removeFromSuperlayer();
            }
            CATransaction::commit();
        });
        *self.playback.lock().expect("playback lock") = None;
    }
}

unsafe fn set_layer_edr_raw(
    layer: &objc2_av_foundation::AVSampleBufferDisplayLayer,
    enabled: bool,
) {
    unsafe {
        let edr_sel = objc2::sel!(setWantsExtendedDynamicRangeContent:);
        if objc2::msg_send![layer, respondsToSelector: edr_sel] {
            let _: () = objc2::msg_send![layer, setWantsExtendedDynamicRangeContent: enabled];
        }
        let dr_sel = objc2::sel!(setPreferredDynamicRange:);
        if objc2::msg_send![layer, respondsToSelector: dr_sel] {
            let mode = objc2_foundation::NSString::from_str(if enabled { "high" } else { "standard" });
            let _: () = objc2::msg_send![layer, setPreferredDynamicRange: &*mode];
        }
    }
}

/// Flips both `preferredDynamicRange` (`"high"` vs `"standard"`, macOS 26+) and
/// `wantsExtendedDynamicRangeContent` on `layer` in one disabled-actions transaction.
pub(crate) unsafe fn set_layer_edr(
    layer: &objc2_av_foundation::AVSampleBufferDisplayLayer,
    enabled: bool,
) {
    CATransaction::begin();
    CATransaction::setDisableActions(true);
    unsafe { set_layer_edr_raw(layer, enabled) };
    CATransaction::commit();
}
/// Snapshot of the native macOS `NSView` slot and its `CALayer` tree.
#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq)]
pub struct WindowSlotMetrics {
    pub parent_size: [f64; 2],
    pub ns_view_frame: [f64; 4],
    pub container_frame: [f64; 4],
    pub sublayer_frames: Vec<[f64; 4]>,
    pub active_animation_keys: usize,
    pub aligned_with_parent: bool,
    pub host_above_video: bool,
}

/// Safe macOS window subview slot behind a GPUI/winit content view: encapsulates
/// all `raw_window_handle` and AppKit `NSView` FFI so desktop UI crates stay
/// `#![forbid(unsafe_code)]` while keeping GPUI's controls strictly above the picture
/// in both windowed and native macOS fullscreen modes.
/// Safe macOS window slot behind a GPUI/winit content view: places the video
/// `NSView` strictly below `main_view` inside the host window (preserving native
/// macOS Fullscreen Spaces, window dragging, and GPUI HUD overlays) while promoting
/// the host `NSWindow` color space to `extendedSRGBColorSpace` so HDR10, HLG, and
/// Dolby Vision `IOSurface`s keep full XDR/EDR headroom.
#[cfg(target_os = "macos")]
pub struct AppleWindowSlot {
    backend: Arc<AppleBackend>,
    view: Retained<NSView>,
    main_view: Retained<NSView>,
    prev_color_space: Option<Retained<objc2_app_kit::NSColorSpace>>,
    prev_max_drawables: Option<usize>,
    saved_window_bg: std::cell::RefCell<Option<(bool, Retained<objc2_app_kit::NSColor>)>>,
    last_rect: std::cell::Cell<[f64; 4]>,
    overlay_visible: std::cell::Cell<bool>,
}

#[cfg(target_os = "macos")]
impl AppleWindowSlot {
    pub fn double_click_interval() -> Duration {
        let secs = objc2_app_kit::NSEvent::doubleClickInterval().clamp(0.15, 0.75);
        Duration::from_secs_f64(secs) + Duration::from_millis(20)
    }

    /// Opens a video `NSView` slot strictly below `window`'s main view on the main thread.
    pub fn open(window: &impl raw_window_handle::HasWindowHandle) -> Result<Self, String> {
        use objc2::{MainThreadMarker, MainThreadOnly};
        use objc2_app_kit::{NSAutoresizingMaskOptions, NSColorSpace, NSWindowOrderingMode};
        use objc2_foundation::NSRect;
        use raw_window_handle::RawWindowHandle;

        let mtm = MainThreadMarker::new().ok_or("The player starts on the main thread")?;
        let handle = window.window_handle().map_err(|err| format!("No native window: {err}"))?;
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return Err("No AppKit window".into());
        };
        let main_view = unsafe { Retained::retain(appkit.ns_view.cast::<NSView>().as_ptr()) }
            .ok_or("Null AppKit NSView")?;
        let parent = unsafe { main_view.superview() }.ok_or("Window view has no superview")?;
        let view = NSView::initWithFrame(NSView::alloc(mtm), NSRect::ZERO);
        view.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable,
        );

        parent.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, Some(&main_view));
        let prev_color_space = if let Some(host) = main_view.window() {
            let prev = host.colorSpace();
            let space = NSColorSpace::extendedSRGBColorSpace();
            host.setColorSpace(Some(&space));
            prev
        } else {
            None
        };
        let prev_max_drawables = set_metal_layer_max_drawables(&main_view, 2);

        let backend = AppleBackend::new();
        unsafe { backend.attach(Retained::as_ptr(&view) as *mut std::ffi::c_void) };
        Ok(Self {
            backend,
            view,
            main_view,
            prev_color_space,
            prev_max_drawables,
            saved_window_bg: std::cell::RefCell::new(None),
            last_rect: std::cell::Cell::new([0.0; 4]),
            overlay_visible: std::cell::Cell::new(true),
        })
    }

    /// Shows or hides the host view's `CAMetalLayer` above the video slot while
    /// keeping `main_view` itself visible for AppKit mouse/keyboard hit-testing.
    /// When the overlay is hidden, also marks the host `NSWindow` opaque with a
    /// solid black background so macOS CoreAnimation can promote
    /// `AVSampleBufferDisplayLayer` to hardware Detached Video scanout instead
    /// of compositing 4K frames against desktop content in WindowServer.
    pub fn set_overlay_visible(&self, visible: bool) {
        if self.overlay_visible.get() == visible {
            return;
        }
        self.overlay_visible.set(visible);
        trace::ptrace!(
            None,
            "overlay {} host_layer={} window={}",
            if visible { "show" } else { "hide" },
            u8::from(self.main_view.layer().is_some()),
            u8::from(self.main_view.window().is_some())
        );
        if let Some(layer) = self.main_view.layer() {
            CATransaction::begin();
            CATransaction::setDisableActions(true);
            layer.setHidden(!visible);
            CATransaction::commit();
        }
        if let Some(host) = self.main_view.window() {
            if !visible {
                let mut saved = self.saved_window_bg.borrow_mut();
                if saved.is_none() {
                    *saved = Some((host.isOpaque(), host.backgroundColor()));
                }
                host.setOpaque(true);
                host.setBackgroundColor(Some(&objc2_app_kit::NSColor::blackColor()));
            } else if let Some((was_opaque, prev_bg)) = self.saved_window_bg.borrow_mut().take() {
                host.setOpaque(was_opaque);
                host.setBackgroundColor(Some(&prev_bg));
            }
        }
    }

    pub fn backend(&self) -> Arc<dyn Backend> {
        self.backend.clone()
    }

    pub fn apple_backend(&self) -> &Arc<AppleBackend> {
        &self.backend
    }

    /// Places the slot in points from the window content's top-left: `[left, top, width, height]`.
    pub fn set_frame(&self, [left, top, width, height]: [f64; 4]) {
        use objc2_foundation::{NSPoint, NSRect, NSSize};
        let next = [left, top, width, height];
        if self.last_rect.get() == next {
            return;
        }
        self.last_rect.set(next);
        if let Some(parent) = unsafe { self.view.superview() } {
            let y = if parent.isFlipped() {
                top
            } else {
                parent.bounds().size.height - top - height
            };
            self.view.setFrame(NSRect::new(NSPoint::new(left, y), NSSize::new(width, height)));
        }
        self.backend.set_frame([0.0, 0.0, width, height]);
    }

    /// Reads the live native view and `CALayer` bounds and active animation count.
    pub fn metrics(&self) -> Option<WindowSlotMetrics> {
        let parent = unsafe { self.view.superview() }?;
        let p_bounds = parent.bounds();
        let vf = self.view.frame();
        let ns_view_frame = [vf.origin.x, vf.origin.y, vf.size.width, vf.size.height];
        let mut container_frame = [0.0; 4];
        let mut sublayer_frames = Vec::new();
        let mut active_animation_keys = 0usize;
        if let Some(container) = self.backend.container.lock().expect("container lock").as_ref() {
            let cf = container.0.frame();
            container_frame = [cf.origin.x, cf.origin.y, cf.size.width, cf.size.height];
            if let Some(keys) = container.0.animationKeys() {
                active_animation_keys += keys.len();
            }
            for layer in [
                &**&self.backend.video_layer.0 as &CALayer,
                &self.backend.subtitle_layer.0 as &CALayer,
            ] {
                let f = layer.frame();
                sublayer_frames.push([f.origin.x, f.origin.y, f.size.width, f.size.height]);
                if let Some(keys) = layer.animationKeys() {
                    active_animation_keys += keys.len();
                }
            }
        }
        let pw = p_bounds.size.width;
        let ph = p_bounds.size.height;
        let aligned_with_parent = (vf.size.width - pw).abs() < 1.0
            && (vf.size.height - ph).abs() < 1.0
            && (container_frame[2] - pw).abs() < 1.0
            && (container_frame[3] - ph).abs() < 1.0
            && sublayer_frames
                .iter()
                .all(|f| (f[2] - pw).abs() < 1.0 && (f[3] - ph).abs() < 1.0);
        let subviews = parent.subviews();
        let vid_ptr = Retained::as_ptr(&self.view);
        let main_ptr = Retained::as_ptr(&self.main_view);
        let vid_idx = subviews.iter().position(|v| Retained::as_ptr(&v) == vid_ptr);
        let main_idx = subviews.iter().position(|v| Retained::as_ptr(&v) == main_ptr);
        let host_above_video = matches!((vid_idx, main_idx), (Some(vi), Some(mi)) if vi < mi);
        Some(WindowSlotMetrics {
            parent_size: [pw, ph],
            ns_view_frame,
            container_frame,
            sublayer_frames,
            active_animation_keys,
            aligned_with_parent,
            host_above_video,
        })
    }
}

#[cfg(target_os = "macos")]
fn set_metal_layer_max_drawables(view: &NSView, count: usize) -> Option<usize> {
    let layer = view.layer()?;
    unsafe {
        let get_sel = objc2::sel!(maximumDrawableCount);
        let set_sel = objc2::sel!(setMaximumDrawableCount:);
        if !objc2::msg_send![&*layer, respondsToSelector: get_sel]
            || !objc2::msg_send![&*layer, respondsToSelector: set_sel]
        {
            return None;
        }
        let prev: usize = objc2::msg_send![&*layer, maximumDrawableCount];
        if prev != count {
            let _: () = objc2::msg_send![&*layer, setMaximumDrawableCount: count];
        }
        Some(prev)
    }
}

#[cfg(target_os = "macos")]
impl Drop for AppleWindowSlot {
    fn drop(&mut self) {
        self.set_overlay_visible(true);
        if let Some(prev) = self.prev_max_drawables.take() {
            let _ = set_metal_layer_max_drawables(&self.main_view, prev);
        }
        self.backend.detach();
        self.view.removeFromSuperview();
        if let Some(host) = self.main_view.window() {
            if let Some(prev) = self.prev_color_space.take() {
                host.setColorSpace(Some(&prev));
            }
        }
    }
}

/// Switches the main macOS CoreGraphics display to an exact or integer-multiple
/// refresh rate (`23.976`, `24.0`, `25.0`, `29.97`, `50.0`, `59.94`, `60.0` Hz)
/// at matching pixel resolution when `mode == FrameRateMode::Exact`.
#[cfg(target_os = "macos")]
pub fn match_macos_display_refresh_rate(fps: f64, mode: crate::backend::FrameRateMode) -> bool {
    if mode != crate::backend::FrameRateMode::Exact || !fps.is_finite() || fps <= 0.0 {
        return false;
    }
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayCopyDisplayMode(display: u32) -> *const std::ffi::c_void;
        fn CGDisplayCopyAllDisplayModes(
            display: u32,
            options: *const std::ffi::c_void,
        ) -> *const std::ffi::c_void;
        fn CGDisplaySetDisplayMode(
            display: u32,
            mode: *const std::ffi::c_void,
            options: *const std::ffi::c_void,
        ) -> i32;
        fn CGDisplayModeGetPixelWidth(mode: *const std::ffi::c_void) -> usize;
        fn CGDisplayModeGetPixelHeight(mode: *const std::ffi::c_void) -> usize;
        fn CGDisplayModeGetRefreshRate(mode: *const std::ffi::c_void) -> f64;
        fn CGDisplayModeIsUsableForDesktopGUI(mode: *const std::ffi::c_void) -> bool;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFArrayGetCount(the_array: *const objc2_core_foundation::CFType) -> isize;
        fn CFArrayGetValueAtIndex(
            the_array: *const objc2_core_foundation::CFType,
            idx: isize,
        ) -> *mut std::ffi::c_void;
        fn CFRelease(cf: *const objc2_core_foundation::CFType);
    }
    unsafe {
        let disp = CGMainDisplayID();
        let cur = CGDisplayCopyDisplayMode(disp);
        if cur.is_null() {
            return false;
        }
        let cur_w = CGDisplayModeGetPixelWidth(cur);
        let cur_h = CGDisplayModeGetPixelHeight(cur);
        let cur_hz = CGDisplayModeGetRefreshRate(cur);
        CFRelease(cur.cast());
        if (cur_hz - fps).abs() < 0.02 || (cur_hz > 0.0 && ((cur_hz / fps).round() * fps - cur_hz).abs() < 0.03) {
            return true;
        }
        let modes = CGDisplayCopyAllDisplayModes(disp, std::ptr::null());
        if modes.is_null() {
            return false;
        }
        let count = CFArrayGetCount(modes.cast());
        let mut best: Option<(*const std::ffi::c_void, f64)> = None;
        for i in 0..count {
            let m = CFArrayGetValueAtIndex(modes.cast(), i) as *const std::ffi::c_void;
            if m.is_null() || !CGDisplayModeIsUsableForDesktopGUI(m) {
                continue;
            }
            if CGDisplayModeGetPixelWidth(m) != cur_w || CGDisplayModeGetPixelHeight(m) != cur_h {
                continue;
            }
            let hz = CGDisplayModeGetRefreshRate(m);
            if hz <= 0.0 {
                continue;
            }
            let mult = (hz / fps).round().max(1.0);
            let err = (hz - mult * fps).abs();
            if err < 0.03 {
                let score = if mult == 1.0 { err } else { 0.1 + err };
                if best.is_none_or(|(_, b_score)| score < b_score) {
                    best = Some((m, score));
                }
            }
        }
        let ok = if let Some((chosen, _)) = best {
            CGDisplaySetDisplayMode(disp, chosen, std::ptr::null()) == 0
        } else {
            false
        };
        CFRelease(modes.cast());
        ok
    }
}

/// Raw-pointer wrapper that is `Send + Sync`; the pointee is only
/// dereferenced on the main queue.
struct SendPtr<T>(*mut T);
unsafe impl<T> Send for SendPtr<T> {}
unsafe impl<T> Sync for SendPtr<T> {}
impl<T> SendPtr<T> {
    fn get(&self) -> *mut T {
        self.0
    }
}

/// `CFRetained` wrapper that is `Send + Sync` (CoreMedia CMTimebase is
/// documented thread-safe).
struct SendCF<T>(objc2_core_foundation::CFRetained<T>);
unsafe impl<T> Send for SendCF<T> {}
unsafe impl<T> Sync for SendCF<T> {}
impl<T> SendCF<T> {
    fn into_inner(self) -> objc2_core_foundation::CFRetained<T> {
        self.0
    }
}

/// Pure black background for the container layer.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn black_background() -> Retained<objc2_core_graphics::CGColor> {
    use objc2_core_graphics::{CGColor, CGColorSpace};
    let space = CGColorSpace::new_device_rgb().expect("device RGB color space");
    let components = [0.0f64, 0.0, 0.0, 1.0];
    // SAFETY: space/components valid for the call (CGColor copies them).
    let color = unsafe { CGColor::new(Some(&space), components.as_ptr()) }
        .expect("black CGColor");
    // SAFETY: CFRetained/Retained share representation and +1 semantics.
    unsafe { Retained::from_raw(CFRetainedColor::into_raw(color).as_ptr()) }
        .expect("CGColor null")
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
type CFRetainedColor = objc2_core_foundation::CFRetained<objc2_core_graphics::CGColor>;

impl AppleBackend {
    /// Mutes the audio renderers of the playbacks opened from now on: the
    /// audio still runs the clock, nothing is heard (verification
    /// harnesses on a shared machine).
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }
}

type RawAudioObjects = (
    SendPtr<AVSampleBufferRenderSynchronizer>,
    SendPtr<AVSampleBufferAudioRenderer>,
    SendCF<objc2_core_media::CMTimebase>,
);

/// Allocates the synchronizer + audio renderer pair. Must run on the main thread.
fn create_audio_objects_on_main(muted: bool) -> RawAudioObjects {
    // SAFETY: object allocation and method calls run on the main thread.
    let synchronizer = unsafe { AVSampleBufferRenderSynchronizer::new() };
    let renderer = unsafe { AVSampleBufferAudioRenderer::new() };
    let proto: Retained<
        objc2::runtime::ProtocolObject<dyn objc2_av_foundation::AVQueuedSampleBufferRendering>,
    > = objc2::runtime::ProtocolObject::from_retained(renderer.clone());
    unsafe {
        renderer.setMuted(muted);
        // The engine holds for decoded output and buffered media.
        // A second native hold can look like drained audio at EOF.
        synchronizer.setDelaysRateChangeUntilHasSufficientMediaData(false);
        synchronizer.addRenderer(&proto);
        let timebase: Retained<objc2_core_media::CMTimebase> =
            objc2::msg_send![&*synchronizer, timebase];
        (
            SendPtr(Retained::into_raw(synchronizer)),
            SendPtr(Retained::into_raw(renderer)),
            SendCF(retained_to_cf(timebase)),
        )
    }
}

fn drop_audio_objects(ptrs: RawAudioObjects) {
    // SAFETY: `ptrs` holds +1 retained raw pointers from `create_audio_objects_on_main`.
    unsafe {
        drop(Retained::from_raw(ptrs.0.0));
        drop(Retained::from_raw(ptrs.1.0));
    }
    drop(ptrs.2);
}

fn build_audio_sink(playback: &PlaybackSlot, ptrs: RawAudioObjects) -> Box<dyn AudioSink> {
    // SAFETY: `ptrs` holds +1 retained raw pointers from `create_audio_objects_on_main`.
    let synchronizer = unsafe { Retained::from_raw(ptrs.0.0).expect("synchronizer null") };
    let renderer = unsafe { Retained::from_raw(ptrs.1.0).expect("renderer null") };
    let clock = Arc::new(AppleClock::from_timebase(ptrs.2.into_inner()));
    *playback.lock().expect("playback lock") = Some(SendSync(synchronizer.clone()));
    Box::new(AppleAudioSink::new(
        synchronizer,
        renderer,
        clock,
        Arc::clone(playback),
    ))
}

struct AudioSetupSlot {
    cancelled: bool,
    next_req: u64,
    ready: Option<(u64, RawAudioObjects)>,
}

/// Per-player view of [`AppleBackend`] whose audio setup can be cancelled by
/// `Player::drop` on the main thread without deadlocking against `DispatchQueue::main()`.
struct ApplePlayerScope {
    playback: PlaybackSlot,
    main: DispatchRetained<DispatchQueue>,
    video_layer: SendSync<Retained<objc2_av_foundation::AVSampleBufferDisplayLayer>>,
    subtitle_layer: SendSync<Retained<CALayer>>,
    subtitle_image_layer: SendSync<Retained<CALayer>>,
    subtitle_placement: Arc<Mutex<Option<SubtitlePlacement>>>,
    muted: Arc<AtomicBool>,
    layer_lease: Arc<parking_lot::Mutex<video::LayerLeaseState>>,
    audio_setup: Arc<(Mutex<AudioSetupSlot>, Condvar)>,
}

// SAFETY: same thread-safety guarantees as `AppleBackend`.
unsafe impl Send for ApplePlayerScope {}
unsafe impl Sync for ApplePlayerScope {}

impl Backend for ApplePlayerScope {
    fn audio(&self) -> Box<dyn AudioSink> {
        let muted = self.muted.load(Ordering::Relaxed);
        let ptrs = run_on_main(move |_mtm| create_audio_objects_on_main(muted));
        build_audio_sink(&self.playback, ptrs)
    }

    fn try_audio(&self) -> Option<Box<dyn AudioSink>> {
        let muted = self.muted.load(Ordering::Relaxed);
        let req_id = {
            let mut guard = self.audio_setup.0.lock().expect("audio setup lock");
            if guard.cancelled {
                return None;
            }
            guard.next_req += 1;
            if let Some((_, stale)) = guard.ready.take() {
                drop_audio_objects(stale);
            }
            guard.next_req
        };

        let ptrs = if objc2::MainThreadMarker::new().is_some() {
            create_audio_objects_on_main(muted)
        } else {
            let setup_for_main = Arc::clone(&self.audio_setup);
            self.main.exec_async(move || {
                {
                    let guard = setup_for_main.0.lock().expect("audio setup lock");
                    if guard.cancelled || guard.next_req != req_id {
                        return;
                    }
                }
                let ptrs = create_audio_objects_on_main(muted);
                let mut guard = setup_for_main.0.lock().expect("audio setup lock");
                if guard.cancelled || guard.next_req != req_id {
                    drop_audio_objects(ptrs);
                    return;
                }
                guard.ready = Some((req_id, ptrs));
                setup_for_main.1.notify_all();
            });

            let mut guard = self.audio_setup.0.lock().expect("audio setup lock");
            loop {
                if guard.cancelled {
                    if let Some((_, stale)) = guard.ready.take() {
                        drop_audio_objects(stale);
                    }
                    return None;
                }
                if let Some((id, ptrs)) = guard.ready.take() {
                    if id == req_id {
                        break ptrs;
                    }
                    drop_audio_objects(ptrs);
                }
                guard = self.audio_setup.1.wait(guard).expect("audio setup lock");
            }
        };

        Some(build_audio_sink(&self.playback, ptrs))
    }

    fn cancel(&self) {
        let mut guard = self.audio_setup.0.lock().expect("audio setup lock");
        guard.cancelled = true;
        if let Some((_, stale)) = guard.ready.take() {
            drop_audio_objects(stale);
        }
        self.audio_setup.1.notify_all();
    }

    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        let synchronizer = self
            .playback
            .lock()
            .expect("playback lock")
            .as_ref()
            .map(|synchronizer| synchronizer.0.clone());
        Box::new(AppleVideoSink::new(
            self.video_layer.0.clone(),
            synchronizer,
            clock,
            Arc::clone(&self.layer_lease),
        ))
    }

    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        Box::new(AppleSubtitleSink::new(
            self.subtitle_layer.0.clone(),
            self.subtitle_image_layer.0.clone(),
            Arc::clone(&self.subtitle_placement),
        ))
    }

    fn suspend(&self) {}

    fn resume(&self) {}
}

impl Backend for AppleBackend {
    fn player_scope(&self) -> Option<Arc<dyn Backend>> {
        Some(Arc::new(ApplePlayerScope {
            playback: Arc::clone(&self.playback),
            main: main_queue(),
            video_layer: SendSync(self.video_layer.0.clone()),
            subtitle_layer: SendSync(self.subtitle_layer.0.clone()),
            subtitle_image_layer: SendSync(self.subtitle_image_layer.0.clone()),
            subtitle_placement: Arc::clone(&self.subtitle_placement),
            muted: Arc::clone(&self.muted),
            layer_lease: Arc::clone(&self.layer_lease),
            audio_setup: Arc::new((
                Mutex::new(AudioSetupSlot {
                    cancelled: false,
                    next_req: 0,
                    ready: None,
                }),
                Condvar::new(),
            )),
        }))
    }

    fn audio(&self) -> Box<dyn AudioSink> {
        let muted = self.muted.load(Ordering::Relaxed);
        let ptrs = run_on_main(move |_mtm| create_audio_objects_on_main(muted));
        build_audio_sink(&self.playback, ptrs)
    }

    /// The playback's audio output, made first, left its synchronizer here:
    /// the layer joins it and shows video on the audio clock. Without audio
    /// the layer follows `clock` on a timebase of its own.
    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        let synchronizer = self
            .playback
            .lock()
            .expect("playback lock")
            .as_ref()
            .map(|synchronizer| synchronizer.0.clone());
        Box::new(AppleVideoSink::new(
            self.video_layer.0.clone(),
            synchronizer,
            clock,
            Arc::clone(&self.layer_lease),
        ))
    }

    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        Box::new(AppleSubtitleSink::new(
            self.subtitle_layer.0.clone(),
            self.subtitle_image_layer.0.clone(),
            Arc::clone(&self.subtitle_placement),
        ))
    }

    fn suspend(&self) {
        // Backgrounded: the engine pauses first; layers keep their content
        // and audio stops via rate 0.
    }

    fn resume(&self) {}
}

/// `Retained<T>` and `CFRetained<T>` share representation (+1 pointer).
fn retained_to_cf(
    value: Retained<objc2_core_media::CMTimebase>,
) -> objc2_core_foundation::CFRetained<objc2_core_media::CMTimebase> {
    let ptr = Retained::into_raw(value);
    // SAFETY: same +1 count, same pointer representation.
    unsafe {
        objc2_core_foundation::CFRetained::from_raw(std::ptr::NonNull::new_unchecked(ptr))
    }
}

#[cfg(target_os = "macos")]
impl AppleBackend {
    /// The video layer, for examples that inspect playback state.
    pub fn video_layer(&self) -> &Retained<objc2_av_foundation::AVSampleBufferDisplayLayer> {
        &self.video_layer.0
    }

    /// Reads `wantsExtendedDynamicRangeContent` from `video_layer` on the main thread.
    pub fn wants_edr(&self) -> bool {
        let video_layer = std::sync::Arc::new(SendPtr(Retained::into_raw(
            self.video_layer.0.clone(),
        )));
        run_on_main(move |_mtm| unsafe {
            let layer = Retained::from_raw(video_layer.0).expect("video layer null");
            let sel = objc2::sel!(wantsExtendedDynamicRangeContent);
            if objc2::msg_send![&*layer, respondsToSelector: sel] {
                let on: bool = objc2::msg_send![&*layer, wantsExtendedDynamicRangeContent];
                on
            } else {
                false
            }
        })
    }

    /// Reads `preferredDynamicRange` (macOS 26+) from `video_layer` on the main thread.
    pub fn preferred_dynamic_range(&self) -> Option<String> {
        let video_layer = std::sync::Arc::new(SendPtr(Retained::into_raw(
            self.video_layer.0.clone(),
        )));
        run_on_main(move |_mtm| unsafe {
            let layer = Retained::from_raw(video_layer.0).expect("video layer null");
            let sel = objc2::sel!(preferredDynamicRange);
            if objc2::msg_send![&*layer, respondsToSelector: sel] {
                let s: Option<Retained<objc2_foundation::NSString>> =
                    objc2::msg_send![&*layer, preferredDynamicRange];
                s.map(|ns| ns.to_string())
            } else {
                None
            }
        })
    }

    /// Blocks until the video layer reports `isReadyForDisplay` or
    /// `timeout_ms` elapses. Sequencing helper for display verification.
    pub fn wait_layer_ready(&self, timeout_ms: u64) -> bool {
        let video_layer = std::sync::Arc::new(SendPtr(Retained::into_raw(
            self.video_layer.0.clone(),
        )));
        run_on_main(move |_mtm| {
            // SAFETY: non-null by construction (+1 held for the hop); the
            // layer is dropped here on main at the end of the hop.
            let video_layer = unsafe { Retained::from_raw(video_layer.0) }
                .expect("video layer null");
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            // SAFETY: main-thread AVF call.
            while std::time::Instant::now() < deadline {
                if unsafe { video_layer.isReadyForDisplay() } {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        })
    }

    /// Reads the currently displayed pixel buffer back through the layer's
    /// `AVSampleBufferVideoRenderer` (macOS 14+) and verifies it is not all
    /// black and matches the expected size. Runs on the main thread.
    /// Returns the displayed buffer's (width, height).
    pub fn verify_displayed(
        &self,
        expect_w: u32,
        expect_h: u32,
    ) -> Result<(usize, usize), String> {
        // The layer is !Send; hand the +1 across as a raw pointer inside an
        // Arc (SendPtr is Send + Sync).
        let video_layer = std::sync::Arc::new(SendPtr(Retained::into_raw(
            self.video_layer.0.clone(),
        )));
        let (w, h, non_black) = run_on_main(move |_mtm| {
            // SAFETY: non-null by construction (+1 held for the hop).
            let video_layer = unsafe {
                Retained::from_raw(video_layer.0)
            }
            .expect("video layer null");
            // SAFETY: copyDisplayedPixelBuffer follows the Get rule
            // (autoreleased) but the message send itself is unsafe.
            // SAFETY: message send on a main-thread AVF object.
            let renderer = unsafe { video_layer.sampleBufferRenderer() };
            let pb: Option<Retained<objc2_core_video::CVPixelBuffer>> = unsafe {
                objc2::msg_send![&*renderer, copyDisplayedPixelBuffer]
            };
            let Some(pb) = pb else {
                return (0usize, 0usize, 0u64);
            };
            // SAFETY: CVPixelBuffer accessors are safe with a valid buffer;
            // the lock/unlock pair guards the base address.
            unsafe {
                let (w, h) = (
                    objc2_core_video::CVPixelBufferGetWidth(&pb),
                    objc2_core_video::CVPixelBufferGetHeight(&pb),
                );
                if objc2_core_video::CVPixelBufferLockBaseAddress(
                    &pb,
                    objc2_core_video::CVPixelBufferLockFlags(0),
                ) != 0
                {
                    return (w, h, 0u64);
                }
                let base = objc2_core_video::CVPixelBufferGetBaseAddress(&pb);
                let stride = objc2_core_video::CVPixelBufferGetBytesPerRow(&pb);
                let mut non_black = 0u64;
                if !base.is_null() {
                    'outer: for row in 0..h {
                        for px in 0..w {
                            let off = row as usize * stride + px as usize * 4;
                            let b = std::slice::from_raw_parts(
                                (base as *const u8).add(off),
                                4,
                            );
                            if b.iter().any(|&v| v > 8) {
                                non_black += 1;
                                if non_black > 64 {
                                    break 'outer;
                                }
                            }
                        }
                    }
                }
                objc2_core_video::CVPixelBufferUnlockBaseAddress(
                    &pb,
                    objc2_core_video::CVPixelBufferLockFlags(0),
                );
                (w, h, non_black)
            }
        });
        if w == 0 || h == 0 {
            return Err("renderer displayed no pixel buffer".into());
        }
        if expect_w != 0 && (w as u32, h as u32) != (expect_w, expect_h) {
            return Err(format!(
                "displayed {w}x{h} does not match stream {expect_w}x{expect_h}"
            ));
        }
        if non_black <= 64 {
            return Err("displayed buffer is entirely black".into());
        }
        Ok((w, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// N1: `ApplePlayerScope::cancel` must unblock an off-main `try_audio`
    /// wait immediately even when `DispatchQueue::main()` is not pumping.
    #[test]
    fn apple_player_scope_cancel_unblocks_off_main_audio_setup() {
        let setup = Arc::new((
            Mutex::new(AudioSetupSlot {
                cancelled: false,
                next_req: 1,
                ready: None,
            }),
            Condvar::new(),
        ));
        let setup_waiter = Arc::clone(&setup);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut guard = setup_waiter.0.lock().expect("audio setup lock");
            let _ = started_tx.send(());
            while !guard.cancelled && guard.ready.is_none() {
                guard = setup_waiter.1.wait(guard).expect("audio setup lock");
            }
            let _ = done_tx.send(guard.cancelled);
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("waiter started");
        {
            let mut guard = setup.0.lock().expect("audio setup lock");
            guard.cancelled = true;
            setup.1.notify_all();
        }
        let cancelled = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cancel must wake audio setup without waiting on main queue");
        assert!(cancelled);
    }
}

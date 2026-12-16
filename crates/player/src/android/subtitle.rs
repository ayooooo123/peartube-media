use super::backend::{BackendShared, BackendView};
use super::surface::owner_capacity_changed;
use crate::backend::{SubtitleImage, SubtitleSink};
#[cfg(target_os = "android")]
use crate::subtitle_compose::{
    compose_hdr_bt2020_pq_uninit, compose_premul_uninit, fit_canvas, HDR_SUBTITLE_LUMA_LIFT,
    HDR_SUBTITLE_PEAK_NITS,
};
#[cfg(target_os = "android")]
use crate::suspend_scope::{
    overlay_is_pq, prepare_overlay_lease, CaptionMemory, OverlayLeaseStep, OverlayQueue,
    QueuedOverlay,
};
use crate::video_owner::{try_spawn, OwnerError, OwnerTicket};
#[cfg(target_os = "android")]
use ndk::data_space::DataSpace;
#[cfg(target_os = "android")]
use ndk::hardware_buffer_format::HardwareBufferFormat;
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

/// Largest caption buffer drawn, in pixels.
const MAX_BUFFER_PIXELS: u64 = 8192 * 8192;

#[derive(Clone)]
struct DesiredOverlay {
    images: Vec<SubtitleImage>,
    video_width: u32,
    video_height: u32,
    /// True when show([],0,0) or surface loss must clear using actual geometry (C15).
    clear_with_surface_geometry: bool,
}

#[cfg(target_os = "android")]
impl QueuedOverlay for DesiredOverlay {
    fn draws_captions(&self) -> bool {
        !self.clear_with_surface_geometry
            && self.video_width != 0
            && self.video_height != 0
            && !self.images.is_empty()
    }

    fn clear() -> Self {
        DesiredOverlay {
            images: Vec::new(),
            video_width: 0,
            video_height: 0,
            clear_with_surface_geometry: true,
        }
    }
}

struct SubtitleShared {
    desired_overlay: Mutex<OverlayQueue<DesiredOverlay>>,
    wake_owner: Condvar,
    retire: AtomicBool,
    /// Owner failure retained and observed (C14).
    owner_error: Mutex<Option<String>>,
    /// Capacity wake registered on the admitted surface binding.
    capacity_registered: AtomicBool,
    /// Number of dequeued overlays processed by `run_subtitle_owner` (test hook).
    #[cfg(test)]
    handled_overlays: AtomicU64,
}

pub struct AndroidSubtitleSink {
    backend: BackendView,
    state: Arc<SubtitleShared>,
    owner_ticket: Option<OwnerTicket>,
    needs_spawn: bool,
    /// The captions last asked for, which a newly bound surface redraws.
    captions: CaptionMemory<DesiredOverlay>,
}

impl AndroidSubtitleSink {
    pub fn new(backend: Arc<BackendShared>) -> Self {
        Self::new_scoped(BackendView::shared_only(backend))
    }

    pub(crate) fn new_scoped(backend: BackendView) -> Self {
        let mut sink = Self {
            backend,
            state: Arc::new(SubtitleShared {
                desired_overlay: Mutex::new(OverlayQueue::new()),
                wake_owner: Condvar::new(),
                retire: AtomicBool::new(false),
                owner_error: Mutex::new(None),
                capacity_registered: AtomicBool::new(false),
                #[cfg(test)]
                handled_overlays: AtomicU64::new(0),
            }),
            owner_ticket: None,
            needs_spawn: true,
            captions: CaptionMemory::new(),
        };
        sink.try_start_owner();
        sink
    }

    fn observe_ticket(&mut self) {
        if let Some(ticket) = &self.owner_ticket {
            match ticket.poll() {
                Poll::Ready(Ok(())) => {
                    self.owner_ticket = None;
                    self.needs_spawn = true;
                }
                Poll::Ready(Err(e)) => {
                    *self.state.owner_error.lock() = Some(e);
                    self.owner_ticket = None;
                    self.needs_spawn = false;
                }
                Poll::Pending => {}
            }
        }
    }

    fn try_start_owner(&mut self) {
        self.observe_ticket();
        if self.owner_ticket.is_none() && self.needs_spawn {
            if self.state.owner_error.lock().is_some() {
                // Dead sink after owner failure; do not silently retain forever without observation.
                return;
            }
            let shared = self.state.clone();
            let backend = self.backend.clone();
            let wake = {
                let shared_w = shared.clone();
                Arc::new(move || {
                    shared_w.wake_owner.notify_all();
                })
            };
            // Register capacity wake on current subtitle surface before rechecking (C14).
            if let Some(binding) = self.backend.subtitle_surface_binding() {
                let shared_c = self.state.clone();
                binding.0.register_capacity_wake(Arc::new(move || {
                    shared_c.wake_owner.notify_all();
                }));
                self.state
                    .capacity_registered
                    .store(true, Ordering::SeqCst);
            }
            match try_spawn(
                move || run_subtitle_owner(shared, backend),
                wake,
            ) {
                Ok(ticket) => {
                    self.owner_ticket = Some(ticket);
                    self.needs_spawn = false;
                }
                Err(OwnerError::Capacity) => {
                    self.needs_spawn = true;
                    owner_capacity_changed();
                }
                Err(OwnerError::Spawn(e)) => {
                    *self.state.owner_error.lock() = Some(e);
                    self.needs_spawn = false;
                }
            }
        }
    }

    pub fn on_surface_lost(&mut self) {
        self.state
            .desired_overlay
            .lock()
            .set(Some(DesiredOverlay::clear()));
        self.state.capacity_registered.store(false, Ordering::SeqCst);
        self.try_start_owner();
        self.state.wake_owner.notify_all();
    }

    pub fn on_surface_changed(&mut self) {
        {
            let mut desired = self.state.desired_overlay.lock();
            let pending = desired.take();
            desired.set(self.captions.for_new_surface(pending));
        }
        self.state.capacity_registered.store(false, Ordering::SeqCst);
        self.try_start_owner();
        self.state.wake_owner.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn has_pending_overlay_for_test(&self) -> bool {
        self.state.desired_overlay.lock().is_pending()
    }

    #[cfg(test)]
    pub(crate) fn handled_overlays_for_test(&self) -> u64 {
        self.state.handled_overlays.load(Ordering::SeqCst)
    }
}

impl SubtitleSink for AndroidSubtitleSink {
    fn show(&mut self, images: &[SubtitleImage], video_width: u32, video_height: u32) {
        let suspended = self.backend.is_suspended();
        if !self
            .captions
            .begin_show(suspended, &mut self.state.desired_overlay.lock())
        {
            return;
        }

        self.observe_ticket();

        // show([], 0, 0) must clear old pixels using actual surface geometry (C15).
        if images.is_empty() && (video_width == 0 || video_height == 0) {
            self.state
                .desired_overlay
                .lock()
                .set(Some(DesiredOverlay::clear()));
            self.try_start_owner();
            self.state.wake_owner.notify_all();
            return;
        }

        if video_width == 0 || video_height == 0 {
            self.state
                .desired_overlay
                .lock()
                .set(Some(DesiredOverlay::clear()));
            self.try_start_owner();
            self.state.wake_owner.notify_all();
            return;
        }

        if video_width > 16384 || video_height > 16384 {
            return;
        }
        if u64::from(video_width) * u64::from(video_height) > MAX_BUFFER_PIXELS {
            return;
        }

        // Coalesce to latest desired overlay only (bounded).
        let overlay = DesiredOverlay {
            images: images.to_vec(),
            video_width,
            video_height,
            clear_with_surface_geometry: false,
        };
        if !images.is_empty() {
            self.captions.remember(overlay.clone());
        }
        self.state.desired_overlay.lock().set(Some(overlay));

        self.try_start_owner();
        self.state.wake_owner.notify_all();
    }
}

impl Drop for AndroidSubtitleSink {
    fn drop(&mut self) {
        self.state.retire.store(true, Ordering::SeqCst);
        self.state.wake_owner.notify_all();
    }
}

fn run_subtitle_owner(
    shared: Arc<SubtitleShared>,
    backend: BackendView,
) -> Result<(), String> {
    #[cfg(target_os = "android")]
    let mut active_lease: Option<super::surface::SurfaceBindingLease> = None;
    #[cfg(target_os = "android")]
    let mut leased_id: Option<super::surface::SurfaceId> = None;
    #[cfg(target_os = "android")]
    let mut row_scratch: Vec<u8> = Vec::new();
    // The overlay drawn last, and the request count it belongs to.
    #[cfg(target_os = "android")]
    let mut last_overlay: Option<(DesiredOverlay, u64)> = None;
    #[cfg(target_os = "android")]
    let mut last_hdr_mode: Option<bool> = None;

    loop {
        let (mut overlay_opt, retire, requests) = {
            let mut guard = shared.desired_overlay.lock();
            while !guard.is_pending() && !shared.retire.load(Ordering::SeqCst) {
                #[cfg(target_os = "android")]
                {
                    let cur_hdr = backend.is_video_hdr();
                    if last_overlay.is_some() && last_hdr_mode != Some(cur_hdr) {
                        break;
                    }
                }
                shared
                    .wake_owner
                    .wait_for(&mut guard, Duration::from_millis(50));
            }
            let retire = shared.retire.load(Ordering::SeqCst);
            (guard.take(), retire, guard.requests())
        };

        #[cfg(target_os = "android")]
        if !retire && overlay_opt.is_none() {
            let cur_hdr = backend.is_video_hdr();
            if last_hdr_mode != Some(cur_hdr) {
                // A later request, also one made while suspended, ended the caption.
                match last_overlay.clone() {
                    Some((prev, drawn_at)) if drawn_at == requests => overlay_opt = Some(prev),
                    _ => last_overlay = None,
                }
            }
        }

        if retire {
            #[cfg(target_os = "android")]
            {
                if let Some(lease) = active_lease.take() {
                    lease.release_healthy();
                }
            }
            return Ok(());
        }

        #[cfg(target_os = "android")]
        if let Some(overlay) = overlay_opt {
            #[cfg(test)]
            struct HandledGuard<'a>(&'a AtomicU64);
            #[cfg(test)]
            impl Drop for HandledGuard<'_> {
                fn drop(&mut self) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
            #[cfg(test)]
            let _handled = HandledGuard(&shared.handled_overlays);

            // Check suspension before acquiring or retrying a replacement lease so a
            // suspended old owner never contends with or spins on a replacement player's lease.
            // Observe surface loss/replacement around native work (C3).
            let binding = backend.subtitle_surface_binding();
            let surface_id = binding.as_ref().map(|b| b.id());
            match prepare_overlay_lease(
                backend.is_suspended(),
                surface_id,
                &mut active_lease,
                &mut leased_id,
                |lease| lease.release_healthy(),
                || {
                    binding
                        .as_ref()
                        .expect("surface_id present implies binding")
                        .try_acquire_lease()
                },
            ) {
                OverlayLeaseStep::DropOverlay => continue,
                OverlayLeaseStep::RetryBusy => {
                    if let Some(binding) = binding {
                        // Capacity/lease busy: register wake and retry via capacity seam.
                        let shared_c = shared.clone();
                        binding.0.register_capacity_wake(Arc::new(move || {
                            shared_c.wake_owner.notify_all();
                        }));
                        owner_capacity_changed();
                    }
                    // Put the overlay back, unless a newer one waits or a later request ended it.
                    shared.desired_overlay.lock().requeue(overlay, requests);
                    continue;
                }
                OverlayLeaseStep::Ready => {}
            }

            let lease = match active_lease.as_ref() {
                Some(l) => l,
                None => continue,
            };

            // Cancellation/loss check before native (C3). A later request
            // supersedes the overlay; one made while suspended has no other draw.
            if backend.is_suspended()
                || backend.subtitle_surface_binding().map(|b| b.id()) != leased_id
                || !shared.desired_overlay.lock().is_current(requests)
            {
                if let Some(lease) = active_lease.take() {
                    lease.release_healthy();
                }
                leased_id = None;
                continue;
            }

            let window = match backend.import_window_for_lease(lease) {
                Ok(w) => w,
                Err(e) => return Err(e),
            };

            // The surface's own size: ANativeWindow_getWidth reports the
            // consumer's default size, whatever geometry was set.
            let surface_w = window.width().max(0) as u32;
            let surface_h = window.height().max(0) as u32;
            let (geom_w, geom_h, clear_only) = if overlay.clear_with_surface_geometry
                || overlay.video_width == 0
                || overlay.video_height == 0
            {
                // Actual current surface geometry for empty clear (C15).
                if surface_w == 0 || surface_h == 0 {
                    continue;
                }
                (surface_w, surface_h, true)
            } else {
                (overlay.video_width, overlay.video_height, false)
            };
            // A caption buffer takes the surface's shape with the canvas
            // centred in it. The surface scales it evenly, so captions
            // keep their shape and sit on the letterboxed picture.
            let (buf_w, buf_h, canvas_x, canvas_y) = if clear_only {
                (geom_w, geom_h, 0, 0)
            } else {
                fit_canvas(geom_w, geom_h, surface_w, surface_h, MAX_BUFFER_PIXELS)
                    .unwrap_or((geom_w, geom_h, 0, 0))
            };

            // Propagate geometry failure (C4).
            // Always use RGBA8888 (full 8-bit alpha, zero format-switch churn). Captions over
            // HDR10 / HDR10+ / Dolby Vision video tag the surface as absolute-luminance
            // BT2020_PQ (ST2084) so both HWC and GPU RenderEngine render steady ~250-nit
            // subtitles with zero SDR dimming and zero composition-path brightness flashing.
            // A cleared buffer stays sRGB: an empty layer must not count as HDR content.
            let hdr_mode = backend.is_video_hdr();
            window
                .set_buffers_geometry(
                    buf_w as i32,
                    buf_h as i32,
                    Some(HardwareBufferFormat::R8G8B8A8_UNORM),
                )
                .map_err(|e| format!("subtitle geometry: {e:?}"))?;
            let use_hdr_pq = if overlay_is_pq(hdr_mode, !clear_only && !overlay.images.is_empty()) {
                if window.set_buffers_data_space(DataSpace::Bt2020Pq).is_ok() {
                    true
                } else {
                    let _ = window.set_buffers_data_space(DataSpace::Srgb);
                    false
                }
            } else {
                let _ = window.set_buffers_data_space(DataSpace::Srgb);
                false
            };

            // Recheck after geometry.
            if backend.is_suspended()
                || backend.subtitle_surface_binding().map(|b| b.id()) != leased_id
            {
                continue;
            }

            let mut guard = window
                .lock(None)
                .map_err(|e| format!("subtitle lock: {e:?}"))?;

            // Use actual locked buffer format/dims/pitch/bounded length (C4).
            let Some(bpp) = guard.format().bytes_per_pixel() else {
                return Err("subtitle locked buffer format has no bytes_per_pixel".into());
            };
            let dst_stride = guard.stride();
            let dst_height = guard.height();
            let dst_width = guard.width();
            let Some(dst) = guard.bytes() else {
                return Err("subtitle locked buffer has no writable bytes".into());
            };
            let expected = dst_stride
                .checked_mul(dst_height)
                .and_then(|n| n.checked_mul(bpp))
                .ok_or_else(|| "subtitle buffer size overflow".to_string())?;
            if dst.len() < expected {
                return Err("subtitle locked buffer shorter than stride*height*bpp".into());
            }

            // Clear.
            for b in dst.iter_mut() {
                b.write(0);
            }

            if !clear_only && !overlay.images.is_empty() {
                // Pitch in pixels for compose; feed the locked uninit slice straight into the scanline compositor.
                let pitch_px = if bpp == 0 { 0 } else { dst_stride };
                let (x, y) = if dst_width == buf_w as usize && dst_height == buf_h as usize {
                    (canvas_x as usize, canvas_y as usize)
                } else {
                    (0, 0)
                };
                let init = &mut dst[..expected];
                let start = ((y * pitch_px + x) * bpp).min(init.len());
                if use_hdr_pq {
                    compose_hdr_bt2020_pq_uninit(
                        &mut init[start..],
                        pitch_px,
                        (dst_height - y).min(geom_h as usize),
                        &overlay.images,
                        overlay.video_width.max(1),
                        HDR_SUBTITLE_PEAK_NITS,
                        HDR_SUBTITLE_LUMA_LIFT,
                        &mut row_scratch,
                    );
                } else {
                    let sdr_lift = if hdr_mode { HDR_SUBTITLE_LUMA_LIFT } else { 1.0 };
                    compose_premul_uninit(
                        &mut init[start..],
                        pitch_px,
                        (dst_height - y).min(geom_h as usize),
                        &overlay.images,
                        overlay.video_width.max(1),
                        sdr_lift,
                        &mut row_scratch,
                    );
                }
            }
            drop(guard);
            // NativeWindowBufferLockGuard drop posts.
            if clear_only || overlay.images.is_empty() {
                last_overlay = None;
            } else {
                last_overlay = Some((overlay, requests));
            }
            last_hdr_mode = Some(hdr_mode);
        }

        #[cfg(not(target_os = "android"))]
        {
            let _ = backend;
            let _ = overlay_opt;
        }
    }
}

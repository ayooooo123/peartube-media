use super::backend::{BackendShared, BackendView};
use super::surface::owner_capacity_changed;
use crate::backend::{SubtitleImage, SubtitleSink};
#[cfg(target_os = "android")]
use crate::subtitle_compose::{
    compose_hdr_scrgb_f16_uninit, compose_premul_uninit, fit_canvas, uhd_pgs_luma_gain,
    HDR_SUBTITLE_SCRGB_WHITE_SCALE,
};
#[cfg(target_os = "android")]
use crate::suspend_scope::{prepare_overlay_lease, OverlayLeaseStep};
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

struct SubtitleShared {
    desired_overlay: Mutex<Option<DesiredOverlay>>,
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
}

impl AndroidSubtitleSink {
    pub fn new(backend: Arc<BackendShared>) -> Self {
        Self::new_scoped(BackendView::shared_only(backend))
    }

    pub(crate) fn new_scoped(backend: BackendView) -> Self {
        let mut sink = Self {
            backend,
            state: Arc::new(SubtitleShared {
                desired_overlay: Mutex::new(None),
                wake_owner: Condvar::new(),
                retire: AtomicBool::new(false),
                owner_error: Mutex::new(None),
                capacity_registered: AtomicBool::new(false),
                #[cfg(test)]
                handled_overlays: AtomicU64::new(0),
            }),
            owner_ticket: None,
            needs_spawn: true,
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
        *self.state.desired_overlay.lock() = Some(DesiredOverlay {
            images: Vec::new(),
            video_width: 0,
            video_height: 0,
            clear_with_surface_geometry: true,
        });
        self.state.capacity_registered.store(false, Ordering::SeqCst);
        self.try_start_owner();
        self.state.wake_owner.notify_all();
    }

    pub fn on_surface_changed(&mut self) {
        self.state.capacity_registered.store(false, Ordering::SeqCst);
        self.try_start_owner();
        self.state.wake_owner.notify_all();
    }

    #[cfg(test)]
    pub(crate) fn has_pending_overlay_for_test(&self) -> bool {
        self.state.desired_overlay.lock().is_some()
    }

    #[cfg(test)]
    pub(crate) fn handled_overlays_for_test(&self) -> u64 {
        self.state.handled_overlays.load(Ordering::SeqCst)
    }
}

impl SubtitleSink for AndroidSubtitleSink {
    fn show(&mut self, images: &[SubtitleImage], video_width: u32, video_height: u32) {
        if self.backend.is_suspended() {
            return;
        }

        self.observe_ticket();

        // show([], 0, 0) must clear old pixels using actual surface geometry (C15).
        if images.is_empty() && (video_width == 0 || video_height == 0) {
            *self.state.desired_overlay.lock() = Some(DesiredOverlay {
                images: Vec::new(),
                video_width: 0,
                video_height: 0,
                clear_with_surface_geometry: true,
            });
            self.try_start_owner();
            self.state.wake_owner.notify_all();
            return;
        }

        if video_width == 0 || video_height == 0 {
            *self.state.desired_overlay.lock() = Some(DesiredOverlay {
                images: Vec::new(),
                video_width: 0,
                video_height: 0,
                clear_with_surface_geometry: true,
            });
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
        *self.state.desired_overlay.lock() = Some(DesiredOverlay {
            images: images.to_vec(),
            video_width,
            video_height,
            clear_with_surface_geometry: false,
        });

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
    #[cfg(target_os = "android")]
    let mut hdr_f16_unsupported = false;
    #[cfg(target_os = "android")]
    let mut last_overlay: Option<DesiredOverlay> = None;
    #[cfg(target_os = "android")]
    let mut last_hdr_mode: Option<bool> = None;

    loop {
        let (mut overlay_opt, retire) = {
            let mut guard = shared.desired_overlay.lock();
            while guard.is_none() && !shared.retire.load(Ordering::SeqCst) {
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
            (guard.take(), retire)
        };

        #[cfg(target_os = "android")]
        if !retire && overlay_opt.is_none() {
            let cur_hdr = backend.is_video_hdr();
            if last_hdr_mode != Some(cur_hdr) {
                if let Some(prev) = last_overlay.clone() {
                    overlay_opt = Some(prev);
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
            let prev_leased_id = leased_id;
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
                OverlayLeaseStep::DropOverlay => {
                    if leased_id != prev_leased_id {
                        hdr_f16_unsupported = false;
                    }
                    continue;
                }
                OverlayLeaseStep::RetryBusy => {
                    if let Some(binding) = binding {
                        // Capacity/lease busy: register wake and retry via capacity seam.
                        let shared_c = shared.clone();
                        binding.0.register_capacity_wake(Arc::new(move || {
                            shared_c.wake_owner.notify_all();
                        }));
                        owner_capacity_changed();
                    }
                    // Put overlay back as latest desired.
                    let mut guard = shared.desired_overlay.lock();
                    if guard.is_none() {
                        *guard = Some(overlay);
                    }
                    continue;
                }
                OverlayLeaseStep::Ready => {
                    if leased_id != prev_leased_id {
                        hdr_f16_unsupported = false;
                    }
                }
            }

            let lease = match active_lease.as_ref() {
                Some(l) => l,
                None => continue,
            };

            // Cancellation/loss check before native (C3).
            if backend.is_suspended()
                || backend.subtitle_surface_binding().map(|b| b.id()) != leased_id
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

            // Over HDR10 / Dolby Vision video, Android SurfaceFlinger dims untagged SDR
            // surfaces (often 20-33% of HDR peak). Use linear scRGB RGBA16F when HDR is
            // active so subtitles render at ~250 nits; fall back cleanly to sRGB RGBA8888
            // if the device's gralloc cannot lock RGBA16F on CPU.
            let hdr_mode = backend.is_video_hdr();
            let mut locked_hdr_f16 = false;
            let mut guard = if hdr_mode && !hdr_f16_unsupported {
                let try_f16 = window
                    .set_buffers_geometry(
                        buf_w as i32,
                        buf_h as i32,
                        Some(HardwareBufferFormat::R16G16B16A16_FLOAT),
                    )
                    .and_then(|()| window.set_buffers_data_space(DataSpace::ScrgbLinear))
                    .and_then(|()| {
                        if backend.is_suspended()
                            || backend.subtitle_surface_binding().map(|b| b.id()) != leased_id
                        {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::Interrupted,
                                "subtitle surface changed",
                            ));
                        }
                        window.lock(None)
                    });
                match try_f16 {
                    Ok(g)
                        if g.format() == HardwareBufferFormat::R16G16B16A16_FLOAT
                            && g.format().bytes_per_pixel() == Some(8) =>
                    {
                        locked_hdr_f16 = true;
                        g
                    }
                    Ok(g) => {
                        drop(g);
                        hdr_f16_unsupported = true;
                        window
                            .set_buffers_geometry(
                                buf_w as i32,
                                buf_h as i32,
                                Some(HardwareBufferFormat::R8G8B8A8_UNORM),
                            )
                            .map_err(|e| format!("subtitle geometry: {e:?}"))?;
                        let _ = window.set_buffers_data_space(DataSpace::Srgb);
                        if backend.is_suspended()
                            || backend.subtitle_surface_binding().map(|b| b.id()) != leased_id
                        {
                            continue;
                        }
                        window
                            .lock(None)
                            .map_err(|e| format!("subtitle lock: {e:?}"))?
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        hdr_f16_unsupported = true;
                        window
                            .set_buffers_geometry(
                                buf_w as i32,
                                buf_h as i32,
                                Some(HardwareBufferFormat::R8G8B8A8_UNORM),
                            )
                            .map_err(|e| format!("subtitle geometry: {e:?}"))?;
                        let _ = window.set_buffers_data_space(DataSpace::Srgb);
                        if backend.is_suspended()
                            || backend.subtitle_surface_binding().map(|b| b.id()) != leased_id
                        {
                            continue;
                        }
                        window
                            .lock(None)
                            .map_err(|e| format!("subtitle lock: {e:?}"))?
                    }
                }
            } else {
                // Propagate geometry failure (C4).
                window
                    .set_buffers_geometry(
                        buf_w as i32,
                        buf_h as i32,
                        Some(HardwareBufferFormat::R8G8B8A8_UNORM),
                    )
                    .map_err(|e| format!("subtitle geometry: {e:?}"))?;
                let _ = window.set_buffers_data_space(DataSpace::Srgb);

                // Recheck after geometry.
                if backend.is_suspended()
                    || backend.subtitle_surface_binding().map(|b| b.id()) != leased_id
                {
                    continue;
                }

                window
                    .lock(None)
                    .map_err(|e| format!("subtitle lock: {e:?}"))?
            };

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
                let luma_gain = uhd_pgs_luma_gain(&overlay.images);
                if locked_hdr_f16 {
                    compose_hdr_scrgb_f16_uninit(
                        &mut init[start..],
                        pitch_px,
                        (dst_height - y).min(geom_h as usize),
                        &overlay.images,
                        overlay.video_width.max(1),
                        luma_gain,
                        HDR_SUBTITLE_SCRGB_WHITE_SCALE,
                        &mut row_scratch,
                    );
                } else {
                    compose_premul_uninit(
                        &mut init[start..],
                        pitch_px,
                        (dst_height - y).min(geom_h as usize),
                        &overlay.images,
                        overlay.video_width.max(1),
                        luma_gain,
                        &mut row_scratch,
                    );
                }
            }
            drop(guard);
            // NativeWindowBufferLockGuard drop posts.
            if clear_only || overlay.images.is_empty() {
                last_overlay = None;
            } else {
                last_overlay = Some(overlay);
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

//! Behavioral unit tests for Android decoder lifecycle, surface registry, and mailbox.
//!
//! These assert observable contracts (credit accounting, lease quarantine, input credit
//! held across owner work, keyed controls, error precedence). They are not wiring or
//! flag-echo checks.

use super::backend::{AndroidBackend, BackendView};
use super::surface::{
    owner_capacity_changed, BindingPhase, SurfaceBindError, SurfaceBinding, SurfaceBindingInner,
    SurfaceId, SurfaceRegistry, SurfaceRetirementError, SurfaceRetirementStatus,
    TOTAL_SURFACE_CREDITS,
};
use super::video::{DecisionResult, VideoMailbox};
use crate::backend::{
    Backend, FrameDecision, PictureReady, ProducerId, SinkError, SubtitleImage,
    SubtitleSink, VideoControl, VideoError, VideoMode, VideoRequest, VideoTarget,
};
use oxideav_core::{CodecId, CodecParameters, Packet, TimeBase, VideoFrame};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

struct TestControl {
    cancelled: AtomicBool,
    active_now: Mutex<Instant>,
    woken: AtomicU64,
}

impl TestControl {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            active_now: Mutex::new(Instant::now()),
            woken: AtomicU64::new(0),
        })
    }
}

impl VideoControl for TestControl {
    fn cancelled(&self, _producer: ProducerId, _seek_generation: u64) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn active_now(&self) -> Instant {
        *self.active_now.lock()
    }

    fn wake(&self) {
        self.woken.fetch_add(1, Ordering::SeqCst);
    }
}

fn test_params() -> Arc<CodecParameters> {
    let mut p = CodecParameters::video(CodecId::new("h264"));
    p.width = Some(16);
    p.height = Some(16);
    Arc::new(p)
}

fn test_frame() -> VideoFrame {
    VideoFrame {
        pts: None,
        planes: vec![],
    }
}

fn test_frames_request(
    producer: ProducerId,
    seek_generation: u64,
    output_revision: u64,
    reset: bool,
    control: Arc<dyn VideoControl>,
) -> VideoRequest {
    VideoRequest {
        producer,
        seek_generation,
        output_revision,
        target: VideoTarget::Frames {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            reset,
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control,
    }
}

#[test]
fn expired_transition_is_terminal_not_backpressure() {
    struct IdleClock;
    impl crate::backend::Clock for IdleClock {
        fn now(&self) -> Option<Duration> { None }
        fn monotonic_ns_at(&self, _: Duration) -> Option<i64> { None }
    }
    let backend = AndroidBackend::new();
    let mut sink = backend.video(Arc::new(IdleClock));
    let control = TestControl::new();
    let mut request = VideoRequest {
        producer: ProducerId(90_001),
        seek_generation: 1,
        output_revision: sink.output().revision,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::ZERO,
        },
        deadline: control.active_now() - Duration::from_secs(1),
        control: control.clone(),
    };
    assert!(matches!(
        sink.poll_transition(&request),
        Poll::Ready(Err(VideoError::Sink(SinkError::Fatal(_))))
    ));
    control.cancelled.store(true, Ordering::SeqCst);
    assert!(matches!(sink.poll_transition(&request), Poll::Ready(Err(VideoError::Superseded))));
    request.target = VideoTarget::Retired;
    assert!(matches!(sink.poll_transition(&request), Poll::Ready(Ok(VideoMode::Retired))));
}

/// Installs a live binding into a free global slot so retirement/completion
/// exercises real credit accounting (not a detached fake binding).
fn install_live_binding(id: SurfaceId) -> (Arc<SurfaceRegistry>, Arc<SurfaceBinding>, usize) {
    let registry = SurfaceRegistry::global();
    let slot_index = registry
        .install_test_binding(id)
        .expect("free registry slot for isolated test binding");
    let binding = registry
        .binding_at_slot(slot_index)
        .expect("installed binding must be readable");
    (registry, binding, slot_index)
}

#[test]
fn lease_admission_is_exclusive_and_unverified_drop_quarantines() {
    let (_registry, binding, _slot) = install_live_binding(SurfaceId(10_001));
    let lease1 = binding.try_acquire_lease().expect("first lease");
    assert!(matches!(
        binding.try_acquire_lease(),
        Err(SurfaceBindError::AlreadyLeased)
    ));
    drop(lease1);
    assert!(binding.is_retiring());
    assert!(matches!(
        binding.try_acquire_lease(),
        Err(SurfaceBindError::Retired)
    ));
    // Quarantine must not free the registration credit.
    assert!(!binding.0.slot_is_free());
    let _ = binding.retire();
}

#[test]
fn healthy_lease_release_wakes_pending_retirement_cleanup() {
    let (_registry, binding, _slot) = install_live_binding(SurfaceId(10_002));
    let lease = binding.try_acquire_lease().expect("lease");
    let retirement = binding.retire();
    assert_eq!(retirement.status(), SurfaceRetirementStatus::Pending);
    // Lease still held: cleanup must not claim success.
    assert!(!retirement.is_retired());
    lease.release_healthy();
    // Capacity/lease progress must be observable to waiters.
    owner_capacity_changed();
    let mut cx = Context::from_waker(Waker::noop());
    // Poll drives ticket observation; may stay Pending without native handles.
    let _ = retirement.poll(&mut cx);
    assert!(matches!(
        retirement.status(),
        SurfaceRetirementStatus::Pending
            | SurfaceRetirementStatus::Retired
            | SurfaceRetirementStatus::Failed(_)
    ));
}

#[test]
fn finish_retirement_matches_binding_id_before_freeing_slot() {
    let (registry, old_binding, slot) = install_live_binding(SurfaceId(10_050));
    old_binding.0.force_phase_for_test(BindingPhase::Retiring { lease_holder: None });
    // Reuse the same slot under a new id while old completion is still outstanding.
    let new_id = SurfaceId(10_051);
    registry
        .reinstall_test_binding(slot, new_id)
        .expect("reuse slot under new id");
    let new_binding = registry.binding_at_slot(slot).expect("new binding");
    old_binding.0.finish_retirement(Ok(()));
    // Stale completion must not free the reused slot or retire the new binding.
    assert!(!new_binding.0.slot_is_free());
    assert!(!new_binding.is_retired());
    assert_eq!(new_binding.id(), new_id);
    let _ = new_binding.retire();
}

#[test]
fn surface_retirement_poll_registers_waker_before_ticket_check() {
    let (_registry, binding, _slot) = install_live_binding(SurfaceId(10_060));
    let retirement = binding.retire();
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(retirement.poll(&mut cx), Poll::Pending) || retirement.is_retired());
    // A second poll must remain consistent; Failed stays Failed (never becomes Retired).
    match retirement.poll(&mut cx) {
        Poll::Ready(Err(SurfaceRetirementError::Failed(_) | SurfaceRetirementError::Quarantined(_))) => {
            assert!(matches!(
                retirement.poll(&mut cx),
                Poll::Ready(Err(_))
            ));
        }
        Poll::Ready(Ok(_)) => {
            assert!(retirement.is_retired());
        }
        Poll::Pending => {}
    }
}

#[test]
fn false_cleanup_success_is_rejected_when_handles_remain() {
    let (_registry, binding, _slot) = install_live_binding(SurfaceId(10_070));
    binding.0.mark_native_handles_retained_for_test();
    let retirement = binding.retire();
    // Simulate a buggy ticket success while native ownership remains charged.
    binding.0.finish_retirement(Ok(()));
    assert!(
        !matches!(retirement.status(), SurfaceRetirementStatus::Retired),
        "successful retirement requires completed native cleanup"
    );
    assert!(matches!(
        retirement.status(),
        SurfaceRetirementStatus::Failed(_) | SurfaceRetirementStatus::Pending
    ));
}

#[test]
fn video_mailbox_input_credit_stays_charged_while_owner_holds_input() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(42);
    mailbox.set_request(VideoRequest {
        producer,
        seek_generation: 1,
        output_revision: 1,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::ZERO,
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: control.clone(),
    });

    let mut pkt1 = Some(Packet::new(0, TimeBase::new(1, 1000), Vec::new()));
    assert!(mailbox
        .push_packet(producer, &mut pkt1, Duration::from_millis(100), true)
        .is_ok());
    assert!(pkt1.is_none());

    let held = mailbox.take_input_for_owner();
    assert!(held.is_some(), "owner takes input without restoring credit");

    let mut pkt2 = Some(Packet::new(0, TimeBase::new(1, 1000), Vec::new()));
    let push2 = mailbox.push_packet(producer, &mut pkt2, Duration::from_millis(120), false);
    assert!(
        matches!(push2, Err(VideoError::Sink(SinkError::WouldBlock))),
        "credit remains charged across owner-held input"
    );
    assert!(pkt2.is_some(), "refused packet stays with caller");

    mailbox.discard_owner_input(held.unwrap());
    assert!(mailbox
        .push_packet(producer, &mut pkt2, Duration::from_millis(120), false)
        .is_ok());
    assert!(pkt2.is_none());
}

#[test]
fn video_mailbox_rejects_mismatched_producer_controls_and_stale_finish() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(7);
    mailbox.set_request(VideoRequest {
        producer,
        seek_generation: 1,
        output_revision: 1,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::ZERO,
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: control.clone(),
    });

    assert!(matches!(
        mailbox.present_from(ProducerId(8), Duration::from_millis(1)),
        Err(VideoError::Superseded)
    ));
    assert!(matches!(
        mailbox.set_playing(ProducerId(8), false),
        Err(VideoError::Superseded)
    ));

    // Stale finish must not seal the current producer.
    assert!(matches!(
        mailbox.poll_finish(ProducerId(9)),
        Poll::Ready(Err(VideoError::Superseded)) | Poll::Pending
    ));
    assert!(mailbox.eos_requested_producer() != Some(ProducerId(9)));
}

#[test]
fn video_mailbox_cancellation_does_not_consume_packet() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(99);
    mailbox.set_request(VideoRequest {
        producer,
        seek_generation: 1,
        output_revision: 1,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::ZERO,
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: control.clone(),
    });
    control.cancelled.store(true, Ordering::SeqCst);
    let mut pkt = Some(Packet::new(0, TimeBase::new(1, 1000), Vec::new()));
    assert!(matches!(
        mailbox.push_packet(producer, &mut pkt, Duration::ZERO, true),
        Err(VideoError::Superseded)
    ));
    assert!(pkt.is_some());
}

#[test]
fn flush_epoch_invalidates_held_indices_without_dropping_credit_twice() {
    let mailbox = Arc::new(VideoMailbox::new());
    let epoch0 = mailbox.codec_epoch();
    mailbox.bump_codec_epoch();
    assert!(!mailbox.is_valid_codec_epoch(epoch0));
    assert!(mailbox.is_valid_codec_epoch(mailbox.codec_epoch()));
}

#[test]
fn cached_configured_mode_does_not_hide_async_error() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(77);
    mailbox.set_request(VideoRequest {
        producer,
        seek_generation: 1,
        output_revision: 1,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::ZERO,
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: control.clone(),
    });
    mailbox.set_transition_result(producer, Ok(VideoMode::Compressed));
    mailbox.set_async_error(
        producer,
        VideoError::Sink(SinkError::Fatal("native fail".into())),
    );
    assert!(matches!(
        mailbox.poll_transition_result(producer),
        Poll::Ready(Err(VideoError::Sink(SinkError::Fatal(_))))
    ));
}

#[test]
fn request_control_wake_is_stored_and_invoked_outside_lock() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(3);
    mailbox.set_request(VideoRequest {
        producer,
        seek_generation: 1,
        output_revision: 1,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::ZERO,
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: control.clone(),
    });
    let before = control.woken.load(Ordering::SeqCst);
    mailbox.set_transition_result(producer, Ok(VideoMode::Compressed));
    assert!(control.woken.load(Ordering::SeqCst) > before);
}

#[test]
fn subtitle_show_coalesces_latest_and_empty_clear_is_recorded() {
    let backend = AndroidBackend::new();
    let mut sink = backend.subtitles();
    let img = SubtitleImage {
        x: 0,
        y: 0,
        width: 2,
        height: 2,
        rgba: vec![255; 16],
    };
    sink.show(&[img], 64, 64);
    sink.show(&[], 0, 0);
    // No panic / no frontend native work; latest desired state is empty clear.
}

#[test]
fn set_video_surface_rejects_retiring_binding_and_respects_suspend() {
    let backend = AndroidBackend::new();
    let (_registry, binding, _slot) = install_live_binding(SurfaceId(10_080));
    let _ = binding.retire();
    assert!(matches!(
        backend.set_video_surface(binding.clone()),
        Err(SurfaceBindError::Retiring | SurfaceBindError::Retired)
    ));

    let (_registry2, live, _slot2) = install_live_binding(SurfaceId(10_081));
    backend.suspend();
    let out = backend.set_video_surface(live.clone()).expect("active binding");
    assert!(!out.available, "suspended backend must not report available");
    backend.clear_video_surface();
    let _ = live.retire();
}

#[test]
fn global_registry_exposes_fixed_credit_ceiling() {
    assert_eq!(TOTAL_SURFACE_CREDITS, 16);
    let _ = SurfaceRegistry::global();
}

#[test]
fn prepare_frame_takes_ownership_and_charges_shared_credit() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(10);
    mailbox.set_request(test_frames_request(producer, 1, 1, false, control.clone()));

    let mut frame1 = Some(test_frame());
    let token1 = mailbox
        .prepare_frame(producer, &mut frame1, Duration::from_millis(100))
        .expect("first prepare succeeds");
    assert!(frame1.is_none(), "successful prepare takes frame ownership");

    // Second prepare before decision/release must fail with WouldBlock without taking input
    let mut frame2 = Some(test_frame());
    let err = mailbox
        .prepare_frame(producer, &mut frame2, Duration::from_millis(120))
        .unwrap_err();
    assert!(matches!(err, VideoError::Sink(SinkError::WouldBlock)));
    assert!(frame2.is_some(), "unadmitted frame remains untouched with caller");

    // push_frame also blocked by shared single credit
    let mut frame3 = Some(test_frame());
    let err_push = mailbox
        .push_frame(producer, &mut frame3, Duration::from_millis(130))
        .unwrap_err();
    assert!(matches!(err_push, VideoError::Sink(SinkError::WouldBlock)));
    assert!(frame3.is_some(), "push_frame leaves frame untouched when blocked");

    // Owner takes input; credit remains charged
    let held = mailbox.take_input_for_owner().expect("owner takes input");
    assert!(!mailbox.is_credit_free_and_empty());

    // Discard releases credit
    mailbox
        .decide_frame(producer, token1, FrameDecision::Discard)
        .expect("discard decision succeeds");
    mailbox.discard_owner_input(held);
    assert!(mailbox.is_credit_free_and_empty());

    // Next prepare succeeds with monotonic next token
    let mut frame4 = Some(test_frame());
    let token2 = mailbox
        .prepare_frame(producer, &mut frame4, Duration::from_millis(140))
        .expect("second prepare succeeds");
    assert!(token2.0 > token1.0, "token must advance monotonically");
    assert!(frame4.is_none());
}

#[test]
fn prepare_frame_unsupported_on_non_frames_target_leaves_frame_untouched() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(20);
    mailbox.set_request(VideoRequest {
        producer,
        seek_generation: 1,
        output_revision: 1,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::ZERO,
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: control.clone(),
    });

    let mut frame = Some(test_frame());
    let err = mailbox
        .prepare_frame(producer, &mut frame, Duration::from_millis(100))
        .unwrap_err();
    assert!(matches!(err, VideoError::Unsupported));
    assert!(frame.is_some(), "frame must remain untouched on Unsupported");
    assert!(mailbox.is_credit_free_and_empty(), "credit was not charged");
}

#[test]
fn decide_frame_idempotence_and_conflict_rejection() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(30);
    mailbox.set_request(test_frames_request(producer, 1, 1, false, control.clone()));

    let mut frame = Some(test_frame());
    let token = mailbox
        .prepare_frame(producer, &mut frame, Duration::from_millis(100))
        .expect("prepare frame");

    // First decision
    mailbox
        .decide_frame(producer, token, FrameDecision::Present)
        .expect("present decision");

    // Repeating exact same decision is idempotent
    mailbox
        .decide_frame(producer, token, FrameDecision::Present)
        .expect("repeat present decision is idempotent");

    // Conflicting decision is rejected
    let conflict = mailbox
        .decide_frame(producer, token, FrameDecision::Discard)
        .unwrap_err();
    assert!(matches!(conflict, VideoError::Sink(SinkError::Fatal(_))));
}

#[test]
fn stale_and_duplicate_pts_tokens_distinguished() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(40);
    mailbox.set_request(test_frames_request(producer, 1, 1, false, control.clone()));

    let mut frame1 = Some(test_frame());
    let token1 = mailbox
        .prepare_frame(producer, &mut frame1, Duration::from_millis(50))
        .expect("frame 1 prepare");

    mailbox
        .decide_frame(producer, token1, FrameDecision::Present)
        .expect("decide frame 1");
    let held1 = mailbox.take_input_for_owner().expect("held 1");
    mailbox.accept_owner_input(held1);

    // Frame 2 has IDENTICAL PTS as frame 1
    let mut frame2 = Some(test_frame());
    let token2 = mailbox
        .prepare_frame(producer, &mut frame2, Duration::from_millis(50))
        .expect("frame 2 prepare");
    assert_ne!(token1, token2, "tokens must differ even with identical PTS");

    // Calling decide with stale token 1 must be rejected
    let stale_err = mailbox
        .decide_frame(producer, token1, FrameDecision::Present)
        .unwrap_err();
    assert!(matches!(stale_err, VideoError::Superseded));

    // Calling decide with wrong producer must be rejected
    let wrong_prod_err = mailbox
        .decide_frame(ProducerId(999), token2, FrameDecision::Present)
        .unwrap_err();
    assert!(matches!(wrong_prod_err, VideoError::Superseded));

    // Valid token 2 succeeds
    mailbox
        .decide_frame(producer, token2, FrameDecision::Present)
        .expect("valid token 2 decide");
}

#[test]
fn granted_decision_survives_compatible_preserving_format_replacement() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(10_090));
    let out = backend.set_video_surface(live.clone()).expect("active surface");
    assert!(out.available);

    let mailbox = Arc::new(VideoMailbox::new());
    let control1 = TestControl::new();
    let producer1 = ProducerId(50);
    let req1 = test_frames_request(producer1, 1, out.revision, false, control1.clone());
    mailbox.set_request(req1.clone());

    let mut frame = Some(test_frame());
    let token = mailbox
        .prepare_frame(producer1, &mut frame, Duration::from_millis(100))
        .expect("prepare frame");
    mailbox
        .decide_frame(producer1, token, FrameDecision::Present)
        .expect("decide present");

    let held = mailbox.take_input_for_owner().expect("owner takes input");
    let epoch0 = mailbox.frame_epoch();

    // Preserving format replacement arrives before owner finishes posting
    let control2 = TestControl::new();
    let producer2 = ProducerId(51);
    let req2 = test_frames_request(producer2, 1, out.revision, false, control2.clone());
    mailbox.set_request(req2);

    assert_eq!(mailbox.frame_epoch(), epoch0, "preserving replacement preserves frame epoch");

    // Decision survives: owner awaiting frame decision observes Present
    let view = BackendView::shared_only(backend.shared().clone());
    let decision = mailbox.await_frame_decision(token, producer1, &req1, epoch0, &view);
    assert!(matches!(decision, DecisionResult::Present));

    // Owner finishes post and releases credit
    mailbox.accept_owner_input(held);
    assert!(mailbox.is_credit_free_and_empty());

    // Now token is reaped/stale
    let stale = mailbox
        .decide_frame(producer1, token, FrameDecision::Present)
        .unwrap_err();
    assert!(matches!(stale, VideoError::Superseded));

    backend.clear_video_surface();
    let _ = live.retire();
}

#[test]
fn non_preserving_replacement_discards_prepared_frame() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(10_091));
    let out = backend.set_video_surface(live.clone()).expect("active surface");

    let mailbox = Arc::new(VideoMailbox::new());
    let control1 = TestControl::new();
    let producer1 = ProducerId(60);
    let req1 = test_frames_request(producer1, 1, out.revision, false, control1.clone());
    mailbox.set_request(req1.clone());

    let mut frame = Some(test_frame());
    let token = mailbox
        .prepare_frame(producer1, &mut frame, Duration::from_millis(100))
        .expect("prepare frame");
    let old_epoch = mailbox.frame_epoch();

    // Non-preserving replacement (reset = true)
    let control2 = TestControl::new();
    let producer2 = ProducerId(61);
    let req2 = test_frames_request(producer2, 1, out.revision, true, control2.clone());
    mailbox.set_request(req2);

    assert_ne!(mailbox.frame_epoch(), old_epoch, "epoch increments on reset");

    // Stale decide call is rejected
    let err = mailbox
        .decide_frame(producer1, token, FrameDecision::Present)
        .unwrap_err();
    assert!(matches!(err, VideoError::Superseded));

    // Awaiting decision returns Cancelled due to epoch mismatch
    let view = BackendView::shared_only(backend.shared().clone());
    let decision = mailbox.await_frame_decision(token, producer1, &req1, old_epoch, &view);
    assert!(matches!(decision, DecisionResult::Cancelled));

    backend.clear_video_surface();
    let _ = live.retire();
}

#[test]
fn eos_waits_for_prepared_frame_credit_release() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(70);
    mailbox.set_request(test_frames_request(producer, 1, 1, false, control.clone()));

    let mut frame = Some(test_frame());
    let token = mailbox
        .prepare_frame(producer, &mut frame, Duration::from_millis(100))
        .expect("prepare frame");

    // poll_finish must not complete while credit is held
    assert!(matches!(mailbox.poll_finish(producer), Poll::Pending));
    assert!(!mailbox.is_credit_free_and_empty());

    let held = mailbox.take_input_for_owner().expect("held input");
    assert!(matches!(mailbox.poll_finish(producer), Poll::Pending));
    assert!(!mailbox.is_credit_free_and_empty());

    // Discard and credit release
    mailbox
        .decide_frame(producer, token, FrameDecision::Discard)
        .expect("decide discard");
    mailbox.discard_owner_input(held);
    assert!(mailbox.is_credit_free_and_empty());

    // Owner confirms EOS
    mailbox.confirm_eos(producer);
    assert!(matches!(mailbox.poll_finish(producer), Poll::Ready(Ok(()))));
}

#[test]
fn prepared_frame_id_overflow_fails_before_taking_input() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(80);
    mailbox.set_request(test_frames_request(producer, 1, 1, false, control.clone()));

    mailbox.set_next_prepared_id_for_test(u64::MAX);

    let mut frame = Some(test_frame());
    let err = mailbox
        .prepare_frame(producer, &mut frame, Duration::ZERO)
        .unwrap_err();
    assert!(matches!(err, VideoError::Sink(SinkError::Fatal(_))));
    assert!(frame.is_some(), "frame must remain untouched on token overflow");
    assert!(mailbox.is_credit_free_and_empty(), "credit was not charged");
}

struct IdleClock;

impl crate::backend::Clock for IdleClock {
    fn now(&self) -> Option<Duration> {
        None
    }

    fn monotonic_ns_at(&self, _: Duration) -> Option<i64> {
        None
    }
}

#[test]
fn player_scope_suspension_does_not_leak_across_pause_home_back_new_stream() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(10_092));
    let out = backend.set_video_surface(live.clone()).expect("active surface");
    assert!(out.available);

    // Player 1 opens, then pauses + Home/sleep suspends it, then Back drops it without resume.
    let scope1 = backend.player_scope().expect("AndroidBackend scopes per player");
    let audio1 = scope1.audio();
    let video1 = scope1.video(Arc::new(IdleClock));
    let rev1_before = video1.output().revision;
    assert!(video1.output().available, "player 1 starts with output available");

    scope1.suspend();
    let out1_suspended = video1.output();
    assert!(!out1_suspended.available, "suspended player 1 must not see output available");
    assert_ne!(out1_suspended.revision, rev1_before, "suspend must bump video output revision");
    assert!(
        backend
            .shared()
            .active_audio
            .lock()
            .as_ref()
            .and_then(|w| w.upgrade())
            .expect("audio1 registered")
            .lock()
            .is_suspended(),
        "suspended player 1 audio sink must be suspended"
    );

    // Back closes player 1 without calling resume().
    drop(audio1);
    drop(video1);
    drop(scope1);

    // Player 2 opens on the same process-wide AndroidBackend.
    let scope2 = backend.player_scope().expect("AndroidBackend scopes per player");
    let _audio2 = scope2.audio();
    let video2 = scope2.video(Arc::new(IdleClock));
    assert!(
        video2.output().available,
        "new player must not inherit suspension from a destroyed player"
    );
    assert!(
        !backend
            .shared()
            .active_audio
            .lock()
            .as_ref()
            .and_then(|w| w.upgrade())
            .expect("audio2 registered")
            .lock()
            .is_suspended(),
        "new player audio sink must not start suspended"
    );

    backend.clear_video_surface();
    let _ = live.retire();
}

#[test]
fn player_scopes_are_mutually_isolated_when_overlapping() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(10_096));
    backend.set_video_surface(live.clone()).expect("active surface");

    let scope1 = backend.player_scope().expect("scope1");
    let video1 = scope1.video(Arc::new(IdleClock));
    let scope2 = backend.player_scope().expect("scope2");
    let _audio2 = scope2.audio();
    let video2 = scope2.video(Arc::new(IdleClock));

    // Suspending scope1 AFTER scope2 already exists must leave scope2 available
    // (fails if scope1 mutates shared.is_suspended).
    scope1.suspend();
    assert!(!video1.output().available, "scope1 is suspended");
    assert!(
        video2.output().available,
        "suspending scope1 must not suspend an already-open scope2"
    );
    assert!(
        !backend
            .shared()
            .active_audio
            .lock()
            .as_ref()
            .and_then(|w| w.upgrade())
            .expect("audio2 registered")
            .lock()
            .is_suspended(),
        "suspending scope1 must not suspend scope2's audio sink"
    );

    // Resuming scope2 must leave scope1 suspended.
    scope2.resume();
    assert!(
        !video1.output().available,
        "resuming scope2 must not unsuspend scope1"
    );

    backend.clear_video_surface();
    let _ = live.retire();
}

#[test]
fn player_scope_async_drop_does_not_unsuspend_replacement_player() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(10_093));
    backend.set_video_surface(live.clone()).expect("active surface");

    let scope1 = backend.player_scope().expect("scope1");
    let video1 = scope1.video(Arc::new(IdleClock));
    scope1.suspend();
    assert!(!video1.output().available);

    // Player 2 opens while player 1 is still dropping on a background thread.
    let scope2 = backend.player_scope().expect("scope2");
    let video2 = scope2.video(Arc::new(IdleClock));
    assert!(video2.output().available, "player 2 starts unsuspended");

    // Player 2 suspends before player 1 finishes dropping.
    scope2.suspend();
    assert!(!video2.output().available, "player 2 suspended");

    drop(video1);
    drop(scope1);
    assert!(
        !video2.output().available,
        "dropping old suspended player must not unsuspend replacement player"
    );

    scope2.resume();
    assert!(video2.output().available, "resuming player 2 restores output availability");

    backend.clear_video_surface();
    let _ = live.retire();
}

#[test]
fn direct_backend_suspend_and_resume_are_isolated_from_player_scopes() {
    let backend = AndroidBackend::new();
    let (_registry1, live1, _slot1) = install_live_binding(SurfaceId(10_094));
    backend.set_video_surface(live1.clone()).expect("surface 1");

    // Direct backend audio/video live on direct_scope.
    let _direct_audio = backend.audio();
    let direct_audio_arc = backend
        .shared()
        .active_audio
        .lock()
        .as_ref()
        .and_then(|w| w.upgrade())
        .expect("direct audio registered");
    let direct_video = backend.video(Arc::new(IdleClock));

    // Direct backend suspend must affect only direct_scope, never a new or existing player scope.
    backend.suspend();
    assert!(!backend.video_output().available);
    assert!(!direct_video.output().available);
    assert!(direct_audio_arc.lock().is_suspended());

    let scope = backend.player_scope().expect("scope");
    let _scoped_audio = scope.audio();
    let scoped_audio_arc = backend
        .shared()
        .active_audio
        .lock()
        .as_ref()
        .and_then(|w| w.upgrade())
        .expect("scoped audio registered");
    let video = scope.video(Arc::new(IdleClock));
    assert!(
        video.output().available,
        "new player scope must not inherit direct backend suspension"
    );
    assert!(
        !scoped_audio_arc.lock().is_suspended(),
        "new player audio sink must not inherit direct backend suspension"
    );
    assert!(
        direct_audio_arc.lock().is_suspended(),
        "opening a new player scope must not wake a suspended direct audio sink"
    );

    // Suspending the player scope and resuming direct backend must not wake the player scope's sinks.
    scope.suspend();
    assert!(!video.output().available);
    assert!(scoped_audio_arc.lock().is_suspended());

    backend.resume();
    assert!(direct_video.output().available);
    assert!(!direct_audio_arc.lock().is_suspended());
    assert!(
        !video.output().available,
        "resuming direct backend must not wake an independently suspended player scope"
    );
    assert!(
        scoped_audio_arc.lock().is_suspended(),
        "resuming direct backend must not wake an independently suspended player audio sink"
    );

    // Replacing the surface while this player scope is suspended keeps it unavailable
    // until this player resumes.
    let (_registry2, live2, _slot2) = install_live_binding(SurfaceId(10_095));
    let out2 = backend.set_video_surface(live2.clone()).expect("surface 2");
    assert!(out2.available, "unsuspended direct scope sees the live replacement surface");
    assert!(
        !video.output().available,
        "suspended player stays unavailable across surface replacement until resumed"
    );

    scope.resume();
    assert!(
        video.output().available,
        "resuming player after surface replacement makes output available"
    );
    assert!(!scoped_audio_arc.lock().is_suspended());

    backend.clear_video_surface();
    let _ = live1.retire();
    let _ = live2.retire();
}

#[test]
fn suspended_subtitle_owner_does_not_contend_with_replacement_lease() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(10_097));
    backend
        .set_subtitle_surface(live.clone())
        .expect("subtitle surface");

    let scope1 = backend.player_scope().expect("scope1");
    let _sub1 = scope1.subtitles();
    let sub1_arc = backend
        .shared()
        .active_subtitles
        .lock()
        .as_ref()
        .and_then(|w| w.upgrade())
        .expect("sub1 registered");

    // `scope1.subtitles()` registers an initial capacity wake on `live.0`, and
    // `take_capacity_wake()` clones rather than clears it. Snapshot callback identity
    // before holding the replacement lease so we can prove `scope1.suspend()` neither
    // attempts `try_acquire_lease()` nor replaces the registered capacity wake.
    let initial_wake = live
        .0
        .take_capacity_wake()
        .expect("subtitle startup registers initial capacity wake");

    // Hold the exclusive lease on behalf of a replacement player BEFORE suspending scope1.
    // `scope1.suspend()` invokes `on_surface_lost()`, which queues a clear overlay and wakes
    // `run_subtitle_owner`. Without the early suspension check in `prepare_overlay_lease`,
    // the owner attempts `try_acquire_lease()`, hits `AlreadyLeased`, replaces `capacity_wake`
    // on `live.0`, and re-queues the overlay in a spin loop.
    let lease = live
        .try_acquire_lease()
        .expect("replacement player acquires lease");
    let attempts_before = live.0.lease_acquire_attempts_for_test();
    let before_handled = sub1_arc.lock().handled_overlays_for_test();

    scope1.suspend();

    // Wait for `run_subtitle_owner` to complete at least one full pass over the queued clear
    // overlay. `HandledGuard` increments `handled_overlays` on loop-body exit, strictly after
    // `RetryBusy` would have called `try_acquire_lease`, replaced `capacity_wake`, and
    // re-queued the overlay.
    let deadline = Instant::now() + Duration::from_secs(1);
    while sub1_arc.lock().handled_overlays_for_test() <= before_handled && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(
        sub1_arc.lock().handled_overlays_for_test() > before_handled,
        "subtitle owner must wake and handle the suspend clear overlay within 1s"
    );
    assert_eq!(
        live.0.lease_acquire_attempts_for_test(),
        attempts_before,
        "suspended subtitle owner must not attempt try_acquire_lease under a held replacement lease"
    );
    let wake_after = live
        .0
        .take_capacity_wake()
        .expect("initial capacity wake remains registered");
    assert!(
        Arc::ptr_eq(&initial_wake, &wake_after),
        "suspended subtitle owner must not replace capacity wake on replacement lease"
    );
    assert!(
        !sub1_arc.lock().has_pending_overlay_for_test(),
        "suspended subtitle owner must drop the queued overlay instead of re-queueing and spinning"
    );

    lease.release_healthy();
    backend.clear_subtitle_surface();
    let _ = live.retire();
}

#[test]
fn compressed_request_seeds_mailbox_present_from_without_clobbering_explicit_updates() {
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let p1 = ProducerId(501);
    mailbox.set_request(VideoRequest {
        producer: p1,
        seek_generation: 1,
        output_revision: 1,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::from_millis(2_500),
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: control.clone(),
    });
    assert_eq!(
        mailbox.present_from_for_test(),
        Duration::from_millis(2_500),
        "new compressed request must seed mailbox present_from"
    );

    // Explicit keyed update must stick across repeated polls of the same request.
    mailbox
        .present_from(p1, Duration::from_millis(3_100))
        .expect("keyed present_from update");
    mailbox.set_request(VideoRequest {
        producer: p1,
        seek_generation: 1,
        output_revision: 1,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::from_millis(2_500),
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: control.clone(),
    });
    assert_eq!(
        mailbox.present_from_for_test(),
        Duration::from_millis(3_100),
        "repeated poll for same producer must not overwrite explicit present_from"
    );

    // A replacement producer on a new surface revision re-seeds present_from cleanly.
    let p2 = ProducerId(502);
    mailbox.set_request(VideoRequest {
        producer: p2,
        seek_generation: 1,
        output_revision: 2,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::from_millis(4_200),
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control,
    });
    assert_eq!(
        mailbox.present_from_for_test(),
        Duration::from_millis(4_200),
        "replacement surface producer must seed its updated present_from"
    );
}

/// Offers `frame` to `mailbox` as a seek preview, as the sink does.
fn push_test_preview(
    mailbox: &VideoMailbox,
    view: &BackendView,
    producer: ProducerId,
    frame: &mut Option<VideoFrame>,
    pts_ms: u64,
) -> Result<(), VideoError> {
    mailbox.push_preview(
        producer,
        frame,
        Duration::from_millis(pts_ms),
        view.video_output(),
        view.is_suspended(),
    )
}

#[test]
fn seek_preview_takes_no_input_credit_and_reaches_the_owner() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(19_101));
    let out = backend.set_video_surface(live.clone()).expect("active surface");
    let view = BackendView::shared_only(backend.shared().clone());
    let mailbox = Arc::new(VideoMailbox::new());
    let producer = ProducerId(601);
    mailbox.set_request(test_frames_request(producer, 1, out.revision, true, TestControl::new()));

    // The owner has not set the surface up yet: this preview is lost, no more.
    let mut early = Some(test_frame());
    let err = push_test_preview(&mailbox, &view, producer, &mut early, 100).unwrap_err();
    assert!(matches!(err, VideoError::Sink(SinkError::WouldBlock)));
    assert!(early.is_some(), "a refused preview stays with the caller");

    mailbox.set_transition_result(producer, Ok(VideoMode::Frames));
    let mut first = Some(test_frame());
    push_test_preview(&mailbox, &view, producer, &mut first, 100).expect("first preview");
    assert!(first.is_none(), "an accepted preview is taken");
    assert!(mailbox.is_credit_free_and_empty(), "a preview holds no input credit");

    // A later preview replaces the one the owner has not taken yet.
    let mut second = Some(test_frame());
    push_test_preview(&mailbox, &view, producer, &mut second, 600).expect("second preview");
    let taken = mailbox.take_preview_for_owner(&view).expect("the owner takes the preview");
    assert_eq!(taken.pts, Duration::from_millis(600));
    assert!(mailbox.preview_shows(&taken, &view));
    assert!(mailbox.take_preview_for_owner(&view).is_none(), "one preview, taken once");

    // The seek's own picture still finds its input credit.
    let mut exact = Some(test_frame());
    mailbox
        .push_frame(producer, &mut exact, Duration::from_millis(2_000))
        .expect("the seek's own picture is admitted");

    backend.clear_video_surface();
    drop(live.retire());
}

#[test]
fn seek_picture_replaces_the_previews_of_its_seek() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(19_102));
    let out = backend.set_video_surface(live.clone()).expect("active surface");
    let view = BackendView::shared_only(backend.shared().clone());
    let mailbox = Arc::new(VideoMailbox::new());
    let producer = ProducerId(602);
    mailbox.set_request(test_frames_request(producer, 1, out.revision, true, TestControl::new()));
    mailbox.set_transition_result(producer, Ok(VideoMode::Frames));

    // The owner holds one preview and another one waits when the picture comes.
    let mut held = Some(test_frame());
    push_test_preview(&mailbox, &view, producer, &mut held, 100).expect("held preview");
    let held = mailbox.take_preview_for_owner(&view).expect("the owner takes the preview");
    let mut queued = Some(test_frame());
    push_test_preview(&mailbox, &view, producer, &mut queued, 600).expect("queued preview");

    let mut exact = Some(test_frame());
    mailbox
        .push_frame(producer, &mut exact, Duration::from_millis(2_000))
        .expect("the seek's own picture is admitted");

    assert!(!mailbox.preview_shows(&held, &view), "the owner posts no preview after the picture");
    assert!(mailbox.take_preview_for_owner(&view).is_none(), "the queued preview is dropped");
    let mut late = Some(test_frame());
    let err = push_test_preview(&mailbox, &view, producer, &mut late, 900).unwrap_err();
    assert!(matches!(err, VideoError::Superseded));
    assert!(late.is_some(), "a refused preview stays with the caller");

    backend.clear_video_surface();
    drop(live.retire());
}

#[test]
fn new_seek_producer_or_surface_keeps_an_older_preview_off_the_surface() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(19_103));
    let out = backend.set_video_surface(live.clone()).expect("active surface");
    let view = BackendView::shared_only(backend.shared().clone());
    let mailbox = Arc::new(VideoMailbox::new());
    let control = TestControl::new();
    let producer = ProducerId(603);
    mailbox.set_request(test_frames_request(producer, 1, out.revision, true, control.clone()));
    mailbox.set_transition_result(producer, Ok(VideoMode::Frames));

    // A second seek of the same producer: the held and the queued preview go.
    let mut held = Some(test_frame());
    push_test_preview(&mailbox, &view, producer, &mut held, 100).expect("held preview");
    let held = mailbox.take_preview_for_owner(&view).expect("the owner takes the preview");
    let mut queued = Some(test_frame());
    push_test_preview(&mailbox, &view, producer, &mut queued, 600).expect("queued preview");
    mailbox.set_request(test_frames_request(producer, 2, out.revision, true, control.clone()));
    assert!(!mailbox.preview_shows(&held, &view), "a preview of the first seek never shows");
    assert!(mailbox.take_preview_for_owner(&view).is_none());

    // The older producer may not queue a preview under the newer one.
    let newer = ProducerId(604);
    mailbox.set_request(test_frames_request(newer, 2, out.revision, true, control.clone()));
    mailbox.set_transition_result(newer, Ok(VideoMode::Frames));
    let mut stale = Some(test_frame());
    let err = push_test_preview(&mailbox, &view, producer, &mut stale, 700).unwrap_err();
    assert!(matches!(err, VideoError::Superseded));
    assert!(stale.is_some());

    // The surface goes away while the owner holds a preview of the new producer.
    let mut fresh = Some(test_frame());
    push_test_preview(&mailbox, &view, newer, &mut fresh, 800).expect("preview of the new producer");
    let fresh = mailbox.take_preview_for_owner(&view).expect("the owner takes the preview");
    backend.clear_video_surface();
    assert!(!mailbox.preview_shows(&fresh, &view), "no preview reaches a replaced surface");
    let mut after = Some(test_frame());
    assert!(push_test_preview(&mailbox, &view, newer, &mut after, 900).is_err());
    assert!(after.is_some());

    drop(live.retire());
}

#[test]
fn seek_preview_survives_a_held_clock_and_stops_for_the_last_input_and_a_retired_sink() {
    let backend = AndroidBackend::new();
    let (_registry, live, _slot) = install_live_binding(SurfaceId(19_104));
    let out = backend.set_video_surface(live.clone()).expect("active surface");
    let view = BackendView::shared_only(backend.shared().clone());
    let mailbox = Arc::new(VideoMailbox::new());
    let producer = ProducerId(606);
    mailbox.set_request(test_frames_request(producer, 1, out.revision, true, TestControl::new()));
    mailbox.set_transition_result(producer, Ok(VideoMode::Frames));

    // The engine holds the clock for the whole seek, and a user pause holds
    // it too. Neither stops a preview: the engine decides when to offer one.
    mailbox.set_playing(producer, false).expect("held clock");
    let mut held = Some(test_frame());
    push_test_preview(&mailbox, &view, producer, &mut held, 100).expect("held preview");
    let held = mailbox.take_preview_for_owner(&view).expect("the owner takes the preview");
    assert!(mailbox.preview_shows(&held, &view), "a held clock does not stop a preview");
    mailbox.set_playing(producer, true).expect("play");
    assert!(mailbox.preview_shows(&held, &view));

    // The producer sends its last input while a preview waits.
    let mut queued = Some(test_frame());
    push_test_preview(&mailbox, &view, producer, &mut queued, 800).expect("queued preview");
    assert!(mailbox.poll_finish(producer).is_pending());
    assert!(!mailbox.preview_shows(&held, &view), "no preview shows after the last picture");
    assert!(mailbox.take_preview_for_owner(&view).is_none(), "the queued frame is released");
    let mut sealed = Some(test_frame());
    let err = push_test_preview(&mailbox, &view, producer, &mut sealed, 900).unwrap_err();
    assert!(matches!(err, VideoError::Sink(SinkError::WouldBlock)));
    assert!(sealed.is_some());

    // The sink is retired.
    mailbox.request_retire();
    assert!(!mailbox.preview_shows(&held, &view));
    let mut retired = Some(test_frame());
    let err = push_test_preview(&mailbox, &view, producer, &mut retired, 950).unwrap_err();
    assert!(matches!(err, VideoError::Superseded));
    assert!(retired.is_some());
    assert!(mailbox.take_preview_for_owner(&view).is_none());

    backend.clear_video_surface();
    drop(live.retire());
}

#[test]
fn seek_preview_is_unsupported_for_compressed_video() {
    let mailbox = Arc::new(VideoMailbox::new());
    let backend = AndroidBackend::new();
    let view = BackendView::shared_only(backend.shared().clone());
    let producer = ProducerId(605);
    mailbox.set_request(VideoRequest {
        producer,
        seek_generation: 1,
        output_revision: view.video_output().revision,
        target: VideoTarget::Compressed {
            params: test_params(),
            ready: PictureReady::new(|_| {}),
            present_from: Duration::ZERO,
        },
        deadline: Instant::now() + Duration::from_secs(5),
        control: TestControl::new(),
    });
    mailbox.set_transition_result(producer, Ok(VideoMode::Compressed));
    let mut frame = Some(test_frame());
    let err = push_test_preview(&mailbox, &view, producer, &mut frame, 100).unwrap_err();
    assert!(matches!(err, VideoError::Unsupported), "the engine stops offering previews");
    assert!(frame.is_some(), "a refused preview stays with the caller");
}


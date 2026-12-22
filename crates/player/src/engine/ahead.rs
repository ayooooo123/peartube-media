//! Use a presentation wait to run the next software receive or feed.
//! Only one step can be outstanding. The pump takes its decoder back
//! before servicing control, including output changes and seeks.

use super::*;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

type Call<T> = std::thread::Result<oxideav_core::Result<T>>;
type Work = (Box<dyn Decoder>, u64);

enum Step {
    Output(Call<DecodedFrame>),
    Input(QueuedPacket, Call<()>),
    Idle,
}

struct Worker {
    submit: SyncSender<Work>,
    results: Receiver<(Box<dyn Decoder>, Step)>,
}

impl Worker {
    fn start(lane: Arc<Lane>) -> std::io::Result<Self> {
        let (submit, jobs) = sync_channel::<Work>(1);
        let (results_tx, results) = sync_channel(1);
        std::thread::Builder::new()
            .name("video-ahead".into())
            .spawn(move || {
                while let Ok((mut decoder, generation)) = jobs.recv() {
                    let next = step(decoder.as_mut(), &lane, generation);
                    if results_tx.send((decoder, next)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { submit, results })
    }
}

fn step(decoder: &mut dyn Decoder, lane: &Lane, generation: u64) -> Step {
    // Observe ready frames and parameter changes before feeding any more input.
    match std::panic::catch_unwind(AssertUnwindSafe(|| decoder.receive_decoded())) {
        Ok(Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof)) => {}
        received => return Step::Output(received),
    }
    let next = {
        let mut packets = lane.queue.lock();
        if lane.seek_gen.load(Ordering::SeqCst) != generation
            || packets
                .front()
                .is_none_or(|p| p.packet.stream_index == u32::MAX)
        {
            return Step::Idle;
        }
        packets.pop_front().expect("data packet at head")
    };
    let sent = std::panic::catch_unwind(AssertUnwindSafe(|| decoder.send_packet(&next.packet)));
    Step::Input(next, sent)
}

#[derive(Default)]
pub(super) struct Ahead {
    worker: Option<Worker>,
    disabled: bool,
    pub(super) attempted: bool,
    pub(super) output: Option<Call<DecodedFrame>>,
    sent: Option<Call<()>>,
}

impl Ahead {
    pub(super) fn clear(&mut self) {
        self.attempted = false;
        self.output = None;
        self.sent = None;
    }
}

impl VideoSession {
    pub(super) fn start_ahead(&mut self, lane: &Arc<Lane>, shared: &SharedState) -> bool {
        if !self.first_picture_reported
            || self.sink_running != Some(true)
            || self.sw_decoder.is_none()
            || self.target_compressed
            || self.fel_composer.is_some()
            || self.need_keyframe
            || self.lane_eof
            || self.retained_packet.is_some()
            || !self.replay_queue.is_empty()
            || self.replay_present_from.is_some()
            || self.seek_generation != self.shown_seek
            || self.parallel_preroll
            || self.scrub.preview.is_some()
            || self.pending_format_change.is_some()
            || self.ahead.attempted
            || self.ahead.disabled
            || !matches!(
                self.params.codec_id.as_str(),
                "h264" | "h265" | "hevc" | "av1"
            )
        {
            return false;
        }
        let Some(frame) = self.retained_frame.as_ref() else {
            return false;
        };
        let Some(now) = shared.master.now() else {
            return false;
        };
        if frame.pts.saturating_sub(now) < Duration::from_millis(1)
            || shared.seek_gen.load(Ordering::SeqCst) != self.seek_generation
        {
            return false;
        }
        if self.ahead.worker.is_none() {
            let Ok(worker) = Worker::start(lane.clone()) else {
                self.ahead.disabled = true;
                return false;
            };
            self.ahead.worker = Some(worker);
        }
        let work = (self.sw_decoder.take().unwrap(), self.seek_generation);
        let worker = self.ahead.worker.as_ref().unwrap();
        if let Err(err) = worker.submit.send(work) {
            let (decoder, _) = err.0;
            self.sw_decoder = Some(decoder);
            self.ahead.disabled = true;
            return false;
        }
        self.ahead.attempted = true;
        true
    }

    pub(super) fn finish_ahead(
        &mut self,
        shared: &SharedState,
        stream: &StreamInfo,
        demux_cv: &Condvar,
    ) -> Result<(), ()> {
        let reply = self.ahead.worker.as_ref().unwrap().results.recv();
        if self.control.cancelled(self.producer, self.seek_generation) {
            if let Ok((decoder, _)) = reply {
                self.sw_decoder = Some(decoder);
            }
            return Ok(());
        }
        let Ok((decoder, step)) = reply else {
            set_error(shared, "software decoder worker stopped".into());
            return Err(());
        };
        self.sw_decoder = Some(decoder);
        match step {
            Step::Idle => {}
            Step::Output(output) => self.ahead.output = Some(output),
            Step::Input(next, result) => {
                demux_cv.notify_one();
                self.note_input(&next.packet);
                self.packet_pts_seed = next.packet.pts;
                self.gop_cache.record(Cow::Owned(next), stream.time_base);
                self.ahead.sent = Some(result);
            }
        }
        Ok(())
    }

    // Do not let a later packet's refusal or panic retire the stream while
    // the sink is still trying to present the preceding picture.
    pub(super) fn resolve_ahead(&mut self, shared: &SharedState) -> Result<(), ()> {
        if let Some(result) = self.ahead.sent.take()
            && !self.control.cancelled(self.producer, self.seek_generation)
        {
            self.sent_packet(shared, result)?;
        }
        Ok(())
    }

    pub(super) fn note_input(&mut self, packet: &Packet) {
        if let Some(end) = packet_end_secs(packet) {
            self.last_end = self.last_end.max(Duration::from_secs_f64(end.max(0.0)));
        }
        self.frame_clock.note_duration(packet.duration);
    }

    /// Drop one damaged packet but retire the stream on three consecutive refusals.
    pub(super) fn sent_packet(
        &mut self,
        shared: &SharedState,
        result: Call<()>,
    ) -> Result<bool, ()> {
        match result {
            Ok(Ok(())) => {
                self.need_keyframe = false;
                self.refused_packets = 0;
                Ok(true)
            }
            Ok(Err(e)) => {
                self.scrub = scrub::Cache::default();
                self.refused_packets += 1;
                if self.refused_packets >= 3 {
                    retire_video(
                        shared,
                        format!("video decoder refused 3 packets in a row: {e}"),
                    );
                    return Err(());
                }
                Ok(false)
            }
            Err(_) => {
                set_error(shared, "video decoder send_packet panicked".into());
                Err(())
            }
        }
    }
}

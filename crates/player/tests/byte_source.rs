//! End-to-end `Player::open_source` tests using `ByteSource` directly (no HTTP or files).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use player::{ByteSource, Headless, Player, PlayerOptions};

fn make_pcm_wav(sample_rate: u32, channels: u16, num_frames: u32) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_bytes = num_frames * u32::from(block_align);
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity((44 + data_bytes) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..num_frames {
        let phase = (i as f32) * 440.0 * std::f32::consts::TAU / (sample_rate as f32);
        let sample = (phase.sin() * 8000.0) as i16;
        for _ in 0..channels {
            out.extend_from_slice(&sample.to_le_bytes());
        }
    }
    out
}

struct VecByteSource {
    bytes: Vec<u8>,
    ext: Option<String>,
}

impl ByteSource for VecByteSource {
    fn size(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = usize::try_from(offset).unwrap_or(self.bytes.len());
        if start >= self.bytes.len() {
            return Ok(0);
        }
        let take = buf.len().min(self.bytes.len() - start);
        buf[..take].copy_from_slice(&self.bytes[start..start + take]);
        Ok(take)
    }

    fn extension_hint(&self) -> Option<&str> {
        self.ext.as_deref()
    }
}

#[test]
fn open_source_plays_wav_to_end_without_http() {
    let wav = make_pcm_wav(44_100, 2, 11_025); // 0.25 s stereo PCM
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: wav,
        ext: Some("wav".into()),
    });
    let backend = Headless::new();
    let ctx = Arc::new(codecs::context());
    let player = Player::open_source(src, backend.clone(), ctx, PlayerOptions::default(), |_| {});
    let final_state = player.wait();
    assert!(
        final_state.error.is_none(),
        "unexpected error: {:?}",
        final_state.error
    );
    assert!(final_state.ended, "expected WAV ByteSource to play to end");
    assert!(
        !backend.capture().audio.is_empty(),
        "expected decoded audio output from ByteSource"
    );
}

struct BlockingProbeSource {
    state: Mutex<(bool, bool, bool)>, // (entered, cancelled, exited)
    cv: Condvar,
    cancels: AtomicUsize,
}

impl ByteSource for BlockingProbeSource {
    fn size(&self) -> Option<u64> {
        Some(4 * 1024 * 1024)
    }

    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> std::io::Result<usize> {
        let mut st = self.state.lock();
        st.0 = true;
        self.cv.notify_all();
        while !st.1 {
            self.cv.wait(&mut st);
        }
        st.2 = true;
        Err(std::io::Error::other("cancelled"))
    }

    fn cancel(&self) {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        let mut st = self.state.lock();
        st.1 = true;
        self.cv.notify_all();
    }
}

#[test]
fn open_source_drop_cancels_blocked_probe_immediately() {
    let src = Arc::new(BlockingProbeSource {
        state: Mutex::new((false, false, false)),
        cv: Condvar::new(),
        cancels: AtomicUsize::new(0),
    });
    let backend = Headless::new();
    let ctx = Arc::new(codecs::context());
    let player = Player::open_source(
        Arc::clone(&src) as Arc<dyn ByteSource>,
        backend,
        ctx,
        PlayerOptions::default(),
        |_| {},
    );

    // Wait until the read-ahead worker enters `read_at`.
    {
        let mut st = src.state.lock();
        while !st.0 {
            src.cv.wait(&mut st);
        }
    }

    let t0 = Instant::now();
    drop(player);
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "dropping Player::open_source must cancel blocked probe promptly"
    );
    assert!(src.cancels.load(Ordering::SeqCst) >= 1);
    assert!(
        src.state.lock().2,
        "read-ahead thread must exit before Player::drop returns"
    );
}

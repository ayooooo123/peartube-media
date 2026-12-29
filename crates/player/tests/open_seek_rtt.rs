//! How many round trips and how much wall time opening a file and seeking in
//! it cost over a source with network latency, as a P2P `ByteSource` has.
//!
//! `PT_RTT_FILES=a.mkv,b.mp4 cargo test -p player --test open_seek_rtt -- --ignored --nocapture`
//!
//! Every request waits `RTT`, then its bytes cross one shared link at
//! `PT_RTT_BW` bytes/s (default 5 MB/s; `0` for no bandwidth limit, where
//! wall time divided by `RTT` counts the round trips the reader waited on).
//! The source allows [`ByteSource::concurrent_reads`]; `PT_RTT_SERIAL=1`
//! measures one that does not.

use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use oxideav_core::{Error, MediaType, ProbeData};
use player::source::ReadAheadSource;
use player::{mkv_meta, ByteSource};

const RTT: Duration = Duration::from_millis(80);

struct SlowSource {
    bytes: Vec<u8>,
    /// Bytes/s of the link all requests share, `None` for no limit.
    bandwidth: Option<f64>,
    concurrent: bool,
    /// When the link finishes the bytes already sent on it.
    link_free: Mutex<Instant>,
    calls: AtomicU64,
    read: AtomicU64,
}

impl ByteSource for SlowSource {
    fn size(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }

    fn concurrent_reads(&self) -> bool {
        self.concurrent
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = (offset as usize).min(self.bytes.len());
        let n = buf.len().min(self.bytes.len() - start);
        let arrive = Instant::now() + RTT;
        let done = match self.bandwidth {
            Some(bw) => {
                let mut link = self.link_free.lock().unwrap();
                *link = (*link).max(arrive) + Duration::from_secs_f64(n as f64 / bw);
                *link
            }
            None => arrive,
        };
        std::thread::sleep(done.saturating_duration_since(Instant::now()));
        buf[..n].copy_from_slice(&self.bytes[start..start + n]);
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

struct Phase<'a> {
    src: &'a SlowSource,
    at: Instant,
    calls: u64,
    read: u64,
}

impl<'a> Phase<'a> {
    fn new(src: &'a SlowSource) -> Self {
        Phase { src, at: Instant::now(), calls: src.calls.load(Ordering::Relaxed), read: src.read.load(Ordering::Relaxed) }
    }

    fn report(self, name: &str) -> Phase<'a> {
        let calls = self.src.calls.load(Ordering::Relaxed) - self.calls;
        let read = self.src.read.load(Ordering::Relaxed) - self.read;
        let ms = self.at.elapsed().as_secs_f64() * 1e3;
        eprintln!(
            "  {name:<12} {ms:>7.0} ms {:>5.1} RTT {calls:>4} requests {:>7} KiB",
            ms / RTT.as_secs_f64() / 1e3,
            read / 1024
        );
        Phase::new(self.src)
    }
}

#[test]
#[ignore]
fn open_and_seek_round_trips() {
    let ctx = codecs::context();
    let bandwidth = std::env::var("PT_RTT_BW").map_or(5.0e6, |v| v.parse::<f64>().unwrap());
    let bandwidth = (bandwidth > 0.0).then_some(bandwidth);
    let concurrent = std::env::var("PT_RTT_SERIAL").map_or(true, |v| v != "1");
    for path in std::env::var("PT_RTT_FILES").expect("PT_RTT_FILES").split(',') {
        let bytes = std::fs::read(path).unwrap();
        eprintln!("{path} ({} KiB)", bytes.len() / 1024);
        let src = Arc::new(SlowSource {
            bytes,
            bandwidth,
            concurrent,
            link_free: Mutex::new(Instant::now()),
            calls: AtomicU64::new(0),
            read: AtomicU64::new(0),
        });
        let total = Phase::new(&src);
        let mut phase = Phase::new(&src);
        let mut source = ReadAheadSource::from_byte_source(Arc::clone(&src) as Arc<dyn ByteSource>);

        // As the engine's probe_container: fill 256 KiB, rewind.
        let mut probe = vec![0u8; 256 * 1024];
        let mut n = 0;
        while n < probe.len() {
            match source.read(&mut probe[n..]).unwrap() {
                0 => break,
                read => n += read,
            }
        }
        source.seek(SeekFrom::Start(0)).unwrap();
        let ext = path.rsplit('.').next();
        let format = ctx.containers.probe_candidates(&ProbeData { buf: &probe[..n], ext })[0].name.to_string();
        phase = phase.report("probe");

        let input = Box::new(std::io::BufReader::with_capacity(64 * 1024, source));
        let mut demux = if format == "matroska" || format == "webm" {
            mkv_meta::open_mkv_enriched(input, &ctx.codecs).unwrap().0
        } else {
            ctx.containers.open_demuxer(&format, input, &ctx.codecs).unwrap()
        };
        phase = phase.report("open");

        let video = demux.streams().iter().find(|s| s.params.media_type == MediaType::Video).unwrap().clone();
        loop {
            match demux.next_packet() {
                Ok(p) if p.stream_index == video.index => break,
                Ok(_) => {}
                Err(e) => panic!("{e}"),
            }
        }
        phase = phase.report("first video");

        let micros = demux.duration_micros().expect("duration");
        let tb = video.time_base;
        for frac in [0.5, 0.9, 0.2] {
            let secs = micros as f64 / 1e6 * frac;
            let pts = (secs * tb.0.den as f64 / tb.0.num as f64) as i64;
            demux.seek_to(video.index, pts).unwrap();
            loop {
                match demux.next_packet() {
                    Ok(p) if p.stream_index == video.index => break,
                    Ok(_) => {}
                    Err(Error::Eof) => break,
                    Err(e) => panic!("{e}"),
                }
            }
            phase = phase.report(&format!("seek {:.0}%", frac * 100.0));
        }
        drop(phase);
        total.report("TOTAL");
    }
}

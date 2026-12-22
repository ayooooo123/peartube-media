//! A log line for each decoder input and output buffer, off by default.
//!
//! `adb shell setprop debug.peartube.video 1` turns it on for the next decoder
//! that opens. It names no title, path or address. Compare the times with the
//! log of the decoder component, which uses the same microseconds.

use std::collections::BTreeSet;
use std::fmt::Write;

use crate::headers::codec::{Framing, extract_nals};

/// The decoder's work since it opened or was last flushed.
#[derive(Debug, Default)]
pub(crate) struct Trace {
    inputs: u64,
    outputs: u64,
    lost: u64,
    waiting: BTreeSet<u64>,
}

impl Trace {
    /// One picture buffer: `packet` bytes came from the file, `data` went to
    /// the decoder, and `reply` is what the decoder said.
    pub(crate) fn input(
        &mut self,
        us: u64,
        packet: usize,
        data: &[u8],
        flags: u32,
        hevc: bool,
        reply: &str,
    ) -> String {
        self.inputs += 1;
        let mut line = format!(
            "in n={} us={us} packet={packet} bytes={} flags={flags}",
            self.inputs,
            data.len()
        );
        if hevc {
            for (index, nal) in extract_nals(data, Framing::AnnexB).iter().enumerate() {
                let separator = if index == 0 { " nals=" } else { "," };
                let _ = write!(line, "{separator}{}", (nal[0] >> 1) & 0x3F);
            }
        }
        let _ = write!(line, " reply={reply}");
        if !self.waiting.insert(us) {
            line.push_str(" SAME-TIME");
        }
        line
    }

    /// One picture back from the decoder. It gives pictures in display order,
    /// so an earlier one that still waits is lost.
    pub(crate) fn output(&mut self, us: u64, action: &str, due_ms: Option<i64>) -> String {
        self.outputs += 1;
        let known = self.waiting.remove(&us);
        let later = self.waiting.split_off(&us);
        let lost = std::mem::replace(&mut self.waiting, later);
        self.lost += lost.len() as u64;
        let mut line = format!("out n={} us={us} {action}", self.outputs);
        if let Some(due_ms) = due_ms {
            let _ = write!(line, " due_ms={due_ms}");
        }
        let _ = write!(line, " waiting={} lost={}", self.waiting.len(), self.lost);
        for us in lost {
            let _ = write!(line, " LOST={us}");
        }
        if !known {
            line.push_str(" UNKNOWN");
        }
        line
    }

    /// A flush drops all pictures in the decoder; they are not lost.
    pub(crate) fn flush(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_that_never_comes_back_is_named_once() {
        let mut trace = Trace::default();
        for us in [16, 125_000, 42_000, 83_000] {
            trace.input(us, 9, &[], 0, false, "ok");
        }
        assert_eq!(trace.output(16, "show", Some(12)), "out n=1 us=16 show due_ms=12 waiting=3 lost=0");
        assert_eq!(
            trace.output(83_000, "late", Some(-70)),
            "out n=2 us=83000 late due_ms=-70 waiting=1 lost=1 LOST=42000"
        );
        assert_eq!(trace.output(125_000, "early", None), "out n=3 us=125000 early waiting=0 lost=1");
        assert_eq!(
            trace.output(42_000, "show", None),
            "out n=4 us=42000 show waiting=0 lost=1 UNKNOWN"
        );
    }

    #[test]
    fn an_input_line_shows_the_nal_units_the_decoder_got() {
        let mut trace = Trace::default();
        let data = [0, 0, 0, 1, 32 << 1, 1, 5, 0, 0, 0, 1, 20 << 1, 1, 5, 0, 0, 0, 1, 62 << 1, 1, 5];
        assert_eq!(
            trace.input(16, 90, &data, 1, true, "ok"),
            "in n=1 us=16 packet=90 bytes=21 flags=1 nals=32,20,62 reply=ok"
        );
        assert_eq!(
            trace.input(16, 90, &[], 0, false, "ok"),
            "in n=2 us=16 packet=90 bytes=0 flags=0 reply=ok SAME-TIME"
        );
    }
}

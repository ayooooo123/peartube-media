//! Optional native software decoders. Register before `codecs::register_all`
//! to keep the player's demux, clock, seek and sink paths but use libavcodec
//! for H.264 and HEVC, and its libdav1d wrapper for AV1.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};

use oxideav_core::{
    CodecCapabilities, CodecId, CodecInfo, CodecParameters, ColorPrimaries, ColorRange,
    ColorSignal, DecodedFrame, Decoder, Error, Frame, MatrixCoefficients, Packet, PixelFormat,
    Result, RuntimeContext, TransferCharacteristics, VideoPicture,
};

/// Prefer the native CPU implementation for these codec IDs. Other codecs
/// and all tag and container registrations are left to the host.
pub fn register(ctx: &mut RuntimeContext) {
    for (id, name) in [
        ("av1", "av1_libdav1d"),
        ("h264", "h264_avcodec"),
        ("hevc", "hevc_avcodec"),
        ("h265", "h265_avcodec"),
    ] {
        ctx.codecs.register(
            CodecInfo::new(CodecId::new(id))
                .capabilities(CodecCapabilities::video(name))
                .decoder(open),
        );
    }
}

#[repr(C)]
struct Picture {
    format: *const c_char,
    pts: i64,
    width: c_int,
    height: c_int,
    lines: [c_int; 4],
    strides: [c_int; 4],
    data: [*const u8; 4],
    buffers: [*mut c_void; 4],
    rows: [usize; 4],
    planes: usize,
    retained: usize,
    range: u8,
    primaries: u8,
    transfer: u8,
    matrix: u8,
}

unsafe extern "C" {
    fn pt_av_open(
        out: *mut *mut c_void,
        name: *const c_char,
        extra: *const u8,
        len: usize,
        width: c_int,
        height: c_int,
        pixels: i64,
    ) -> c_int;
    fn pt_av_free(d: *mut c_void);
    fn pt_av_send(
        d: *mut c_void,
        data: *const u8,
        len: usize,
        pts: i64,
        dts: i64,
        duration: i64,
        key: c_int,
        corrupt: c_int,
        discard: c_int,
    ) -> c_int;
    fn pt_av_receive(d: *mut c_void, out: *mut Picture) -> c_int;
    fn pt_av_release(picture: *mut Picture);
    fn pt_av_reset(d: *mut c_void);
    fn av_strerror(err: c_int, buf: *mut c_char, len: usize) -> c_int;
}

// SAFETY: the moved AVBufferRefs keep the immutable, decoded pixels alive
// independently of the decoder. FFmpeg permits unref on another thread.
unsafe impl Send for Picture {}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: one release per successful receive, after all row borrows.
        unsafe { pt_av_release(self) };
    }
}

impl VideoPicture for Picture {
    fn pts(&self) -> Option<i64> {
        (self.pts != i64::MIN).then_some(self.pts)
    }

    fn plane_count(&self) -> usize {
        self.planes
    }

    fn rows(&self, plane: usize) -> usize {
        self.rows.get(plane).copied().unwrap_or(0)
    }

    fn row(&self, plane: usize, row: usize) -> Option<&[u8]> {
        if row >= self.rows(plane) {
            return None;
        }
        let offset = row as isize * self.strides[plane] as isize;
        // SAFETY: pt_av_receive checked the first and last visible rows
        // against the same retained buffer and bounded the signed offset.
        // Only the visible bytes are initialized, not the stride gap.
        Some(unsafe {
            std::slice::from_raw_parts(self.data[plane].offset(offset), self.lines[plane] as usize)
        })
    }

    fn retained_bytes(&self) -> usize {
        self.retained.saturating_add(size_of::<Self>())
    }
}

fn status(code: c_int) -> Result<()> {
    match code {
        0 => Ok(()),
        1 => Err(Error::NeedMore),
        2 => Err(Error::Eof),
        _ => {
            let mut buf = [0; 128];
            // SAFETY: av_strerror always writes a terminated message into the provided buffer.
            let message = unsafe {
                av_strerror(code, buf.as_mut_ptr(), buf.len());
                CStr::from_ptr(buf.as_ptr())
            };
            Err(Error::invalid(format!(
                "libavcodec: {}",
                message.to_string_lossy()
            )))
        }
    }
}

fn pixel_format(name: &CStr) -> Result<PixelFormat> {
    use PixelFormat::*;
    Ok(match name.to_bytes() {
        b"yuv420p" => Yuv420P,
        b"yuv422p" => Yuv422P,
        b"yuv444p" => Yuv444P,
        b"yuvj420p" => YuvJ420P,
        b"yuvj422p" => YuvJ422P,
        b"yuvj444p" => YuvJ444P,
        b"yuv420p10le" => Yuv420P10Le,
        b"yuv422p10le" => Yuv422P10Le,
        b"yuv444p10le" => Yuv444P10Le,
        b"yuv420p12le" => Yuv420P12Le,
        b"yuv422p12le" => Yuv422P12Le,
        b"yuv444p12le" => Yuv444P12Le,
        b"gray" => Gray8,
        b"gray10le" => Gray10Le,
        b"gray12le" => Gray12Le,
        b"gbrp" => Gbrp8,
        b"gbrp10le" => Gbrp10Le,
        b"gbrp12le" => Gbrp12Le,
        _ => {
            return Err(Error::unsupported(format!(
                "libavcodec pixel format: {name:?}"
            )));
        }
    })
}

struct SoftwareDecoder {
    handle: NonNull<c_void>,
    output: CodecParameters,
    generation: u64,
    pending: Option<DecodedFrame>,
    byte_limit: u64,
}

// SAFETY: the decoder exclusively owns all three native objects. Calls require
// &mut self, and no callbacks or references to the caller escape into C.
unsafe impl Send for SoftwareDecoder {}

impl Drop for SoftwareDecoder {
    fn drop(&mut self) {
        // SAFETY: exactly one free for each successful open, after the last use.
        unsafe { pt_av_free(self.handle.as_ptr()) };
    }
}

fn open(params: &CodecParameters) -> Result<Box<dyn Decoder>> {
    let name = match params.codec_id.as_str() {
        "h264" => c"h264",
        "h265" | "hevc" => c"hevc",
        "av1" => c"libdav1d",
        _ => return Err(Error::unsupported("unknown software codec")),
    };
    let (w, h) = (params.width.unwrap_or(0), params.height.unwrap_or(0));
    let pixels = params.limits.max_pixels_per_frame.min(8192 * 8192);
    if w > 16384 || h > 16384 || u64::from(w) * u64::from(h) > pixels || pixels == 0 {
        return Err(Error::resource_exhausted("libavcodec frame dimensions"));
    }
    let mut handle = ptr::null_mut();
    // SAFETY: C copies the configuration bytes and returns an owned decoder only on success.
    status(unsafe {
        pt_av_open(
            &mut handle,
            name.as_ptr(),
            params.extradata.as_ptr(),
            params.extradata.len(),
            w as c_int,
            h as c_int,
            pixels as i64,
        )
    })?;
    Ok(Box::new(SoftwareDecoder {
        handle: NonNull::new(handle).ok_or_else(|| Error::invalid("missing libavcodec context"))?,
        output: CodecParameters::video(params.codec_id.clone()),
        generation: 0,
        pending: None,
        byte_limit: params.limits.max_alloc_bytes_per_frame,
    }))
}

impl Decoder for SoftwareDecoder {
    fn codec_id(&self) -> &CodecId {
        &self.output.codec_id
    }

    fn send_packet(&mut self, p: &Packet) -> Result<()> {
        // SAFETY: the native packet takes a padded copy, never the Rust buffer.
        status(unsafe {
            pt_av_send(
                self.handle.as_ptr(),
                p.data.as_ptr(),
                p.data.len(),
                p.pts.unwrap_or(i64::MIN),
                p.dts.unwrap_or(i64::MIN),
                p.duration.unwrap_or(0),
                p.flags.keyframe.into(),
                p.flags.corrupt.into(),
                p.flags.discard.into(),
            )
        })
    }

    fn receive_frame(&mut self) -> Result<Frame> {
        match self.receive_decoded()? {
            DecodedFrame::Owned(frame) => Ok(frame),
            DecodedFrame::Picture(picture) => Ok(Frame::Video(picture.to_video_frame())),
        }
    }

    fn receive_decoded(&mut self) -> Result<DecodedFrame> {
        if let Some(frame) = self.pending.take() {
            return Ok(frame);
        }
        let d = self.handle.as_ptr();
        let mut picture = MaybeUninit::uninit();
        // SAFETY: success initializes the whole descriptor. Its format name is static.
        let (p, format) = unsafe {
            status(pt_av_receive(d, picture.as_mut_ptr()))?;
            let p = picture.assume_init();
            let format = pixel_format(CStr::from_ptr(p.format))?;
            (p, format)
        };
        // Apply the original packed-frame budget even if nobody requests a copy.
        let mut remaining = self.byte_limit;
        for i in 0..p.planes {
            remaining = remaining
                .checked_sub(p.rows[i] as u64 * p.lines[i] as u64)
                .ok_or_else(|| Error::resource_exhausted("libavcodec frame bytes"))?;
        }
        // Stride padding and cropped rows count against the same plane budget.
        // Keep only the packed pixels if the larger allocation cannot escape.
        let retain_buffers = p.retained as u64 <= self.byte_limit;
        let color = ColorSignal::new(
            match p.range {
                1 => ColorRange::Limited,
                2 => ColorRange::Full,
                _ => ColorRange::Unspecified,
            },
            ColorPrimaries(p.primaries),
            TransferCharacteristics(p.transfer),
            MatrixCoefficients(p.matrix),
        );
        let dimensions = (p.width as u32, p.height as u32);
        let changed = self.output.pixel_format.is_some()
            && (self.output.pixel_format != Some(format)
                || self.output_video_dimensions() != Some(dimensions)
                || self.output.color_signal != color);
        self.output.width = Some(dimensions.0);
        self.output.height = Some(dimensions.1);
        self.output.pixel_format = Some(format);
        self.output.color_signal = color;
        let frame = if retain_buffers {
            DecodedFrame::Picture(Box::new(p))
        } else {
            DecodedFrame::Owned(Frame::Video(p.to_video_frame()))
        };
        if changed {
            self.generation = self.generation.wrapping_add(1);
            self.pending = Some(frame);
            return Ok(DecodedFrame::Owned(Frame::StreamParams(Box::new(
                self.output.clone(),
            ))));
        }
        Ok(frame)
    }

    fn flush(&mut self) -> Result<()> {
        // SAFETY: a null packet starts draining delayed frames.
        status(unsafe { pt_av_send(self.handle.as_ptr(), ptr::null(), 0, 0, 0, 0, 0, 0, 0) })
    }

    fn reset(&mut self) -> Result<()> {
        self.pending = None;
        // SAFETY: outstanding pictures own references independent of the decoder.
        unsafe { pt_av_reset(self.handle.as_ptr()) };
        Ok(())
    }

    fn output_video_dimensions(&self) -> Option<(u32, u32)> {
        self.output.width.zip(self.output.height)
    }

    fn output_pixel_format(&self) -> Option<PixelFormat> {
        self.output.pixel_format
    }
    fn output_params_generation(&self) -> u64 {
        self.generation
    }
    fn output_params(&self) -> Option<CodecParameters> {
        self.output.pixel_format.map(|_| self.output.clone())
    }
}

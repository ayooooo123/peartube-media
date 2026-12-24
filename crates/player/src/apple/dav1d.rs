//! AV1 software decode on stock dav1d (the `dav1d` feature). The engine asks
//! for a software decoder only after VideoToolbox's hardware path refuses
//! the stream, so VideoToolbox stays first; oxideav-av1 takes over when
//! dav1d fails to open or to decode. The FFI is in the `dav1d` binding
//! crates; `codec-dav1d` and this module have no `unsafe`.

use oxideav_core::{CodecParameters, Decoder, Result};

pub use codec_dav1d::{Settings, set_settings, settings};

/// iOS: dav1d's frame delay when the settings leave it unset. Each frame in
/// flight holds its own pictures: with 6 threads (an iPhone's CPU count), a
/// 4K 10-bit stream peaks at about 540 MiB with dav1d's own pick of 3 and
/// 430 MiB with 2, as much as oxideav-av1 uses, for about 6% less throughput
/// (measured on an M1 Pro).
#[cfg(target_os = "ios")]
const IOS_MAX_FRAME_DELAY: u32 = 2;

/// The AV1 decoder for the engine's software path.
pub(crate) fn software_decoder(params: &CodecParameters) -> Result<Box<dyn Decoder>> {
    let settings = settings();
    #[cfg(target_os = "ios")]
    let settings = Settings { max_frame_delay: settings.max_frame_delay.or(Some(IOS_MAX_FRAME_DELAY)), ..settings };
    Ok(Box::new(codec_dav1d::Dav1dDecoder::with_settings(params, settings)?))
}

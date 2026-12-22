//! Every container and decoder the player uses, in one registry.
//!
//! Decoder factories are first-registered-wins; install our replacements first.
//! Container factories are keyed by name; install our replacements last.

#![forbid(unsafe_code)]

use oxideav_core::RuntimeContext;
#[cfg(feature = "android")]
use oxideav_core::{CodecCapabilities, CodecId, CodecInfo, CodecTag};

/// The MPEG-4 Part 2 decoder in ecosystem-compat mode: its inverse transform
/// follows the stream (FFmpeg's C simple IDCT for unsigned streams, the XviD
/// IDCT after an XviD user-data signature) and the other observed ecosystem
/// clauses apply, so real files decode as FFmpeg's default does.
#[cfg(feature = "android")]
fn make_mpeg4video_decoder(
    params: &oxideav_core::CodecParameters,
) -> oxideav_core::Result<Box<dyn oxideav_core::Decoder>> {
    let mut params = params.clone();
    params.options.insert("ecosystem-compat", "true");
    oxideav_mpeg4video::make_decoder(&params)
}

/// A context holding every container and decoder the player can use.
pub fn context() -> RuntimeContext {
    let mut ctx = RuntimeContext::new();
    register_all(&mut ctx);
    ctx
}

/// Installs every container and decoder into `ctx`.
#[allow(unused_variables)]
pub fn register_all(ctx: &mut RuntimeContext) {
    // The player uses first_decoder, not the priority-walking pipeline.
    // Install container-aware subtitle factories before standalone ones.
    #[cfg(feature = "android")]
    subs_text::register(ctx);
    for register in [
        #[cfg(feature = "android")]
        codec_mlp::register_codecs,
        #[cfg(feature = "android")]
        codec_dca::register_codecs,
        #[cfg(feature = "android")]
        subs_text::register_codecs,
        // Every PGS, DVB, DVD, CVD and OGT id, ahead of oxideav-sub-image.
        #[cfg(feature = "android")]
        subs_bitmap::register_codecs,
        // EIA-608 and CEA-708 caption triplets (the engine feeds them).
        #[cfg(feature = "android")]
        subs_cc::register_codecs,
        #[cfg(feature = "full")]
        codec_rv::register_codecs,
        // VP30, VP31 and VP40.
        #[cfg(feature = "full")]
        codec_vp3::register_codecs,
        #[cfg(feature = "android")]
        codec_wmv::register_codecs,
        #[cfg(feature = "full")]
        codec_wma::lib_registration::register_codecs,
        // ALAC (always) plus QDM2, QDMC, MACE 3:1 and 6:1 (`legacy`).
        #[cfg(feature = "android")]
        codec_apple_audio::register_codecs,
        // ATRAC1, ATRAC3 (AL) and ATRAC3+ (AL).
        #[cfg(feature = "full")]
        codec_atrac::register_codecs,
        // VP5, VP6, VP6F and VP6A, ahead of oxideav-vp6.
        #[cfg(feature = "full")]
        codec_vp56::register_codecs,
        // AMR-NB, AMR-WB and QCELP.
        #[cfg(feature = "full")]
        codec_speech::register_codecs,
        // Speex, ahead of oxideav-speex.
        #[cfg(feature = "full")]
        codec_speex::register_codecs,
        // SVQ1 and SVQ3, ahead of oxideav-svq.
        #[cfg(feature = "full")]
        codec_svq1::register_codecs,
        #[cfg(feature = "full")]
        codec_svq3::register_codecs,
        // Monkey's Audio (every version from 3.80), Musepack SV7 and SV8,
        // and WavPack (lossless, hybrid, float, DSD): FFmpeg's decoders,
        // ported.
        #[cfg(feature = "android")]
        codec_ape::register_codecs,
        #[cfg(feature = "full")]
        codec_musepack::register_codecs,
        #[cfg(feature = "android")]
        codec_wavpack::register_codecs,
        // DVD-Video and Blu-ray LPCM.
        #[cfg(feature = "android")]
        codec_lpcm::register_codecs,
        // GSM 06.10 and Microsoft GSM (MSN Audio rates too), TTA, Shorten,
        // TAK, MPEG-4 ALS (MP4 object type 0x40 with ALS's config; ahead of
        // the AAC decoders that claim that tag too), and MPEG audio Layer I.
        #[cfg(feature = "full")]
        codec_gsm::register_codecs,
        #[cfg(feature = "full")]
        codec_tta::register_codecs,
        #[cfg(feature = "full")]
        codec_shorten::register_codecs,
        #[cfg(feature = "full")]
        codec_tak::register_codecs,
        #[cfg(feature = "full")]
        codec_als::register_codecs,
        #[cfg(feature = "full")]
        codec_mp1::register_codecs,
        // libopenmpt tracker player, ported to Rust.
        #[cfg(feature = "full")]
        codec_tracker::register_codecs,
    ] as [fn(&mut oxideav_core::CodecRegistry); _]
    {
        register(&mut ctx.codecs);
    }
    #[cfg(feature = "full")]
    codec_ra::register(ctx);

    // First decoder wins: install the ecosystem-compat MPEG-4 Part 2 factory
    // ahead of `oxideav_mpeg4video::__oxideav_entry`, whose registration still
    // supplies the codec's tags.
    #[cfg(feature = "android")]
    ctx.codecs.register(
        CodecInfo::new(CodecId::new("mpeg4video"))
            .capabilities(CodecCapabilities::video("mpeg4video_sw"))
            .decoder(make_mpeg4video_decoder),
    );

    for register in [
        // Containers
        #[cfg(feature = "android")]
        oxideav_avi::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_basic::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_dvd::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_flv::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_iff::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_mkv::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_mov::registry::register,
        #[cfg(feature = "android")]
        oxideav_mp4::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_mpegts::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_ogg::__oxideav_entry,
        // Video
        #[cfg(feature = "full")]
        oxideav_av1::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_cinepak::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_dirac::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_h261::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_h263::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_h264::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_h265::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_indeo::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_mjpeg::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_mpeg12video::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_mpeg4video::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_theora::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_vc2::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_vp8::__oxideav_entry,
        #[cfg(feature = "full")]
        oxideav_vp9::__oxideav_entry,
        // Audio
        #[cfg(feature = "android")]
        oxideav_aac::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_ac3::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_adpcm::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_flac::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_g711::__oxideav_entry,
        #[cfg(feature = "android")]
        codec_mp2::register,
        #[cfg(feature = "android")]
        oxideav_mp3::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_opus::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_vorbis::__oxideav_entry,
        #[cfg(feature = "android")]
        oxideav_subtitle::register_unshadowed_decode,
    ] as [fn(&mut RuntimeContext); _]
    {
        register(ctx);
    }
    #[cfg(feature = "android")]
    codec_midi::register(ctx);
    // MPEG-TS and MPEG-PS name MPEG-4 Part 2 video `mpeg4` (FFmpeg's id);
    // its decoder registers as `mpeg4video`. 3ivx Delta 4's `3IV2` is
    // MPEG-4 Part 2 in QuickTime and AVI (FFmpeg's isom_tags.c and riff.c).
    #[cfg(feature = "android")]
    ctx.codecs.register(
        CodecInfo::new(CodecId::new("mpeg4"))
            .capabilities(CodecCapabilities::video("mpeg4video_sw"))
            .decoder(make_mpeg4video_decoder)
            .tag(CodecTag::fourcc(b"3IV2")),
    );

    for register in [
        #[cfg(feature = "android")]
        codec_mlp::register_containers,
        #[cfg(feature = "android")]
        codec_dca::register_containers,
        #[cfg(feature = "android")]
        codec_wmv::demuxers::register_containers,
        #[cfg(feature = "android")]
        subs_text::register_containers,
        #[cfg(feature = "android")]
        subs_bitmap::register_containers,
        // The amr and qcp demuxers.
        #[cfg(feature = "full")]
        codec_speech::register_containers,
        // AEA (MD STUDIO) and OMA (Sony OpenMG).
        #[cfg(feature = "full")]
        codec_atrac::register_containers,
        // The ape, mpc (SV7), mpc8 (SV8) and wv demuxers.
        #[cfg(feature = "android")]
        codec_ape::register_containers,
        #[cfg(feature = "full")]
        codec_musepack::register_containers,
        #[cfg(feature = "android")]
        codec_wavpack::register_containers,
        // Raw GSM (.gsm), TTA (.tta), raw Shorten (.shn) and TAK (.tak).
        #[cfg(feature = "full")]
        codec_gsm::register_containers,
        #[cfg(feature = "full")]
        codec_tta::register_containers,
        #[cfg(feature = "full")]
        codec_shorten::register_containers,
        #[cfg(feature = "full")]
        codec_tak::register_containers,
        #[cfg(feature = "full")]
        codec_tracker::register_containers,
    ] as [fn(&mut oxideav_core::ContainerRegistry); _]
    {
        register(&mut ctx.containers);
    }
    for register in [
        #[cfg(feature = "android")]
        demux_asf::register,
        #[cfg(feature = "android")]
        demux_misc::register,
        #[cfg(feature = "full")]
        demux_rm::register,
        #[cfg(feature = "full")]
        demux_mxf::register,
        #[cfg(feature = "full")]
        codec_dv::register,
    ] as [fn(&mut RuntimeContext); _]
    {
        register(ctx);
    }
}

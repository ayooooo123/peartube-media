//! MPEG Audio Layer II decoder registration backed by upstream `oxideav-mp2`.

#![forbid(unsafe_code)]

use oxideav_core::{CodecRegistry, RuntimeContext};

pub fn register_codecs(registry: &mut CodecRegistry) {
    oxideav_mp2::codec_decoder::register_codecs(registry);
}

pub fn register(context: &mut RuntimeContext) {
    oxideav_mp2::register(context);
}

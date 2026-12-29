//! PearTube's media player: plays an HTTP stream URL through OxideAV's
//! demuxers and decoders and a platform [`backend::Backend`].

#[forbid(unsafe_code)]
mod ass;
#[forbid(unsafe_code)]
pub(crate) mod android_audio_policy;
#[forbid(unsafe_code)]
pub mod android_hdr;
#[forbid(unsafe_code)]
pub(crate) mod android_paused_frame;
#[forbid(unsafe_code)]
pub(crate) mod android_preview;
#[forbid(unsafe_code)]
pub mod android_video;
#[cfg(any(target_os = "android", target_os = "macos", target_os = "ios", test))]
#[forbid(unsafe_code)]
mod audio_mix;
#[forbid(unsafe_code)]
pub mod annexb;
#[forbid(unsafe_code)]
pub mod backend;
#[forbid(unsafe_code)]
pub mod channel_order;
#[forbid(unsafe_code)]
pub mod subtitle_compose;
#[forbid(unsafe_code)]
pub mod cue;
#[forbid(unsafe_code)]
mod declick;
// Safety exception: SIMD row kernels; see the Safety section in docs/architecture.md.
#[cfg(any(target_os = "android", target_os = "macos", target_os = "ios", test))]
mod pixpack;

pub mod clock;
#[forbid(unsafe_code)]
pub mod engine;
#[forbid(unsafe_code)]
pub mod headless;
#[forbid(unsafe_code)]
pub mod iec61937;
#[forbid(unsafe_code)]
pub mod headers;
#[forbid(unsafe_code)]
pub mod source;
#[forbid(unsafe_code)]
pub mod subs;
#[forbid(unsafe_code)]
pub(crate) mod suspend_scope;
#[forbid(unsafe_code)]
mod webvtt;
#[forbid(unsafe_code)]
mod video_owner;
#[forbid(unsafe_code)]
mod webvtt_text;

pub use backend::{AudioOutputMode, FrameRateMode, PcmFormat, PcmSlice};
pub use cue::{Chapter, CueSheet};
pub use headers::dovi_rpu;
pub use engine::mkv_meta;
pub use engine::{Event, OpenError, Player, PlayerOptions, State, Track, TrackKind, CAPTIONS_608, CAPTIONS_708};
pub use headless::{AudioCapture, Capture, Headless, SubtitleCapture, VideoCapture};
pub use source::ByteSource;
pub use subs_render::FontOptions;

#[cfg(target_os = "android")]
pub mod android;
/// The surface states need no Android call, so host tests run them too.
#[cfg(all(test, not(target_os = "android")))]
#[allow(dead_code)]
#[path = "android/surface.rs"]
mod android_surface;
#[cfg(target_os = "android")]
pub use android::AndroidBackend;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod apple;
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use apple::AppleBackend;
#[cfg(target_os = "macos")]
pub use apple::{AppleWindowSlot, WindowSlotMetrics};

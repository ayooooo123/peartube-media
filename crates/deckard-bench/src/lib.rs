//! The engine as a host links it, exported through a minimal C ABI so the
//! linker keeps what a playback needs (every container and decoder of the
//! `codecs` feature set, the pipeline, HTTP/file sources) and nothing else.
//! Only its stripped size is measured; the headless backend stands in for a
//! platform one.

use std::ffi::{CStr, c_char};
use std::sync::Arc;
use std::time::Duration;

use player::{Headless, Player, PlayerOptions};

pub struct PtPlayer(Player);

/// Keep the timed player and the shipped-size library on the same backend.
pub fn decoder_context() -> oxideav_core::RuntimeContext {
    let mut ctx = oxideav_core::RuntimeContext::new();
    #[cfg(feature = "ffmpeg")]
    player::ffmpeg::register(&mut ctx);
    codecs::register_all(&mut ctx);
    ctx
}

/// Opens `url` (a path, `file://` or `http://`) and starts playing.
///
/// # Safety
/// `url` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pt_open(url: *const c_char) -> *mut PtPlayer {
    let Ok(url) = unsafe { CStr::from_ptr(url) }.to_str() else { return std::ptr::null_mut() };
    let player = Player::open(url, Headless::new(), Arc::new(decoder_context()), PlayerOptions::default(), |_| {});
    Box::into_raw(Box::new(PtPlayer(player)))
}

/// # Safety
/// `player` came from [`pt_open`] and was not closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pt_seek(player: *mut PtPlayer, ms: u64) {
    unsafe { &*player }.0.seek(Duration::from_millis(ms));
}

/// # Safety
/// `player` came from [`pt_open`] and was not closed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pt_set_playing(player: *mut PtPlayer, playing: bool) {
    let player = &unsafe { &*player }.0;
    if playing { player.play() } else { player.pause() }
}

/// # Safety
/// `player` came from [`pt_open`]; it is invalid afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pt_close(player: *mut PtPlayer) {
    drop(unsafe { Box::from_raw(player) });
}

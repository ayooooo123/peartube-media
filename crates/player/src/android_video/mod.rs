//! Pure Android policy for hardware video: what the decoder gets for each
//! picture.
//!
//! Kept outside `#[cfg(target_os = "android")]` so host `cargo test` exercises it.

#![forbid(unsafe_code)]
#![cfg_attr(not(target_os = "android"), allow(dead_code))]

pub mod access_unit;
pub(crate) mod dovi;
pub(crate) mod rate;
pub(crate) mod release;
pub(crate) mod stamps;
pub(crate) mod switches;
pub(crate) mod teardown;
pub(crate) mod trace;

//! Screen video. With video hardware, frames stay on the graphics card from
//! capture to encoder, and from decoder to display. Without it, Windows' software
//! codecs take over, so this works on any PC.

pub mod bench;
pub mod capture;
pub mod convert;
pub mod decoder;
pub mod encoder;
pub mod gpu;
pub mod software;

/// Two 32-bit values in one attribute, the way Media Foundation stores sizes and rates.
fn pack(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

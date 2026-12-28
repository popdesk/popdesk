//! Screen video. H.264 is encoded and decoded on the processor, which works on any
//! computer, and the picture is put on the screen by the graphics card.

pub mod bench;
pub mod capture;
mod colour;
pub mod decoder;
pub mod encoder;
pub mod gpu;
mod quality;

pub use colour::I420;
#[cfg(not(target_os = "macos"))]
pub use colour::bgra_to_i420;
#[cfg(target_os = "macos")]
pub use colour::nv12_to_i420;

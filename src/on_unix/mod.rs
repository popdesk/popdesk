//! Everything for Linux and macOS. It has the same modules as `on_windows`. What
//! differs between the two is in `linux` and `mac`, which both look the same too.

pub mod clipboard;
pub mod dialog;
pub mod folders;
pub mod guard;
pub mod input;
pub mod install;
mod keys;
pub mod sealing;
pub mod startup;
pub mod video;
pub mod viewer;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "linux")]
use linux as system;
#[cfg(target_os = "macos")]
use mac as system;

pub use system::computer_name;
#[cfg(target_os = "linux")]
pub use system::graphics::avoid_lavapipe;

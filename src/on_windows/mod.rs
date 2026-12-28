//! Everything that only works on Windows.

pub mod clipboard;
pub mod dialog;
pub mod folders;
pub mod guard;
pub mod input;
pub mod install;
pub mod sealing;
pub mod startup;
pub mod video;
pub mod viewer;

/// The name that others see when this PC calls them.
pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

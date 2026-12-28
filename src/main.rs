// Release builds are a normal app, without a console window behind them.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod area;
mod bulk;
mod core;
mod files;
mod h264;
mod hex;
mod host;
mod identity;
mod lateness;
mod net;
#[cfg(test)]
mod net_sim;
mod pairing;
mod password;
mod pieces;
mod protocol;
mod resend;
mod room;
mod server;
mod settings;
mod signal;
mod titles;
mod turn;
mod ui;
mod username;

// Both have the same modules, so the rest of the app doesn't need to know where it runs.
#[cfg(not(windows))]
mod on_unix;
#[cfg(windows)]
mod on_windows;
#[cfg(not(windows))]
use on_unix::*;
#[cfg(windows)]
use on_windows::*;

fn main() -> anyhow::Result<()> {
    let argument = std::env::args().nth(1);
    let quietly = argument.as_deref() == Some(startup::QUIETLY);
    match argument.as_deref() {
        Some("--bench-video") => return video::bench::run(),
        #[cfg(windows)]
        Some(install::REMOVE) => {
            if let Err(error) = install::remove() {
                dialog::show_error(&format!("{error:#}"));
            }
            return Ok(());
        }
        #[cfg(not(windows))]
        Some(viewer::WINDOW) => return viewer::run_window(),
        _ => {}
    }
    #[cfg(windows)]
    if let Some(build) = install::build() {
        match install::settle(build, quietly) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) => {
                dialog::show_error(&format!("{error:#}"));
                return Ok(());
            }
        }
    }
    // Two copies would fight over the same ID, so show the first one instead.
    let Some(_only_one) = install::claim() else {
        install::show_running();
        return Ok(());
    };
    #[cfg(target_os = "linux")]
    avoid_lavapipe();
    net::use_precise_timers();
    ui::run(quietly);
    Ok(())
}

/// Such as 0.1.4b.105, or 0.1.4b while it isn't published.
fn version() -> String {
    let version = env!("POPDESK_VERSION");
    match install::build() {
        Some(build) => format!("{version}.{build}"),
        None => version.into(),
    }
}

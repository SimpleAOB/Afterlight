//! Afterlight Share: live, peer-to-peer screen sharing to browser viewers.
//!
//! A separate program from the clip recorder; it shares no code or files
//! with it, so the whole `screenshare/` folder can be deleted cleanly.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// The headless test build (non-Windows) leaves the UI-only parts unused.
#![cfg_attr(not(windows), allow(dead_code))]

#[macro_use]
mod log;
mod live;
mod media;
mod opus_enc;
mod settings;

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod win;

#[cfg(not(windows))]
mod testsrc;

fn main() {
    log::init();
    #[cfg(windows)]
    app::run();
    #[cfg(not(windows))]
    testsrc::run();
}

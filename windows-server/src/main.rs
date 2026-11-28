#![deny(unsafe_op_in_unsafe_fn)]
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod application;
#[cfg(windows)]
mod audio;
#[cfg(windows)]
mod config;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod icon;
#[cfg(any(windows, test))]
mod loudness;
#[cfg(windows)]
mod network;
#[cfg(any(windows, test))]
mod pairing;
#[cfg(windows)]
mod ui;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod volume_profiles;

#[cfg(windows)]
fn main() {
    if let Err(error) = application::desktop::run() {
        ui::show_startup_error(&format!("{error:#}"));
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "audio-stream-server only supports Windows because it captures WASAPI loopback audio."
    );
}

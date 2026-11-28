//! Pure-Rust Windows Core Audio. Empty on non-Windows targets.
#![cfg(windows)]

mod com;
mod error;
mod sessions;

pub use error::{Error, Result};
pub use sessions::{
    get_channel_volumes, get_peak, list_sessions, set_channel_volume, set_display_name,
    set_ducking_preference, set_grouping_param, set_icon_path, set_mute, set_process_mute,
    set_process_volume, set_volume, AudioSession, ListSessionsOptions, SessionState, SessionTarget,
    Target,
};

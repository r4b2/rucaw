//! Pure-Rust Windows Core Audio. Empty on non-Windows targets.
#![cfg(windows)]

mod com;
mod devices;
mod endpoint;
mod error;
mod events;
mod policy_config;
mod sessions;

pub use devices::{
    get_default_device, get_device, get_device_properties, list_devices, Device, DeviceFlow,
    DeviceRole, DeviceState, FlowFilter, ListDevicesOptions, PropValue,
};
pub use endpoint::{
    get_endpoint_peak, get_endpoint_volume, set_endpoint_channel_volume, set_endpoint_mute,
    set_endpoint_volume, set_endpoint_volume_db, step_endpoint_volume, ChannelVolume,
    EndpointVolume, VolumeRange, VolumeStep,
};
pub use error::{Error, Result};
pub use events::device::{on_device_event, DeviceEvent};
pub use events::endpoint::{on_endpoint_volume_change, EndpointVolumeEvent};
pub use events::session::{
    on_duck_event, on_session_created, on_session_event, DisconnectReason, DuckEvent, SessionEvent,
};
pub use events::Subscription;
pub use policy_config::set_default_device;
pub use sessions::{
    get_channel_volumes, get_peak, list_sessions, set_channel_volume, set_display_name,
    set_ducking_preference, set_grouping_param, set_icon_path, set_mute, set_process_mute,
    set_process_volume, set_volume, AudioSession, ListSessionsOptions, SessionState, SessionTarget,
    Target,
};

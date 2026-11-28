use crate::com::{activate, com_guard, event_context, resolve_device, validate_volume, win};
use crate::error::{Error, Result};
use windows::core::Interface;
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};

/// Volume of one endpoint channel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelVolume {
    pub volume: f32,
    pub volume_db: f32,
}

/// Decibel range the endpoint volume accepts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeRange {
    pub min_db: f32,
    pub max_db: f32,
    pub increment_db: f32,
}

/// Hardware volume step position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeStep {
    pub current: u32,
    pub count: u32,
}

/// Snapshot of a device's endpoint volume, as returned by [`get_endpoint_volume`].
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointVolume {
    pub volume: f32,
    pub volume_db: f32,
    pub muted: bool,
    pub channels: Vec<ChannelVolume>,
    pub range: VolumeRange,
    pub step: VolumeStep,
    /// `ENDPOINT_HARDWARE_SUPPORT_*` bitmask: 1 = volume, 2 = mute, 4 = meter.
    pub hardware_support: u32,
}

/// Runs `f` against interface `I` activated on `device_id` (default render/console when `None`).
/// Returns `Ok(None)` when the device doesn't exist or can't be activated.
fn with_activated<I: Interface, T>(
    device_id: Option<&str>,
    context: &str,
    f: impl FnOnce(&I) -> Result<T>,
) -> Result<Option<T>> {
    // Declared first so it drops last, after every COM object below.
    let _com = com_guard()?;
    let Some(device) = resolve_device(device_id)? else {
        return Ok(None);
    };
    let Some(iface) = activate::<I>(&device, context)? else {
        return Ok(None);
    };
    f(&iface).map(Some)
}

/// Runs `f` against the endpoint volume control of `device_id`; see `with_activated`.
pub(crate) fn with_endpoint<T>(
    device_id: Option<&str>,
    f: impl FnOnce(&IAudioEndpointVolume) -> Result<T>,
) -> Result<Option<T>> {
    with_activated(device_id, "failed to activate endpoint volume", f)
}

/// Current 0..1 peak sample of `device_id`; 0 while nothing is streaming.
pub fn get_endpoint_peak(device_id: Option<&str>) -> Result<Option<f32>> {
    with_activated(
        device_id,
        "failed to activate peak meter",
        |meter: &IAudioMeterInformation| {
            unsafe { meter.GetPeakValue() }.map_err(win("failed to read endpoint peak"))
        },
    )
}

fn volume_range(endpoint: &IAudioEndpointVolume) -> Result<VolumeRange> {
    let (mut min_db, mut max_db, mut increment_db) = (0f32, 0f32, 0f32);
    unsafe { endpoint.GetVolumeRange(&mut min_db, &mut max_db, &mut increment_db) }
        .map_err(win("failed to read endpoint volume range"))?;
    Ok(VolumeRange {
        min_db,
        max_db,
        increment_db,
    })
}

/// Reads the endpoint volume of `device_id` (default render/console device when `None`).
/// `Ok(None)` when the device is missing.
pub fn get_endpoint_volume(device_id: Option<&str>) -> Result<Option<EndpointVolume>> {
    with_endpoint(device_id, |ep| unsafe {
        let read = || win("failed to read endpoint volume");
        let channels = (0..ep.GetChannelCount().map_err(read())?)
            .map(|i| {
                Ok(ChannelVolume {
                    volume: ep.GetChannelVolumeLevelScalar(i).map_err(read())?,
                    volume_db: ep.GetChannelVolumeLevel(i).map_err(read())?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let range = volume_range(ep)?;
        let (mut current, mut count) = (0u32, 0u32);
        ep.GetVolumeStepInfo(&mut current, &mut count)
            .map_err(read())?;
        Ok(EndpointVolume {
            volume: ep.GetMasterVolumeLevelScalar().map_err(read())?,
            volume_db: ep.GetMasterVolumeLevel().map_err(read())?,
            muted: ep.GetMute().map_err(read())?.as_bool(),
            channels,
            range,
            step: VolumeStep { current, count },
            hardware_support: ep.QueryHardwareSupport().map_err(read())?,
        })
    })
}

fn validate_db(db: f32, min_db: f32, max_db: f32) -> Result<()> {
    if !db.is_finite() || db < min_db || db > max_db {
        return Err(Error::InvalidArgument(format!(
            "volume_db must be between {min_db} and {max_db} dB, got {db}"
        )));
    }
    Ok(())
}

fn validate_channel(channel: u32, count: u32) -> Result<()> {
    if channel >= count {
        return Err(Error::InvalidArgument(format!(
            "channel {channel} is out of range; the device has {count} channel(s)"
        )));
    }
    Ok(())
}

/// Setters report `true` when applied and `false` when the device doesn't exist.
fn applied(result: Result<Option<()>>) -> Result<bool> {
    result.map(|done| done.is_some())
}

/// Sets the master 0..1 volume of `device_id` (default render/console device when `None`).
/// `InvalidArgument` outside 0..1; `false` when the device is missing.
pub fn set_endpoint_volume(volume: f32, device_id: Option<&str>) -> Result<bool> {
    validate_volume(f64::from(volume))?;
    applied(with_endpoint(device_id, |ep| {
        unsafe { ep.SetMasterVolumeLevelScalar(volume, event_context()) }
            .map_err(win("failed to set endpoint volume"))
    }))
}

/// Sets the master volume in dB of `device_id` (default render/console device when `None`).
/// `InvalidArgument` if not finite or outside the device's range; `false` when the device is missing.
pub fn set_endpoint_volume_db(db: f32, device_id: Option<&str>) -> Result<bool> {
    // Reject NaN/Infinity up front so they fail even for an unknown device.
    if !db.is_finite() {
        return Err(Error::InvalidArgument(format!(
            "volume_db must be a finite number, got {db}"
        )));
    }
    applied(with_endpoint(device_id, |ep| {
        let range = volume_range(ep)?;
        validate_db(db, range.min_db, range.max_db)?;
        unsafe { ep.SetMasterVolumeLevel(db, event_context()) }
            .map_err(win("failed to set endpoint volume (dB)"))
    }))
}

/// Mutes or unmutes `device_id` (default render/console device when `None`). `false` when the
/// device is missing.
pub fn set_endpoint_mute(muted: bool, device_id: Option<&str>) -> Result<bool> {
    applied(with_endpoint(device_id, |ep| {
        unsafe { ep.SetMute(muted, event_context()) }.map_err(win("failed to set endpoint mute"))
    }))
}

/// Sets the 0..1 volume of one channel of `device_id` (default render/console device when
/// `None`). `InvalidArgument` for a volume outside 0..1 or a channel out of range; `false` when
/// the device is missing.
pub fn set_endpoint_channel_volume(
    channel: u32,
    volume: f32,
    device_id: Option<&str>,
) -> Result<bool> {
    validate_volume(f64::from(volume))?;
    applied(with_endpoint(device_id, |ep| {
        let count = unsafe { ep.GetChannelCount() }
            .map_err(win("failed to read endpoint channel count"))?;
        validate_channel(channel, count)?;
        unsafe { ep.SetChannelVolumeLevelScalar(channel, volume, event_context()) }
            .map_err(win("failed to set endpoint channel volume"))
    }))
}

/// One hardware volume step up (`up = true`) or down.
pub fn step_endpoint_volume(up: bool, device_id: Option<&str>) -> Result<bool> {
    applied(with_endpoint(device_id, |ep| {
        unsafe {
            if up {
                ep.VolumeStepUp(event_context())
            } else {
                ep.VolumeStepDown(event_context())
            }
        }
        .map_err(win("failed to step endpoint volume"))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_inside_range_is_ok() {
        assert!(validate_db(-10.0, -65.25, 0.0).is_ok());
        assert!(validate_db(-65.25, -65.25, 0.0).is_ok());
        assert!(validate_db(0.0, -65.25, 0.0).is_ok());
    }

    #[test]
    fn db_outside_range_or_non_finite_is_rejected() {
        assert!(validate_db(0.01, -65.25, 0.0).is_err());
        assert!(validate_db(-65.3, -65.25, 0.0).is_err());
        assert!(validate_db(f32::NAN, -65.25, 0.0).is_err());
        assert!(validate_db(f32::INFINITY, -65.25, 0.0).is_err());
    }

    #[test]
    fn channel_must_be_below_count() {
        assert!(validate_channel(0, 2).is_ok());
        assert!(validate_channel(1, 2).is_ok());
        assert!(validate_channel(2, 2).is_err());
        assert!(validate_channel(u32::MAX, 2).is_err());
        assert!(validate_channel(0, 0).is_err());
    }

    #[test]
    fn setters_reject_bad_input_before_touching_audio() {
        assert!(matches!(
            set_endpoint_volume(f32::NAN, None),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            set_endpoint_volume(1.5, Some("x")),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            set_endpoint_volume_db(f32::NAN, None),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            set_endpoint_channel_volume(0, -0.1, None),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    #[ignore]
    fn live_default_render_device_has_endpoint_volume() {
        // Read-only: never sets anything.
        let ev = get_endpoint_volume(None)
            .unwrap()
            .expect("no default render device");
        assert!((0.0..=1.0).contains(&ev.volume));
        assert!(!ev.channels.is_empty());
        assert!(ev.range.min_db <= ev.range.max_db);
        assert!(ev.step.current <= ev.step.count);
        let peak = get_endpoint_peak(None).unwrap().unwrap();
        assert!((0.0..=1.0).contains(&peak));
    }
}

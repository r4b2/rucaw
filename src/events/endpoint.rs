use super::{Callback, MtaUsage, Subscription};
use crate::com::{is_self_initiated, win};
use crate::endpoint::with_endpoint;
use crate::error::Result;
use windows::core::{implement, GUID};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::AUDIO_VOLUME_NOTIFICATION_DATA;

/// pycaw's `AudioEndpointVolumeCallback` payload.
#[derive(Debug, Clone, PartialEq)]
pub struct EndpointVolumeEvent {
    pub volume: f32,
    pub muted: bool,
    pub channel_volumes: Vec<f32>,
    /// True when a rucaw setter in this process made the change.
    pub self_initiated: bool,
}

fn volume_event(context: &GUID, muted: bool, volume: f32, channels: &[f32]) -> EndpointVolumeEvent {
    EndpointVolumeEvent {
        volume,
        muted,
        channel_volumes: channels.to_vec(),
        self_initiated: is_self_initiated(context),
    }
}

/// Receives endpoint volume callbacks on an audio worker thread.
#[implement(IAudioEndpointVolumeCallback)]
struct EndpointVolumeNotifier {
    callback: Callback<EndpointVolumeEvent>,
}

impl IAudioEndpointVolumeCallback_Impl for EndpointVolumeNotifier_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        // SAFETY: Windows passes a valid struct for the duration of the call.
        // `afChannelVolumes` is a C flexible array member: it holds `nChannels` entries even
        // though the Rust type declares one.
        let event = unsafe {
            let Some(data) = data.as_ref() else {
                return Ok(());
            };
            let channels =
                std::slice::from_raw_parts(data.afChannelVolumes.as_ptr(), data.nChannels as usize);
            volume_event(
                &data.guidEventContext,
                data.bMuted.as_bool(),
                data.fMasterVolume,
                channels,
            )
        };
        self.callback.call(event);
        Ok(())
    }
}

/// Subscribes to master volume, mute and channel volume changes on `device_id` (default
/// render device when `None`). `Ok(None)` when the device doesn't exist or can't be activated.
///
/// `callback` runs on a Windows notification thread: keep it short, and never drop the returned
/// [`Subscription`] from inside it (that deadlocks). Fails with `InvalidArgument` when called
/// from a single-threaded COM apartment (see [`Subscription`]).
pub fn on_endpoint_volume_change(
    device_id: Option<&str>,
    callback: impl Fn(EndpointVolumeEvent) + Send + Sync + 'static,
) -> Result<Option<Subscription>> {
    with_endpoint(device_id, |endpoint| {
        let mta = MtaUsage::new()?;
        let callback = Callback::new(callback);
        let notifier: IAudioEndpointVolumeCallback = EndpointVolumeNotifier {
            callback: callback.clone(),
        }
        .into();
        unsafe { endpoint.RegisterControlChangeNotify(&notifier) }
            .map_err(win("failed to register endpoint volume notifications"))?;
        Ok(Subscription::new(
            mta,
            &callback,
            (endpoint.clone(), notifier),
            |(endpoint, notifier): (IAudioEndpointVolume, IAudioEndpointVolumeCallback)| {
                // Failing here only means the device is gone; dropping `notifier` releases the
                // callback either way.
                let _ = unsafe { endpoint.UnregisterControlChangeNotify(&notifier) };
            },
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::com::event_context;
    use crate::endpoint::{get_endpoint_volume, set_endpoint_volume};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn our_event_context_is_self_initiated() {
        let ours = unsafe { *event_context() };
        assert!(volume_event(&ours, false, 0.5, &[]).self_initiated);
        assert!(!volume_event(&GUID::zeroed(), false, 0.5, &[]).self_initiated);
    }

    #[test]
    fn maps_volume_mute_and_channels_in_order() {
        let event = volume_event(&GUID::zeroed(), true, 0.25, &[0.5, 1.0]);
        assert_eq!(event.volume, 0.25);
        assert!(event.muted);
        assert_eq!(event.channel_volumes, vec![0.5, 1.0]);
    }

    #[test]
    #[ignore]
    fn live_endpoint_volume_change_fires_once_and_unsubscribes_on_drop() {
        let original = get_endpoint_volume(None)
            .unwrap()
            .expect("no default render device")
            .volume;
        let changed = if original <= 0.99 {
            original + 0.01
        } else {
            original - 0.01
        };
        let (tx, rx) = mpsc::channel();
        let sub = on_endpoint_volume_change(None, move |event| {
            let _ = tx.send(event);
        })
        .unwrap()
        .expect("no default render device");

        // Nothing below panics until the volume is restored.
        let set_changed = set_endpoint_volume(changed, None);
        let first = rx.recv_timeout(Duration::from_secs(2));
        let extra = rx.recv_timeout(Duration::from_millis(500));
        drop(sub);
        // The second change is the restore itself.
        let restored = set_endpoint_volume(original, None);
        let after_drop = rx.recv_timeout(Duration::from_secs(1));

        assert!(restored.unwrap(), "failed to restore volume to {original}");
        assert!(set_changed.unwrap());
        let first = first.expect("no event within 2 s");
        assert!(first.self_initiated);
        assert!((first.volume - changed).abs() < 0.001);
        assert!(extra.is_err(), "more than one event: {extra:?}");
        assert!(after_drop.is_err(), "event after drop: {after_drop:?}");
    }
}

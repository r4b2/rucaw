use super::{Callback, MtaUsage, Subscription};
use crate::com::{com_guard, device_enumerator, win};
use crate::devices::{property_key_name, DeviceFlow, DeviceRole, DeviceState};
use crate::error::Result;
use windows::core::{implement, PCWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    DEVICE_STATE,
};

/// pycaw's `MMNotificationClient` callbacks as one enum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceEvent {
    Added {
        device_id: String,
    },
    Removed {
        device_id: String,
    },
    StateChanged {
        device_id: String,
        state: DeviceState,
    },
    /// `device_id` is `None` when the flow/role no longer has a default device.
    DefaultChanged {
        flow: DeviceFlow,
        role: DeviceRole,
        device_id: Option<String>,
    },
    /// `key` is `"{FMTID} pid"`, the same keys `get_device_properties` returns.
    PropertyChanged {
        device_id: String,
        key: String,
    },
}

/// `None` for a state rucaw doesn't model; such events are dropped.
fn state_changed(device_id: String, state: DEVICE_STATE) -> Option<DeviceEvent> {
    Some(DeviceEvent::StateChanged {
        device_id,
        state: DeviceState::from_windows(state)?,
    })
}

/// `None` for flows/roles rucaw doesn't model (e.g. `eAll`).
fn default_changed(flow: EDataFlow, role: ERole, device_id: Option<String>) -> Option<DeviceEvent> {
    Some(DeviceEvent::DefaultChanged {
        flow: DeviceFlow::from_windows(flow)?,
        role: DeviceRole::from_windows(role)?,
        device_id,
    })
}

fn property_changed(device_id: String, key: &PROPERTYKEY) -> DeviceEvent {
    DeviceEvent::PropertyChanged {
        device_id,
        key: property_key_name(key),
    }
}

/// Receives MMDevAPI callbacks on its own worker thread.
#[implement(IMMNotificationClient)]
struct DeviceNotifier {
    callback: Callback<DeviceEvent>,
}

impl DeviceNotifier {
    fn emit(&self, event: Option<DeviceEvent>) {
        if let Some(event) = event {
            self.callback.call(event);
        }
    }
}

/// # Safety
/// `id` is a valid, NUL-terminated wide string for the duration of the callback.
unsafe fn id_string(id: &PCWSTR) -> String {
    id.to_string().unwrap_or_default()
}

impl IMMNotificationClient_Impl for DeviceNotifier_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> windows::core::Result<()> {
        self.emit(state_changed(unsafe { id_string(id) }, state));
        Ok(())
    }

    fn OnDeviceAdded(&self, id: &PCWSTR) -> windows::core::Result<()> {
        let device_id = unsafe { id_string(id) };
        self.emit(Some(DeviceEvent::Added { device_id }));
        Ok(())
    }

    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        let device_id = unsafe { id_string(id) };
        self.emit(Some(DeviceEvent::Removed { device_id }));
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        id: &PCWSTR,
    ) -> windows::core::Result<()> {
        let device_id = (!id.is_null()).then(|| unsafe { id_string(id) });
        self.emit(default_changed(flow, role, device_id));
        Ok(())
    }

    fn OnPropertyValueChanged(&self, id: &PCWSTR, key: &PROPERTYKEY) -> windows::core::Result<()> {
        self.emit(Some(property_changed(unsafe { id_string(id) }, key)));
        Ok(())
    }
}

/// Subscribes to device add/remove/state/default/property changes on every device.
///
/// `callback` runs on a Windows notification thread: keep it short, and never drop the returned
/// [`Subscription`] from inside it (that deadlocks). Fails with `InvalidArgument` when called
/// from a single-threaded COM apartment (see [`Subscription`]).
pub fn on_device_event(
    callback: impl Fn(DeviceEvent) + Send + Sync + 'static,
) -> Result<Subscription> {
    let _com = com_guard()?;
    let mta = MtaUsage::new()?;
    let callback = Callback::new(callback);
    let enumerator = device_enumerator()?;
    let client: IMMNotificationClient = DeviceNotifier {
        callback: callback.clone(),
    }
    .into();
    unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }
        .map_err(win("failed to register device notifications"))?;
    Ok(Subscription::new(
        mta,
        &callback,
        (enumerator, client),
        |(enumerator, client): (IMMDeviceEnumerator, IMMNotificationClient)| {
            // Failing here only means it's already gone; dropping `client` releases the
            // callback either way.
            let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) };
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Media::Audio::{
        eAll, eCapture, eCommunications, eConsole, DEVICE_STATE, DEVICE_STATE_UNPLUGGED,
    };

    #[test]
    fn maps_state_changes() {
        assert_eq!(
            state_changed("x".into(), DEVICE_STATE_UNPLUGGED),
            Some(DeviceEvent::StateChanged {
                device_id: "x".into(),
                state: DeviceState::Unplugged
            })
        );
        assert!(state_changed("x".into(), DEVICE_STATE(0x99)).is_none());
    }

    #[test]
    fn maps_default_changes() {
        assert_eq!(
            default_changed(eCapture, eCommunications, None),
            Some(DeviceEvent::DefaultChanged {
                flow: DeviceFlow::Capture,
                role: DeviceRole::Communications,
                device_id: None
            })
        );
        assert!(default_changed(eAll, eConsole, Some("x".into())).is_none());
    }

    #[test]
    fn maps_property_changes_to_pycaw_keys() {
        assert_eq!(
            property_changed("x".into(), &PKEY_Device_FriendlyName),
            DeviceEvent::PropertyChanged {
                device_id: "x".into(),
                key: "{A45C254E-DF1C-4EFD-8020-67D146A850E0} 14".into()
            }
        );
    }

    #[test]
    fn device_subscription_registers_and_drops() {
        // Read-only: registers a listener, never changes audio state.
        drop(on_device_event(|_| {}).unwrap());
    }
}

use super::{Callback, MtaUsage, Subscription};
use crate::com::{com_guard, format_guid, is_self_initiated, win};
use crate::error::Result;
use crate::sessions::{
    matching_sessions, read_string, session_info, session_manager, AudioSession, SessionState,
    Target,
};
use windows::core::{implement, Interface, Ref, BOOL, GUID, PCWSTR};
use windows::Win32::Media::Audio::{
    AudioSessionDisconnectReason, AudioSessionState, DisconnectReasonDeviceRemoval,
    DisconnectReasonExclusiveModeOverride, DisconnectReasonFormatChanged,
    DisconnectReasonServerShutdown, DisconnectReasonSessionDisconnected,
    DisconnectReasonSessionLogoff, IAudioSessionControl, IAudioSessionControl2,
    IAudioSessionEvents, IAudioSessionEvents_Impl, IAudioSessionManager2,
    IAudioSessionNotification, IAudioSessionNotification_Impl, IAudioVolumeDuckNotification,
    IAudioVolumeDuckNotification_Impl,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    DeviceRemoval,
    ServerShutdown,
    FormatChanged,
    SessionLogoff,
    SessionDisconnected,
    ExclusiveModeOverride,
}

impl DisconnectReason {
    fn from_windows(reason: AudioSessionDisconnectReason) -> Option<Self> {
        [
            (DisconnectReasonDeviceRemoval, Self::DeviceRemoval),
            (DisconnectReasonServerShutdown, Self::ServerShutdown),
            (DisconnectReasonFormatChanged, Self::FormatChanged),
            (DisconnectReasonSessionLogoff, Self::SessionLogoff),
            (
                DisconnectReasonSessionDisconnected,
                Self::SessionDisconnected,
            ),
            (
                DisconnectReasonExclusiveModeOverride,
                Self::ExclusiveModeOverride,
            ),
        ]
        .into_iter()
        .find_map(|(windows, ours)| (windows == reason).then_some(ours))
    }
}

/// pycaw's `AudioSessionEvents` callbacks as one enum. `instance_id` says which session
/// fired, since one target can match several. `self_initiated` is true when a rucaw setter in
/// this process made the change.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    DisplayNameChanged {
        instance_id: String,
        display_name: String,
        self_initiated: bool,
    },
    IconPathChanged {
        instance_id: String,
        icon_path: String,
        self_initiated: bool,
    },
    VolumeChanged {
        instance_id: String,
        volume: f32,
        muted: bool,
        self_initiated: bool,
    },
    /// `changed_channel` is `None` when every channel changed.
    ChannelVolumeChanged {
        instance_id: String,
        channel_volumes: Vec<f32>,
        changed_channel: Option<u32>,
        self_initiated: bool,
    },
    GroupingChanged {
        instance_id: String,
        grouping_param: String,
        self_initiated: bool,
    },
    StateChanged {
        instance_id: String,
        state: SessionState,
    },
    Disconnected {
        instance_id: String,
        reason: DisconnectReason,
    },
}

/// pycaw's `IAudioVolumeDuckNotification`. `instance_id` is the communications session's
/// instance identifier, the same one `list_sessions` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DuckEvent {
    Duck {
        instance_id: String,
        active_session_count: u32,
    },
    Unduck {
        instance_id: String,
    },
}

/// Windows passes `(DWORD)-1` when every channel changed.
fn changed_channel(channel: u32) -> Option<u32> {
    (channel != u32::MAX).then_some(channel)
}

/// # Safety
/// `s` is null or a valid, NUL-terminated wide string for the duration of the callback.
unsafe fn wide(s: &PCWSTR) -> String {
    if s.is_null() {
        return String::new();
    }
    s.to_string().unwrap_or_default()
}

/// # Safety
/// `context` is null or valid for the duration of the callback.
unsafe fn self_initiated(context: *const GUID) -> bool {
    context.as_ref().is_some_and(is_self_initiated)
}

/// Receives new-session callbacks on an audio worker thread.
#[implement(IAudioSessionNotification)]
struct SessionCreatedNotifier {
    callback: Callback<AudioSession>,
}

impl IAudioSessionNotification_Impl for SessionCreatedNotifier_Impl {
    fn OnSessionCreated(&self, session: Ref<IAudioSessionControl>) -> windows::core::Result<()> {
        let event = session
            .ok()
            .and_then(|s| s.cast::<IAudioSessionControl2>())
            .ok()
            .and_then(|control| {
                let pid = unsafe { control.GetProcessId() }.ok()?;
                session_info(&control, pid, true)
            });
        if let Some(event) = event {
            self.callback.call(event);
        }
        Ok(())
    }
}

/// Receives one session's callbacks on an audio worker thread.
#[implement(IAudioSessionEvents)]
struct SessionEventsNotifier {
    // Shared by every session the target matched; callbacks may run on several threads.
    callback: Callback<SessionEvent>,
    instance_id: String,
}

impl SessionEventsNotifier_Impl {
    fn emit(&self, event: Option<SessionEvent>) {
        if let Some(event) = event {
            self.callback.call(event);
        }
    }
}

impl IAudioSessionEvents_Impl for SessionEventsNotifier_Impl {
    fn OnDisplayNameChanged(
        &self,
        name: &PCWSTR,
        context: *const GUID,
    ) -> windows::core::Result<()> {
        let event = unsafe {
            SessionEvent::DisplayNameChanged {
                instance_id: self.instance_id.clone(),
                display_name: wide(name),
                self_initiated: self_initiated(context),
            }
        };
        self.emit(Some(event));
        Ok(())
    }

    fn OnIconPathChanged(&self, path: &PCWSTR, context: *const GUID) -> windows::core::Result<()> {
        let event = unsafe {
            SessionEvent::IconPathChanged {
                instance_id: self.instance_id.clone(),
                icon_path: wide(path),
                self_initiated: self_initiated(context),
            }
        };
        self.emit(Some(event));
        Ok(())
    }

    fn OnSimpleVolumeChanged(
        &self,
        volume: f32,
        muted: BOOL,
        context: *const GUID,
    ) -> windows::core::Result<()> {
        let event = SessionEvent::VolumeChanged {
            instance_id: self.instance_id.clone(),
            volume,
            muted: muted.as_bool(),
            self_initiated: unsafe { self_initiated(context) },
        };
        self.emit(Some(event));
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        count: u32,
        volumes: *const f32,
        changed: u32,
        context: *const GUID,
    ) -> windows::core::Result<()> {
        // SAFETY: Windows passes `count` volumes, valid for the duration of the call.
        let channel_volumes = if volumes.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(volumes, count as usize) }.to_vec()
        };
        let event = SessionEvent::ChannelVolumeChanged {
            instance_id: self.instance_id.clone(),
            channel_volumes,
            changed_channel: changed_channel(changed),
            self_initiated: unsafe { self_initiated(context) },
        };
        self.emit(Some(event));
        Ok(())
    }

    fn OnGroupingParamChanged(
        &self,
        param: *const GUID,
        context: *const GUID,
    ) -> windows::core::Result<()> {
        let event = unsafe {
            SessionEvent::GroupingChanged {
                instance_id: self.instance_id.clone(),
                grouping_param: param.as_ref().map(format_guid).unwrap_or_default(),
                self_initiated: self_initiated(context),
            }
        };
        self.emit(Some(event));
        Ok(())
    }

    fn OnStateChanged(&self, state: AudioSessionState) -> windows::core::Result<()> {
        self.emit(
            SessionState::from_windows(state).map(|state| SessionEvent::StateChanged {
                instance_id: self.instance_id.clone(),
                state,
            }),
        );
        Ok(())
    }

    fn OnSessionDisconnected(
        &self,
        reason: AudioSessionDisconnectReason,
    ) -> windows::core::Result<()> {
        self.emit(DisconnectReason::from_windows(reason).map(|reason| {
            SessionEvent::Disconnected {
                instance_id: self.instance_id.clone(),
                reason,
            }
        }));
        Ok(())
    }
}

/// Receives ducking callbacks on an audio worker thread.
#[implement(IAudioVolumeDuckNotification)]
struct DuckNotifier {
    callback: Callback<DuckEvent>,
}

impl IAudioVolumeDuckNotification_Impl for DuckNotifier_Impl {
    fn OnVolumeDuckNotification(&self, id: &PCWSTR, count: u32) -> windows::core::Result<()> {
        self.callback.call(DuckEvent::Duck {
            instance_id: unsafe { wide(id) },
            active_session_count: count,
        });
        Ok(())
    }

    fn OnVolumeUnduckNotification(&self, id: &PCWSTR) -> windows::core::Result<()> {
        self.callback.call(DuckEvent::Unduck {
            instance_id: unsafe { wide(id) },
        });
        Ok(())
    }
}

/// Subscribes to new audio sessions on `device_id` (default render device when `None`); the
/// callback gets the session as `list_sessions` reports it (system sounds included).
/// `Ok(None)` when the device doesn't exist or can't be activated.
///
/// `callback` runs on a Windows notification thread: keep it short, and never drop the returned
/// [`Subscription`] from inside it (that deadlocks). Fails with `InvalidArgument` when called
/// from a single-threaded COM apartment (see [`Subscription`]).
pub fn on_session_created(
    device_id: Option<&str>,
    callback: impl Fn(AudioSession) + Send + Sync + 'static,
) -> Result<Option<Subscription>> {
    let _com = com_guard()?;
    let mta = MtaUsage::new()?;
    let callback = Callback::new(callback);
    let Some(manager) = session_manager(device_id)? else {
        return Ok(None);
    };
    let notifier: IAudioSessionNotification = SessionCreatedNotifier {
        callback: callback.clone(),
    }
    .into();
    unsafe {
        manager
            .RegisterSessionNotification(&notifier)
            .map_err(win("failed to register session notifications"))?;
        // Windows only starts sending new-session notifications once the manager has
        // enumerated its sessions at least once.
        let _ = manager.GetSessionEnumerator();
    }
    Ok(Some(Subscription::new(
        mta,
        &callback,
        (manager, notifier),
        |(manager, notifier): (IAudioSessionManager2, IAudioSessionNotification)| {
            // Failing here only means the device is gone; dropping `notifier` releases the
            // callback either way.
            let _ = unsafe { manager.UnregisterSessionNotification(&notifier) };
        },
    )))
}

/// Subscribes to volume, mute, metadata, state and disconnect changes on the sessions that
/// match `target` now (sessions created later aren't picked up). `Ok(None)` when nothing
/// matches.
///
/// `callback` runs on a Windows notification thread (possibly several at once, one per
/// session): keep it short, and never drop the returned [`Subscription`] from inside it (that
/// deadlocks). Fails with `InvalidArgument` when called from a single-threaded COM apartment
/// (see [`Subscription`]).
pub fn on_session_event(
    target: &Target,
    callback: impl Fn(SessionEvent) + Send + Sync + 'static,
) -> Result<Option<Subscription>> {
    // Taken first: it keeps COM initialized for as long as the controls below live.
    let _com = com_guard()?;
    let mta = MtaUsage::new()?;
    let callback = Callback::new(callback);
    let controls = matching_sessions(target)?;
    let mut registered: Vec<(IAudioSessionControl2, IAudioSessionEvents)> = Vec::new();
    for control in controls {
        let instance_id = read_string(unsafe { control.GetSessionInstanceIdentifier() });
        let notifier: IAudioSessionEvents = SessionEventsNotifier {
            callback: callback.clone(),
            instance_id,
        }
        .into();
        // A session that expired since it matched is skipped, like the setters skip it.
        if unsafe { control.RegisterAudioSessionNotification(&notifier) }.is_ok() {
            registered.push((control, notifier));
        }
    }
    if registered.is_empty() {
        return Ok(None);
    }
    Ok(Some(Subscription::new(
        mta,
        &callback,
        registered,
        |registered: Vec<(IAudioSessionControl2, IAudioSessionEvents)>| {
            for (control, notifier) in registered {
                let _ = unsafe { control.UnregisterAudioSessionNotification(&notifier) };
            }
        },
    )))
}

/// Subscribes to Windows ducking other sessions for a communications stream on `device_id`
/// (default render device when `None`). `Ok(None)` when the device doesn't exist or can't be
/// activated.
///
/// `callback` runs on a Windows notification thread: keep it short, and never drop the returned
/// [`Subscription`] from inside it (that deadlocks). Fails with `InvalidArgument` when called
/// from a single-threaded COM apartment (see [`Subscription`]).
pub fn on_duck_event(
    device_id: Option<&str>,
    callback: impl Fn(DuckEvent) + Send + Sync + 'static,
) -> Result<Option<Subscription>> {
    let _com = com_guard()?;
    let mta = MtaUsage::new()?;
    let callback = Callback::new(callback);
    let Some(manager) = session_manager(device_id)? else {
        return Ok(None);
    };
    let notifier: IAudioVolumeDuckNotification = DuckNotifier {
        callback: callback.clone(),
    }
    .into();
    // A null session id asks for every session's duck notifications.
    unsafe { manager.RegisterDuckNotification(PCWSTR::null(), &notifier) }
        .map_err(win("failed to register duck notifications"))?;
    Ok(Some(Subscription::new(
        mta,
        &callback,
        (manager, notifier),
        |(manager, notifier): (IAudioSessionManager2, IAudioVolumeDuckNotification)| {
            let _ = unsafe { manager.UnregisterDuckNotification(&notifier) };
        },
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::SessionTarget;

    #[test]
    fn maps_every_disconnect_reason() {
        for (windows, ours) in [
            (
                DisconnectReasonDeviceRemoval,
                DisconnectReason::DeviceRemoval,
            ),
            (
                DisconnectReasonServerShutdown,
                DisconnectReason::ServerShutdown,
            ),
            (
                DisconnectReasonFormatChanged,
                DisconnectReason::FormatChanged,
            ),
            (
                DisconnectReasonSessionLogoff,
                DisconnectReason::SessionLogoff,
            ),
            (
                DisconnectReasonSessionDisconnected,
                DisconnectReason::SessionDisconnected,
            ),
            (
                DisconnectReasonExclusiveModeOverride,
                DisconnectReason::ExclusiveModeOverride,
            ),
        ] {
            assert_eq!(DisconnectReason::from_windows(windows), Some(ours));
        }
        assert_eq!(
            DisconnectReason::from_windows(AudioSessionDisconnectReason(9)),
            None
        );
    }

    #[test]
    fn changed_channel_all_is_none() {
        assert_eq!(changed_channel(u32::MAX), None);
        assert_eq!(changed_channel(2), Some(2));
    }

    #[test]
    fn null_event_context_is_not_self_initiated() {
        assert!(!unsafe { self_initiated(std::ptr::null()) });
        assert!(unsafe { self_initiated(crate::com::event_context()) });
    }

    #[test]
    fn unmatched_target_subscribes_nothing() {
        // An empty instance id never matches (see `Matcher::matches`); registers nothing.
        let target = Target {
            session: SessionTarget::InstanceId(String::new()),
            device_id: None,
        };
        assert!(on_session_event(&target, |_| {}).unwrap().is_none());
    }

    #[test]
    fn missing_device_subscribes_nothing() {
        assert!(on_session_created(Some("no such device"), |_| {})
            .unwrap()
            .is_none());
        assert!(on_duck_event(Some("no such device"), |_| {})
            .unwrap()
            .is_none());
    }
}

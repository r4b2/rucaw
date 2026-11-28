use crate::com::{
    activate, com_guard, event_context, format_guid, is_missing_device, resolve_device,
    take_co_string, validate_volume, win,
};
use crate::error::{Error, Result};
use std::path::Path;
use windows::core::{Interface, GUID, HSTRING, PWSTR};
use windows::Win32::Foundation::{CloseHandle, S_OK};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    AudioSessionState, AudioSessionStateActive, AudioSessionStateExpired,
    AudioSessionStateInactive, IAudioSessionControl2, IAudioSessionEnumerator,
    IAudioSessionManager2, IChannelAudioVolume, ISimpleAudioVolume,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Lifecycle state of an audio session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionState {
    Inactive,
    Active,
    Expired,
}

impl SessionState {
    pub(crate) fn from_windows(state: AudioSessionState) -> Option<Self> {
        match state {
            s if s == AudioSessionStateInactive => Some(Self::Inactive),
            s if s == AudioSessionStateActive => Some(Self::Active),
            s if s == AudioSessionStateExpired => Some(Self::Expired),
            _ => None,
        }
    }
}

/// One audio session on a render device, as returned by [`list_sessions`].
#[derive(Debug, Clone, PartialEq)]
pub struct AudioSession {
    pub pid: u32,
    /// Executable file name; empty for the system sounds session.
    pub process_name: String,
    pub volume: f32,
    pub muted: bool,
    pub state: SessionState,
    /// May be empty or an indirect string such as `@%SystemRoot%\...`, exactly as Windows stores it.
    pub display_name: String,
    pub icon_path: String,
    /// `{XXXXXXXX-...}`; sessions that share one are grouped in the volume mixer.
    pub grouping_param: String,
    pub session_id: String,
    pub instance_id: String,
    pub is_system_sounds: bool,
}

/// Options for [`list_sessions`].
#[derive(Debug, Clone, Default)]
pub struct ListSessionsOptions {
    /// Default render endpoint when `None`.
    pub device_id: Option<String>,
    pub include_system_sounds: bool,
}

/// Which session(s) to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTarget {
    Pid(u32),
    /// Executable file name, matched case-insensitively.
    ProcessName(String),
    InstanceId(String),
}

/// A session selector plus the device to look on (default render endpoint when `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub session: SessionTarget,
    pub device_id: Option<String>,
}

/// Reads a COM-allocated string getter's result; empty when the getter failed.
pub(crate) fn read_string(result: windows::core::Result<PWSTR>) -> String {
    result
        .map(|raw| unsafe { take_co_string(raw) })
        .unwrap_or_default()
}

fn process_name_for_pid(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        // 32768 wide chars: the longest path the Win32 API can return.
        let mut buffer = vec![0u16; 32768];
        let mut size = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(handle);
        result.ok()?;
        let path = String::from_utf16_lossy(&buffer[..size as usize]);
        Path::new(&path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }
}

/// `Ok(None)` when the device is missing, disabled or unplugged.
pub(crate) fn session_manager(device_id: Option<&str>) -> Result<Option<IAudioSessionManager2>> {
    let Some(device) = resolve_device(device_id)? else {
        return Ok(None);
    };
    activate(&device, "failed to activate audio session manager")
}

/// Walks every audio session on `device_id` (default render endpoint when `None`), calling
/// `visit` with each session's control and process id (0 for system sounds). Sessions whose
/// control or pid can't be read are skipped rather than failing the whole call. A missing,
/// disabled or unplugged device yields an empty result.
fn each_session<T>(
    device_id: Option<&str>,
    mut visit: impl FnMut(&IAudioSessionControl2, u32) -> Option<T>,
) -> Result<Vec<T>> {
    // Declared first so it drops last, after every COM object below.
    let _com = com_guard()?;
    let Some(manager) = session_manager(device_id)? else {
        return Ok(Vec::new());
    };
    let mut results = Vec::new();
    unsafe {
        // A not-present endpoint can activate fine and only fail here.
        let session_enumerator: IAudioSessionEnumerator = match manager.GetSessionEnumerator() {
            Ok(enumerator) => enumerator,
            Err(e) if is_missing_device(&e) => return Ok(Vec::new()),
            Err(e) => return Err(win("failed to enumerate audio sessions")(e)),
        };
        let count = session_enumerator
            .GetCount()
            .map_err(win("failed to get audio session count"))?;
        for i in 0..count {
            let Ok(control) = session_enumerator.GetSession(i) else {
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = control2.GetProcessId() else {
                continue;
            };
            if let Some(value) = visit(&control2, pid) {
                results.push(value);
            }
        }
    }
    Ok(results)
}

/// Lists the audio sessions on a render device. Empty when the device is missing, disabled or unplugged;
/// the system sounds session is included only with `include_system_sounds`.
pub fn list_sessions(opts: &ListSessionsOptions) -> Result<Vec<AudioSession>> {
    each_session(opts.device_id.as_deref(), |control, pid| {
        session_info(control, pid, opts.include_system_sounds)
    })
}

/// Reads one session as `list_sessions` reports it. `None` for the system sounds session unless
/// `include_system_sounds`, and for any other session whose process has exited or can't be opened.
pub(crate) fn session_info(
    control: &IAudioSessionControl2,
    pid: u32,
    include_system_sounds: bool,
) -> Option<AudioSession> {
    unsafe {
        // IsSystemSoundsSession returns S_OK for yes and S_FALSE for no.
        let is_system_sounds = control.IsSystemSoundsSession() == S_OK;
        if is_system_sounds && !include_system_sounds {
            return None;
        }
        let process_name = if is_system_sounds {
            String::new()
        } else {
            process_name_for_pid(pid)?
        };
        let simple_volume = control.cast::<ISimpleAudioVolume>().ok()?;
        Some(AudioSession {
            pid,
            process_name,
            volume: simple_volume.GetMasterVolume().ok()?,
            muted: simple_volume.GetMute().ok()?.as_bool(),
            state: SessionState::from_windows(control.GetState().ok()?)?,
            display_name: read_string(control.GetDisplayName()),
            icon_path: read_string(control.GetIconPath()),
            grouping_param: control
                .GetGroupingParam()
                .map(|guid| format_guid(&guid))
                .unwrap_or_default(),
            session_id: read_string(control.GetSessionIdentifier()),
            instance_id: read_string(control.GetSessionInstanceIdentifier()),
            is_system_sounds,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Matcher {
    Pid(u32),
    ProcessName(String),
    InstanceId(String),
}

impl From<SessionTarget> for Matcher {
    fn from(t: SessionTarget) -> Self {
        match t {
            SessionTarget::Pid(p) => Self::Pid(p),
            SessionTarget::ProcessName(n) => Self::ProcessName(n),
            SessionTarget::InstanceId(i) => Self::InstanceId(i),
        }
    }
}

impl Matcher {
    #[cfg(test)]
    fn process(name: String) -> Self {
        Self::ProcessName(name)
    }

    /// True for a `ProcessName` matcher whose name equals `name`, ignoring ASCII case.
    fn matches_name(&self, name: &str) -> bool {
        matches!(self, Self::ProcessName(n) if n.eq_ignore_ascii_case(name))
    }

    /// Only `ProcessName` needs the owning process, so `Pid`/`InstanceId` still reach
    /// sessions whose process has exited or is inaccessible.
    fn matches(&self, control: &IAudioSessionControl2, pid: u32) -> bool {
        match self {
            Self::Pid(target) => *target == pid,
            Self::ProcessName(_) => {
                process_name_for_pid(pid).is_some_and(|n| self.matches_name(&n))
            }
            Self::InstanceId(id) => {
                !id.is_empty()
                    && read_string(unsafe { control.GetSessionInstanceIdentifier() }) == *id
            }
        }
    }
}

/// Calls `f` on every session matching `target`, collecting its `Some` results.
fn map_matching<T>(
    target: &Target,
    mut f: impl FnMut(&IAudioSessionControl2) -> Option<T>,
) -> Result<Vec<T>> {
    let matcher = Matcher::from(target.session.clone());
    each_session(target.device_id.as_deref(), |control, pid| {
        if matcher.matches(control, pid) {
            f(control)
        } else {
            None
        }
    })
}

/// The controls of every session matching `target`, e.g. to register notifications on.
/// Callers must keep COM initialized while they hold them.
pub(crate) fn matching_sessions(target: &Target) -> Result<Vec<IAudioSessionControl2>> {
    map_matching(target, |control| Some(control.clone()))
}

/// Calls `apply` on every session matching `target`; returns how many accepted it.
fn apply_to(
    target: &Target,
    mut apply: impl FnMut(&IAudioSessionControl2) -> windows::core::Result<()>,
) -> Result<usize> {
    Ok(map_matching(target, |control| apply(control).ok())?.len())
}

fn process_target(process_name: &str) -> Target {
    Target {
        session: SessionTarget::ProcessName(process_name.to_owned()),
        device_id: None,
    }
}

/// Sets the 0..1 volume of every session of `process_name` on the default render device.
/// Errors with `InvalidArgument` for a volume outside 0..1. Returns the number of sessions changed (0 when nothing matches or the device is missing).
pub fn set_process_volume(process_name: &str, volume: f32) -> Result<usize> {
    set_volume(&process_target(process_name), volume)
}

/// Mutes or unmutes every session of `process_name` on the default render device.
/// Returns the number of sessions changed (0 when nothing matches or the device is missing).
pub fn set_process_mute(process_name: &str, muted: bool) -> Result<usize> {
    set_mute(&process_target(process_name), muted)
}

/// Sets the 0..1 volume of every session matching `target`. Errors with `InvalidArgument` for a
/// volume outside 0..1. Returns the number of sessions changed (0 when nothing matches or the device is missing).
pub fn set_volume(target: &Target, volume: f32) -> Result<usize> {
    validate_volume(f64::from(volume))?;
    apply_to(target, |control| unsafe {
        control
            .cast::<ISimpleAudioVolume>()?
            .SetMasterVolume(volume, event_context())
    })
}

/// Mutes or unmutes every session matching `target`. Returns the number of sessions changed (0 when nothing matches or the device is missing).
pub fn set_mute(target: &Target, muted: bool) -> Result<usize> {
    apply_to(target, |control| unsafe {
        control
            .cast::<ISimpleAudioVolume>()?
            .SetMute(muted, event_context())
    })
}

/// One array of 0..1 channel volumes per matching session; sessions that can't be read are skipped.
pub fn get_channel_volumes(target: &Target) -> Result<Vec<Vec<f32>>> {
    map_matching(target, |control| unsafe {
        let channels = control.cast::<IChannelAudioVolume>().ok()?;
        (0..channels.GetChannelCount().ok()?)
            .map(|i| channels.GetChannelVolume(i).ok())
            .collect()
    })
}

/// One 0..1 peak per matching session; sessions without a meter are skipped.
pub fn get_peak(target: &Target) -> Result<Vec<f32>> {
    map_matching(target, |control| unsafe {
        control
            .cast::<IAudioMeterInformation>()
            .ok()?
            .GetPeakValue()
            .ok()
    })
}

/// A session without `channel` rejects it (`E_INVALIDARG`) and isn't counted.
pub fn set_channel_volume(target: &Target, channel: u32, volume: f32) -> Result<usize> {
    validate_volume(f64::from(volume))?;
    apply_to(target, |control| unsafe {
        control
            .cast::<IChannelAudioVolume>()?
            .SetChannelVolume(channel, volume, event_context())
    })
}

/// Accepts `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX` in either case, with or without braces.
fn parse_guid(value: &str) -> Result<GUID> {
    let inner = value
        .strip_prefix('{')
        .and_then(|v| v.strip_suffix('}'))
        .unwrap_or(value);
    GUID::try_from(inner).map_err(|_| {
        Error::InvalidArgument(format!(
            "grouping_param must be a GUID string, got {value:?}"
        ))
    })
}

/// Sets the display name of every session matching `target`. Returns the number of sessions changed (0 when nothing matches or the device is missing).
pub fn set_display_name(target: &Target, name: &str) -> Result<usize> {
    let name = HSTRING::from(name);
    apply_to(target, |control| unsafe {
        control.SetDisplayName(&name, event_context())
    })
}

/// Sets the icon path of every session matching `target`. Returns the number of sessions changed (0 when nothing matches or the device is missing).
pub fn set_icon_path(target: &Target, path: &str) -> Result<usize> {
    let path = HSTRING::from(path);
    apply_to(target, |control| unsafe {
        control.SetIconPath(&path, event_context())
    })
}

/// Sets the grouping GUID (`XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX`, braces optional) of every
/// session matching `target`; `InvalidArgument` if `param` is not a GUID. Returns the number of sessions changed (0 when nothing matches or the device is missing).
pub fn set_grouping_param(target: &Target, param: &str) -> Result<usize> {
    let guid = parse_guid(param)?;
    apply_to(target, |control| unsafe {
        control.SetGroupingParam(&guid, event_context())
    })
}

/// `opt_out = true` stops Windows from ducking this session when a communications stream starts.
pub fn set_ducking_preference(target: &Target, opt_out: bool) -> Result<usize> {
    apply_to(target, |control| unsafe {
        control.SetDuckingPreference(opt_out)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_state_maps_windows_constants() {
        assert_eq!(
            SessionState::from_windows(AudioSessionStateInactive),
            Some(SessionState::Inactive)
        );
        assert_eq!(
            SessionState::from_windows(AudioSessionStateActive),
            Some(SessionState::Active)
        );
        assert_eq!(
            SessionState::from_windows(AudioSessionStateExpired),
            Some(SessionState::Expired)
        );
        assert_eq!(SessionState::from_windows(AudioSessionState(7)), None);
    }

    #[test]
    fn guid_formats_braced_uppercase() {
        let guid = GUID::from_u128(0x6a1d3b2c_0000_4000_8000_00000000c0de);
        assert_eq!(format_guid(&guid), "{6A1D3B2C-0000-4000-8000-00000000C0DE}");
    }

    #[test]
    fn process_matcher_is_case_insensitive() {
        assert!(Matcher::process("Discord.exe".into()).matches_name("discord.EXE"));
        assert!(!Matcher::process("Discord.exe".into()).matches_name("other.exe"));
    }

    #[test]
    fn parse_guid_accepts_case_and_braces_and_round_trips() {
        let canonical = "{6A1D3B2C-0000-4000-8000-00000000C0DE}";
        for input in [
            canonical,
            "6a1d3b2c-0000-4000-8000-00000000c0de",
            "{6a1d3b2c-0000-4000-8000-00000000c0de}",
        ] {
            assert_eq!(format_guid(&parse_guid(input).unwrap()), canonical);
        }
        for bad in [
            "",
            "nope",
            "{6a1d3b2c-0000-4000-8000-00000000c0de",
            "6a1d3b2c00004000800000000000c0de",
        ] {
            assert!(parse_guid(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn set_volume_rejects_out_of_range_before_touching_audio() {
        let t = process_target("x.exe");
        assert!(matches!(
            set_volume(&t, f32::NAN),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            set_volume(&t, 1.5),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    #[ignore]
    fn live_list_excludes_system_sounds_by_default() {
        let s = list_sessions(&Default::default()).unwrap();
        assert!(s.iter().all(|x| !x.is_system_sounds));
        let all = list_sessions(&ListSessionsOptions {
            include_system_sounds: true,
            ..Default::default()
        })
        .unwrap();
        assert!(all.iter().any(|x| x.is_system_sounds));
    }

    #[test]
    #[ignore]
    fn live_set_process_volume_hits_every_session_and_restores() {
        let before = list_sessions(&Default::default()).unwrap();
        let name = before[0].process_name.clone();
        let mine: Vec<_> = before
            .iter()
            .filter(|s| s.process_name.eq_ignore_ascii_case(&name))
            .collect();
        let hit = set_process_volume(&name.to_uppercase(), 0.42);
        let after = list_sessions(&Default::default());
        // Restore every touched session to its own original volume before asserting.
        let restored: Vec<_> = mine
            .iter()
            .map(|s| {
                let t = Target {
                    session: SessionTarget::InstanceId(s.instance_id.clone()),
                    device_id: None,
                };
                set_volume(&t, s.volume)
            })
            .collect();
        assert_eq!(hit.unwrap(), mine.len());
        assert!(after
            .unwrap()
            .iter()
            .filter(|s| s.process_name.eq_ignore_ascii_case(&name))
            .all(|s| (s.volume - 0.42).abs() < 0.01));
        for r in restored {
            assert_eq!(r.unwrap(), 1);
        }
    }
}

// TODO(task 2-4): remove once consumers exist
#![allow(dead_code)]

use crate::error::{Error, Result};
use std::sync::OnceLock;
use windows::core::{Interface, GUID, HRESULT, HSTRING, PWSTR};
use windows::Win32::Foundation::{E_INVALIDARG, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    eConsole, eRender, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

pub(crate) fn validate_volume(volume: f64) -> Result<()> {
    if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
        return Err(Error::InvalidArgument(format!(
            "volume must be a finite number between 0 and 1, got {volume}"
        )));
    }
    Ok(())
}

/// `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`, uppercase: how Windows (and pycaw) print GUIDs.
pub(crate) fn format_guid(guid: &GUID) -> String {
    format!("{{{guid:?}}}")
}

/// Adapter for `.map_err(win("..."))`: wraps a `windows::core::Error` with what we were doing.
pub(crate) fn win(context: &str) -> impl FnOnce(windows::core::Error) -> Error {
    let context = context.to_owned();
    move |source| Error::Windows { context, source }
}

/// Random per process (pycaw magic's `uuid4` trick): every rucaw setter passes it as the
/// change's event context, so notifications can tell our own changes from external ones.
pub(crate) fn event_context() -> *const GUID {
    static EVENT_CONTEXT: OnceLock<GUID> = OnceLock::new();
    EVENT_CONTEXT.get_or_init(|| GUID::new().unwrap_or_default())
}

/// True when a notification's event context is ours, i.e. a rucaw setter in this process made it.
pub(crate) fn is_self_initiated(context: &GUID) -> bool {
    *context == unsafe { *event_context() }
}

/// RAII guard: initializes COM (MTA) for the calling thread on construction and
/// uninitializes on drop. Pairs one init/uninit per guard on the calling thread. A thread that is already STA (e.g. a GUI main thread) returns `RPC_E_CHANGED_MODE`: COM is usable there, but the init isn't ours to undo.
pub(crate) struct ComGuard {
    owns_init: bool,
}

impl ComGuard {
    pub(crate) fn new() -> windows::core::Result<Self> {
        match unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            Ok(()) => Ok(Self { owns_init: true }),
            Err(e) if e.code() == RPC_E_CHANGED_MODE => Ok(Self { owns_init: false }),
            Err(e) => Err(e),
        }
    }
}

pub(crate) fn com_guard() -> Result<ComGuard> {
    ComGuard::new().map_err(win("failed to initialize COM"))
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.owns_init {
            unsafe { CoUninitialize() };
        }
    }
}

/// Returned when a device doesn't exist: no default endpoint (e.g. a headless CI runner) or
/// an unknown device id. A legitimate "nothing there" state, not a failure.
pub(crate) const ERROR_NOT_FOUND_HRESULT: i32 = 0x8007_0490_u32 as i32;

pub(crate) fn device_enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(win("failed to create audio device enumerator"))
}

/// Maps "device not found" (plus any `also_missing` codes) to `Ok(None)`; every other
/// failure becomes an `Error`.
fn missing_as_none(
    result: windows::core::Result<IMMDevice>,
    context: &str,
    also_missing: &[HRESULT],
) -> Result<Option<IMMDevice>> {
    match result {
        Ok(device) => Ok(Some(device)),
        Err(e) if e.code().0 == ERROR_NOT_FOUND_HRESULT || also_missing.contains(&e.code()) => {
            Ok(None)
        }
        Err(e) => Err(win(context)(e)),
    }
}

pub(crate) fn default_device(flow: EDataFlow, role: ERole) -> Result<Option<IMMDevice>> {
    let enumerator = device_enumerator()?;
    missing_as_none(
        unsafe { enumerator.GetDefaultAudioEndpoint(flow, role) },
        "failed to get default audio endpoint",
        &[],
    )
}

/// `None` → the default render/console endpoint, matching the pre-device-aware behaviour.
pub(crate) fn resolve_device(device_id: Option<&str>) -> Result<Option<IMMDevice>> {
    match device_id {
        None => default_device(eRender, eConsole),
        Some(id) => {
            let enumerator = device_enumerator()?;
            missing_as_none(
                unsafe { enumerator.GetDevice(&HSTRING::from(id)) },
                "failed to get audio device",
                // A malformed id (e.g. "" or arbitrary text) is rejected with E_INVALIDARG
                // rather than E_NOTFOUND; to the caller it's equally "no such device".
                &[E_INVALIDARG],
            )
        }
    }
}

/// `AUDCLNT_E_DEVICE_INVALIDATED`: returned when activating a disabled, unplugged or
/// not-present endpoint. To the caller that's "no usable device", like not-found.
const DEVICE_INVALIDATED_HRESULT: i32 = 0x8889_0004_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)` / `ERROR_PATH_NOT_FOUND`: what activating or
/// enumerating a not-present (removed) endpoint actually returns in practice.
const FILE_NOT_FOUND_HRESULT: i32 = 0x8007_0002_u32 as i32;
const PATH_NOT_FOUND_HRESULT: i32 = 0x8007_0003_u32 as i32;

/// True for the errors a disabled, unplugged or removed endpoint returns. To the caller
/// that's "no usable device", not a failure.
pub(crate) fn is_missing_device(err: &windows::core::Error) -> bool {
    [
        DEVICE_INVALIDATED_HRESULT,
        ERROR_NOT_FOUND_HRESULT,
        FILE_NOT_FOUND_HRESULT,
        PATH_NOT_FOUND_HRESULT,
    ]
    .contains(&err.code().0)
}

/// Activates interface `T` on `device`. `Ok(None)` when the endpoint is disabled, unplugged
/// or gone.
pub(crate) fn activate<T: Interface>(device: &IMMDevice, context: &str) -> Result<Option<T>> {
    match unsafe { device.Activate::<T>(CLSCTX_ALL, None) } {
        Ok(interface) => Ok(Some(interface)),
        Err(e) if is_missing_device(&e) => Ok(None),
        Err(e) => Err(win(context)(e)),
    }
}

/// Converts and frees a string that a COM getter allocated with `CoTaskMemAlloc`.
///
/// # Safety
/// `raw` must be null or a `CoTaskMemAlloc`'d, NUL-terminated wide string the caller owns.
pub(crate) unsafe fn take_co_string(raw: PWSTR) -> String {
    if raw.is_null() {
        return String::new();
    }
    let value = String::from_utf16_lossy(raw.as_wide());
    CoTaskMemFree(Some(raw.0 as *const _));
    value
}

#[cfg(test)]
mod tests {
    use super::{com_guard, event_context, is_self_initiated, validate_volume, ComGuard};
    use crate::error::Error;
    use windows::core::GUID;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

    #[test]
    fn com_guard_owns_a_fresh_mta_init() {
        std::thread::spawn(|| assert!(ComGuard::new().unwrap().owns_init))
            .join()
            .unwrap();
    }

    #[test]
    fn com_guard_tolerates_an_sta_thread() {
        std::thread::spawn(|| unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let guard = ComGuard::new().unwrap();
            assert!(!guard.owns_init);
            drop(guard);
            CoUninitialize();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn only_our_event_context_is_self_initiated() {
        assert!(is_self_initiated(unsafe { &*event_context() }));
        assert!(!is_self_initiated(&GUID::zeroed()));
        assert!(!is_self_initiated(&GUID::from_u128(1)));
    }

    #[test]
    fn accepts_mid_range_volume() {
        assert!(validate_volume(0.5).is_ok());
    }

    #[test]
    fn rejects_below_zero() {
        assert!(validate_volume(-0.01).is_err());
    }

    #[test]
    fn rejects_above_one() {
        assert!(validate_volume(1.01).is_err());
    }

    #[test]
    fn validate_volume_rejects_out_of_range_and_nan() {
        assert!(validate_volume(0.0).is_ok());
        assert!(validate_volume(1.0).is_ok());
        assert!(matches!(validate_volume(1.01), Err(Error::InvalidArgument(_))));
        assert!(matches!(validate_volume(f64::NAN), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn com_guard_is_reentrant_on_one_thread() {
        for _ in 0..100 {
            let _g = com_guard().unwrap();
        }
    }

    #[test]
    fn com_guard_works_on_a_thread_already_in_sta() {
        std::thread::spawn(|| unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let _g = com_guard().unwrap();
        })
        .join()
        .unwrap();
    }
}

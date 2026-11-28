//! Change notifications. Each `on_*` function registers a COM callback and returns a
//! [`Subscription`]; dropping it unregisters.
//!
//! Callbacks run on a Windows audio notification thread, not the subscribing one. They must
//! return quickly (hand work off, e.g. through a channel) and must not drop their own
//! `Subscription`: Windows forbids unregistering from inside a notification callback and may
//! deadlock. A panic in a callback aborts the process, since it would unwind into Windows.

pub(crate) mod device;
pub(crate) mod endpoint;
pub(crate) mod session;

use crate::com::win;
use crate::error::{Error, Result};
use std::sync::Arc;
use windows::Win32::System::Com::{
    CoDecrementMTAUsage, CoGetApartmentType, CoIncrementMTAUsage, APTTYPE, APTTYPEQUALIFIER,
    APTTYPE_MAINSTA, APTTYPE_STA, CO_MTA_USAGE_COOKIE,
};

/// How each COM callback object holds the user's callback.
pub(crate) type Callback<T> = Arc<dyn Fn(T) + Send + Sync>;

/// Keeps the process MTA alive for a subscription's lifetime, independent of the subscribing
/// thread's own COM init. While it lives, any thread without COM init is an implicit MTA
/// member, so `Subscription::drop` can call into COM from whichever thread drops it.
pub(crate) struct MtaUsage(CO_MTA_USAGE_COOKIE);

// SAFETY: the cookie is an opaque token; CoDecrementMTAUsage accepts it from any thread.
unsafe impl Send for MtaUsage {}

impl MtaUsage {
    /// Fails with `InvalidArgument` on an STA thread: the COM objects registered there belong
    /// to that apartment and can't be released from another thread, so `Subscription` couldn't
    /// be `Send`. Subscribe from an MTA thread (or one without COM init) instead.
    pub(crate) fn new() -> Result<Self> {
        let (mut kind, mut qualifier) = (APTTYPE::default(), APTTYPEQUALIFIER::default());
        unsafe { CoGetApartmentType(&mut kind, &mut qualifier) }
            .map_err(win("failed to query COM apartment"))?;
        if kind == APTTYPE_STA || kind == APTTYPE_MAINSTA {
            return Err(Error::InvalidArgument(
                "notifications can't be subscribed from a single-threaded COM apartment".into(),
            ));
        }
        unsafe { CoIncrementMTAUsage() }
            .map(Self)
            .map_err(win("failed to keep the COM MTA alive"))
    }
}

impl Drop for MtaUsage {
    fn drop(&mut self) {
        let _ = unsafe { CoDecrementMTAUsage(self.0) };
    }
}

/// COM interface pointers an unregister step needs.
struct MtaObjects<T>(T);

// SAFETY: every object put here was created in the MTA (`MtaUsage::new` rejects STA threads),
// so its pointer is valid on any MTA thread, and the paired `MtaUsage` keeps the MTA alive and
// makes the dropping thread an (implicit) MTA member.
unsafe impl<T> Send for MtaObjects<T> {}

impl<T> MtaObjects<T> {
    fn into_inner(self) -> T {
        self.0
    }
}

/// A live notification registration. Dropping it unregisters the callback; it may be dropped
/// on any thread, but never from inside its own callback.
#[must_use = "dropping a Subscription unregisters it immediately"]
pub struct Subscription {
    unregister: Option<Box<dyn FnOnce() + Send>>,
    // Dropped after `unregister` has run, so COM stays usable for it.
    _mta: MtaUsage,
}

impl Subscription {
    /// `unregister` is a plain `fn` so it can't capture anything beyond `objects`.
    pub(crate) fn new<T: 'static>(mta: MtaUsage, objects: T, unregister: fn(T)) -> Self {
        let objects = MtaObjects(objects);
        Self {
            unregister: Some(Box::new(move || unregister(objects.into_inner()))),
            _mta: mta,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(unregister) = self.unregister.take() {
            unregister();
        }
    }
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Subscription")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::com::com_guard;
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};

    #[test]
    fn subscription_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Subscription>();
    }

    #[test]
    fn mta_usage_rejected_on_sta_thread() {
        std::thread::spawn(|| unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            assert!(matches!(MtaUsage::new(), Err(Error::InvalidArgument(_))));
            CoUninitialize();
        })
        .join()
        .unwrap();
    }

    #[test]
    fn unregister_runs_once_on_drop_from_another_thread() {
        let _com = com_guard().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let sub = Subscription::new(MtaUsage::new().unwrap(), tx, |tx| tx.send(()).unwrap());
        std::thread::spawn(move || drop(sub)).join().unwrap();
        assert!(rx.recv().is_ok());
        assert!(rx.try_recv().is_err());
    }
}

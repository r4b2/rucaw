//! Change notifications. Each `on_*` function registers a COM callback and returns a
//! [`Subscription`]; dropping it unregisters.
//!
//! Callbacks run on a Windows audio notification thread, not the subscribing one. They must
//! return quickly (hand work off, e.g. through a channel) and must not drop their own
//! `Subscription`: that deadlocks, since dropping waits for running callbacks to finish (and
//! Windows forbids unregistering from inside a notification callback anyway). A panic in a
//! callback is caught and discarded, since unwinding into Windows would abort the process.

pub(crate) mod device;
pub(crate) mod endpoint;
pub(crate) mod session;

use crate::com::win;
use crate::error::{Error, Result};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, PoisonError, RwLock};
use windows::Win32::System::Com::{
    CoDecrementMTAUsage, CoGetApartmentType, CoIncrementMTAUsage, APTTYPE, APTTYPEQUALIFIER,
    APTTYPE_MAINSTA, APTTYPE_STA, CO_MTA_USAGE_COOKIE,
};

/// Open while its subscription lives. Callbacks run under the read lock, so they still run in
/// parallel; closing takes the write lock, so it waits for running callbacks, and none start
/// afterwards. A poisoned lock can't occur in practice (callback panics are caught); its value is
/// used as-is rather than panicking in `Drop`.
#[derive(Clone)]
struct Gate(Arc<RwLock<bool>>);

impl Gate {
    fn close(&self) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = false;
    }
}

/// The user's callback as each COM callback object holds it, behind its subscription's gate.
pub(crate) struct Callback<T> {
    gate: Gate,
    f: Arc<dyn Fn(T) + Send + Sync>,
}

impl<T> Clone for Callback<T> {
    fn clone(&self) -> Self {
        Self {
            gate: self.gate.clone(),
            f: Arc::clone(&self.f),
        }
    }
}

impl<T> Callback<T> {
    pub(crate) fn new(f: impl Fn(T) + Send + Sync + 'static) -> Self {
        Self {
            gate: Gate(Arc::new(RwLock::new(true))),
            f: Arc::new(f),
        }
    }

    /// Calls the user's callback unless its subscription has been dropped.
    pub(crate) fn call(&self, event: T) {
        let open = self.gate.0.read().unwrap_or_else(PoisonError::into_inner);
        if *open {
            // Never unwind into Windows; the panic payload is dropped.
            let _ = catch_unwind(AssertUnwindSafe(|| (self.f)(event)));
        }
    }
}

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

/// A live notification registration. Dropping it waits for any running callback to return,
/// then unregisters: once `drop` returns, the callback never runs again. Subscribe and drop it
/// from MTA threads or threads without COM initialized, not from STA threads (subscribing on
/// one fails with `InvalidArgument`). Never drop it from inside its own callback, which
/// deadlocks.
#[must_use = "dropping a Subscription unregisters it immediately"]
pub struct Subscription {
    gate: Gate,
    unregister: Option<Box<dyn FnOnce() + Send>>,
    // Dropped after `unregister` has run, so COM stays usable for it.
    _mta: MtaUsage,
}

impl Subscription {
    /// `unregister` is a plain `fn` so it can't capture anything beyond `objects`.
    pub(crate) fn new<E, T: 'static>(
        mta: MtaUsage,
        callback: &Callback<E>,
        objects: T,
        unregister: fn(T),
    ) -> Self {
        let objects = MtaObjects(objects);
        Self {
            gate: callback.gate.clone(),
            unregister: Some(Box::new(move || unregister(objects.into_inner()))),
            _mta: mta,
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.gate.close();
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
        let callback = Callback::new(|_: ()| {});
        let sub = Subscription::new(MtaUsage::new().unwrap(), &callback, tx, |tx| {
            tx.send(()).unwrap()
        });
        std::thread::spawn(move || drop(sub)).join().unwrap();
        assert!(rx.recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn closed_gate_skips_the_callback() {
        let (tx, rx) = std::sync::mpsc::channel();
        let callback = Callback::new(move |n: u32| tx.send(n).unwrap());
        callback.call(1);
        callback.gate.close();
        callback.call(2);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn a_panicking_callback_does_not_propagate() {
        let callback = Callback::new(|()| panic!("boom"));
        callback.call(());
        callback.call(());
    }

    #[test]
    fn drop_waits_for_a_running_callback() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        let _com = com_guard().unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let callback = {
            let done = Arc::clone(&done);
            Callback::new(move |()| {
                started_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                done.store(true, Ordering::SeqCst);
            })
        };
        let sub = Subscription::new(MtaUsage::new().unwrap(), &callback, (), |()| {});
        let worker = std::thread::spawn({
            let callback = callback.clone();
            move || callback.call(())
        });
        started_rx.recv().unwrap();
        drop(sub);
        assert!(
            done.load(Ordering::SeqCst),
            "drop returned while the callback ran"
        );
        worker.join().unwrap();
    }
}

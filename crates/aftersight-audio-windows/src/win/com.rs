//! The COM apartment. WASAPI is called from several threads (the control
//! threads, the meeting poller, capture threads); each joins the
//! multithreaded apartment once and stays in it until the thread ends.

use std::cell::RefCell;

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

struct Joined(bool);

impl Drop for Joined {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx on this thread
            // (thread-local destructors run on the same thread).
            unsafe { CoUninitialize() };
        }
    }
}

thread_local! {
    static APARTMENT: RefCell<Option<Joined>> = const { RefCell::new(None) };
}

/// Joins the MTA on this thread, once. A thread already in a
/// single-threaded apartment keeps it; COM works there too.
pub(crate) fn ensure_mta() {
    APARTMENT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            // SAFETY: plain call with no reserved pointer.
            let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            *slot = Some(Joined(result.is_ok() && result != RPC_E_CHANGED_MODE));
        }
    });
}

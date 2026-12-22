//! Device changes (`IMMNotificationClient`): default device changed, device
//! added, removed, or its state changed. Each callback only posts a wake to
//! the supervisors, without waiting on any lock (`Wake::try_notify`), as
//! Microsoft requires of these callbacks. The supervisor decides what to
//! restart, at most once per 10 s.
//!
//! The registration lives on its own thread, which holds the enumerator and
//! the client, so the handle is `Send` and unregistering happens on the
//! thread that registered.

use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::Arc;
use std::thread::JoinHandle;

use aftersight_audio::engine::mic::Wake;
use aftersight_audio::AudioError;
use windows::core::{implement, PCWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    eCapture, eRender, EDataFlow, ERole, IMMNotificationClient, IMMNotificationClient_Impl,
    DEVICE_STATE,
};

use super::com::ensure_mta;
use super::endpoints::enumerator;

#[implement(IMMNotificationClient)]
struct Client {
    mic: Arc<Wake>,
    system: Option<Arc<Wake>>,
}

impl Client {
    fn wake(&self, flow: Option<EDataFlow>) {
        if flow.is_none_or(|flow| flow == eCapture) {
            let _ = self.mic.try_notify();
        }
        if flow.is_none_or(|flow| flow == eRender) {
            if let Some(system) = &self.system {
                let _ = system.try_notify();
            }
        }
    }
}

impl IMMNotificationClient_Impl for Client_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.wake(None);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.wake(None);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.wake(None);
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _: ERole,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.wake(Some(flow));
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        // Frequent (volume, names) and never a reason to restart.
        Ok(())
    }
}

/// A registered `IMMNotificationClient`. Dropping it unregisters.
pub struct DeviceNotifier {
    stop: Option<std::sync::mpsc::SyncSender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl DeviceNotifier {
    /// Registers a client that wakes `mic` for capture changes and `system`
    /// for render changes.
    ///
    /// # Errors
    ///
    /// [`AudioError::Device`] when the enumerator or the registration fails.
    pub fn register(mic: Arc<Wake>, system: Option<Arc<Wake>>) -> Result<Self, AudioError> {
        let (ready, registered) = sync_channel(1);
        let (stop, stopped) = sync_channel::<()>(1);
        let thread = std::thread::Builder::new()
            .name("aftersight-audio-notify".to_owned())
            .spawn(move || hold(mic, system, &ready, &stopped))
            .map_err(|_| AudioError::Device("could not start the device listener"))?;
        if let Ok(Ok(())) = registered.recv() {
            Ok(Self { stop: Some(stop), thread: Some(thread) })
        } else {
            let _ = thread.join();
            Err(AudioError::Device("could not listen for device changes"))
        }
    }
}

fn hold(
    mic: Arc<Wake>,
    system: Option<Arc<Wake>>,
    ready: &std::sync::mpsc::SyncSender<Result<(), AudioError>>,
    stopped: &Receiver<()>,
) {
    ensure_mta();
    let Ok(enumerator) = enumerator() else {
        let _ = ready.send(Err(AudioError::Device("no device enumerator")));
        return;
    };
    let client: IMMNotificationClient = Client { mic, system }.into();
    // SAFETY: registers a live client with a live enumerator; unregistered
    // below on this same thread, never from inside a callback.
    if unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.is_err() {
        let _ = ready.send(Err(AudioError::Device("registration failed")));
        return;
    }
    let _ = ready.send(Ok(()));
    let _ = stopped.recv();
    // SAFETY: balances the registration above.
    let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&client) };
}

impl Drop for DeviceNotifier {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

//! Audio sessions on every active endpoint (`IAudioSessionManager2`).

use windows::core::Interface;
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::{
    eCapture, eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2,
    IMMDevice,
};
use windows::Win32::System::Com::CLSCTX_ALL;

use super::endpoints::devices;
use crate::model::{Flow, Session};

fn sessions_of(device: &IMMDevice, flow: Flow, out: &mut Vec<Session>) {
    // SAFETY: activates the session manager of a live device.
    let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
    else {
        return;
    };
    // SAFETY: plain call on a live manager.
    let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else {
        return;
    };
    // SAFETY: as above.
    let count = unsafe { sessions.GetCount() }.unwrap_or(0);
    for index in 0..count {
        // SAFETY: `index` is below the count.
        let Ok(control) = (unsafe { sessions.GetSession(index) }) else {
            continue;
        };
        let Ok(control) = control.cast::<IAudioSessionControl2>() else {
            continue;
        };
        // SAFETY: plain queries on a live session control. The system
        // sounds session is not an app; `AUDCLNT_S_NO_SINGLE_PROCESS` still
        // returns the creating process.
        let (system_sounds, pid, state) = unsafe {
            (control.IsSystemSoundsSession() == S_OK, control.GetProcessId(), control.GetState())
        };
        if system_sounds {
            continue;
        }
        if let Ok(pid) = pid {
            let active = state.is_ok_and(|state| state == AudioSessionStateActive);
            out.push(Session { pid, flow, active });
        }
    }
}

/// Sessions on every active render and capture endpoint.
pub(crate) fn sessions() -> Vec<Session> {
    let mut out = Vec::new();
    for device in devices(eRender) {
        sessions_of(&device, Flow::Render, &mut out);
    }
    for device in devices(eCapture) {
        sessions_of(&device, Flow::Capture, &mut out);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn sessions_enumerate_without_error() {
        super::super::com::ensure_mta();
        for session in super::sessions() {
            assert!(session.pid > 0 || !session.active);
        }
    }
}

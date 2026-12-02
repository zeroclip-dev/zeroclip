//! Lightweight `IMMNotificationClient` watcher for Windows default audio device switches.
//!
//! When the user changes the default playback or capture device in Windows Sound Settings without
//! unplugging the previous device, WASAPI does not invalidate active streams with
//! `AUDCLNT_E_DEVICE_INVALIDATED` — they keep running silently on the old endpoint. Registering an
//! [`IMMNotificationClient`](https://learn.microsoft.com/en-us/windows/win32/api/mmdeviceapi/nn-mmdeviceapi-immnotificationclient)
//! lets each audio thread notice `OnDefaultDeviceChanged` for its `EDataFlow` (`eCapture` or
//! `eRender`) and `eConsole` role, and reopen cleanly.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, eConsole,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, IAgileObject, IAgileObject_Impl};
use windows_core::{PCWSTR, implement};
use zc_core::ports::SourceError;
use zc_win::error::WinResultExt;

/// COM callback that flips an atomic flag when the default console endpoint for `flow` changes.
/// Agile and panic-free so MMDevice can invoke it directly from its notification thread.
#[implement(IMMNotificationClient, IAgileObject)]
struct DefaultDeviceCallback {
    flow: EDataFlow,
    changed: Arc<AtomicBool>,
}

impl IAgileObject_Impl for DefaultDeviceCallback_Impl {}

impl IMMNotificationClient_Impl for DefaultDeviceCallback_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows_core::Result<()> {
        if matches_default_change(flow, role, self.flow) {
            self.changed.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows_core::Result<()> {
        Ok(())
    }
}

fn matches_default_change(flow: EDataFlow, role: ERole, wanted: EDataFlow) -> bool {
    flow == wanted && role == eConsole
}

/// RAII registration of an [`IMMNotificationClient`] on the current COM apartment.
/// Dropping it unregisters the callback cleanly before the enumerator is released.
pub(crate) struct DefaultDeviceWatcher {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
    changed: Arc<AtomicBool>,
}

impl DefaultDeviceWatcher {
    /// Registers a notification callback watching for default `eConsole` endpoint changes on
    /// `flow` (`eCapture` or `eRender`).
    pub(crate) fn new(flow: EDataFlow) -> Result<Self, SourceError> {
        let changed = Arc::new(AtomicBool::new(false));
        let client: IMMNotificationClient =
            DefaultDeviceCallback { flow, changed: Arc::clone(&changed) }.into();
        // SAFETY: COM is initialized on the calling thread's MTA; `client` is a valid COM object
        // implementing `IMMNotificationClient` and `IAgileObject`.
        let enumerator: IMMDeviceEnumerator = unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("MMDeviceEnumerator")?;
            enumerator
                .RegisterEndpointNotificationCallback(&client)
                .context("RegisterEndpointNotificationCallback")?;
            enumerator
        };
        Ok(Self { enumerator, client, changed })
    }

    /// Returns `true` once per observed default-device switch, clearing the flag.
    pub(crate) fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for DefaultDeviceWatcher {
    fn drop(&mut self) {
        // SAFETY: balances the registration in `new` while both COM objects are still alive.
        let _ = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.client) };
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Media::Audio::{eCapture, eCommunications, eMultimedia, eRender};

    use super::*;

    #[test]
    fn matches_only_requested_flow_and_console_role() {
        assert!(matches_default_change(eCapture, eConsole, eCapture));
        assert!(matches_default_change(eRender, eConsole, eRender));
        assert!(!matches_default_change(eRender, eConsole, eCapture));
        assert!(!matches_default_change(eCapture, eConsole, eRender));
        assert!(!matches_default_change(eCapture, eCommunications, eCapture));
        assert!(!matches_default_change(eRender, eMultimedia, eRender));
    }
}

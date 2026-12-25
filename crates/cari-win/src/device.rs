//! Notifications about the device behind an open handle, so a removable
//! drive can be ejected while Cari holds handles on it.
//!
//! Windows asks every holder of a handle on a drive before removing it
//! (`QueryRemove`); a handle still open when the callback returns makes
//! "Safely Remove Hardware" fail with "device in use". The callback runs on
//! a system thread: it must close the handles before returning, and must
//! never unregister a notification itself (that waits for the callback).

use std::ffi::c_void;
use std::io;
use std::ptr::null_mut;

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED,
    CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE, CM_NOTIFY_ACTION_DEVICEREMOVEPENDING,
    CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0, CM_NOTIFY_FILTER_0_0,
    CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, CM_Register_Notification, CM_Unregister_Notification,
    CR_SUCCESS, HCMNOTIFICATION,
};

/// What is happening to the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceEvent {
    /// Removal was requested: close every handle on it now.
    QueryRemove,
    /// The removal did not happen (someone vetoed it): reopen.
    RemoveCancelled,
    /// The device is gone (or going, surprise removal included).
    RemoveComplete,
}

type Callback = Box<dyn Fn(DeviceEvent) + Send + Sync>;

/// A registration; unregistered on drop. Never drop it from inside its own
/// callback.
pub struct DeviceNotification {
    handle: HCMNOTIFICATION,
    /// Read by the callback until unregistered.
    _callback: Box<Callback>,
}

// SAFETY: the notification handle may be unregistered from any thread; the
// callback it points to is `Send + Sync`.
unsafe impl Send for DeviceNotification {}

impl Drop for DeviceNotification {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful CM_Register_Notification
        // and is unregistered once; afterwards no callback runs, so the
        // boxed callback may be freed.
        unsafe { CM_Unregister_Notification(self.handle) };
    }
}

fn event_of(action: CM_NOTIFY_ACTION) -> Option<DeviceEvent> {
    match action {
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE => Some(DeviceEvent::QueryRemove),
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED => Some(DeviceEvent::RemoveCancelled),
        CM_NOTIFY_ACTION_DEVICEREMOVEPENDING | CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE => {
            Some(DeviceEvent::RemoveComplete)
        }
        _ => None,
    }
}

unsafe extern "system" fn on_notify(
    _notify: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    if let Some(event) = event_of(action) {
        // SAFETY: `context` is the `Box<Callback>` of a registration that
        // is still alive (unregistering waits for running callbacks).
        let callback = unsafe { &*context.cast::<Callback>() };
        callback(event);
    }
    // ERROR_SUCCESS: never veto a removal.
    0
}

/// Calls `on_event` when the device behind `handle` (a file, folder or
/// volume handle) is about to be or has been removed. `handle` must stay
/// open until [`DeviceEvent::QueryRemove`], or until the registration is
/// dropped.
pub fn watch_device_handle(handle: isize, on_event: Callback) -> io::Result<DeviceNotification> {
    let callback: Box<Callback> = Box::new(on_event);
    let filter = CM_NOTIFY_FILTER {
        cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
        Flags: 0,
        FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
        Reserved: 0,
        u: CM_NOTIFY_FILTER_0 {
            DeviceHandle: CM_NOTIFY_FILTER_0_0 {
                hTarget: handle as *mut c_void,
            },
        },
    };
    let mut out: HCMNOTIFICATION = null_mut();
    // SAFETY: `filter` is a valid filter; the context points at the boxed
    // callback, which lives (at a fixed address) as long as the
    // registration, which `DeviceNotification` unregisters before freeing it.
    let cr = unsafe {
        CM_Register_Notification(
            &filter,
            (&raw const *callback).cast(),
            Some(on_notify),
            &mut out,
        )
    };
    if cr != CR_SUCCESS {
        return Err(io::Error::other(format!(
            "CM_Register_Notification failed ({cr})"
        )));
    }
    Ok(DeviceNotification {
        handle: out,
        _callback: callback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_map_to_events() {
        assert_eq!(
            event_of(CM_NOTIFY_ACTION_DEVICEQUERYREMOVE),
            Some(DeviceEvent::QueryRemove)
        );
        assert_eq!(
            event_of(CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED),
            Some(DeviceEvent::RemoveCancelled)
        );
        assert_eq!(
            event_of(CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE),
            Some(DeviceEvent::RemoveComplete)
        );
        assert_eq!(event_of(0), None);
    }

    #[test]
    fn a_folder_handle_can_be_registered() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        // FILE_FLAG_BACKUP_SEMANTICS opens a folder.
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x0200_0000)
            .open(std::env::temp_dir())
            .expect("open temp dir");
        let reg = watch_device_handle(dir.as_raw_handle() as isize, Box::new(|_| {}));
        assert!(reg.is_ok(), "{:?}", reg.err());
    }
}

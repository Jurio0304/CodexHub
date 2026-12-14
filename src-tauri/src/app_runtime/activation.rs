//! One activation event per Windows session and release channel.
#![cfg(windows)]

use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tauri::{AppHandle, Manager, WindowEvent};
use windows_sys::Win32::{
    Foundation::{GetLastError, SetLastError, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{CreateEventW, SetEvent, WaitForSingleObject, INFINITE},
};

pub(super) struct Activation {
    event: OwnedHandle,
    closing: AtomicBool,
}

/// Reserve before Tauri setup so a second launch cannot start competing SSH workers.
pub(super) fn reserve(identifier: &str) -> io::Result<Option<Activation>> {
    if identifier.is_empty()
        || identifier.len() > 200
        || !identifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid CodexHub application identifier.",
        ));
    }
    let name: Vec<u16> = format!(r"Local\CodexHub.{identifier}.activate")
        .encode_utf16()
        .chain([0])
        .collect();
    // Auto-reset retains a pending activation even while the first window is starting.
    // SAFETY: name is NUL-terminated. Capture the creation result before any other API call.
    let (raw, status) = unsafe {
        SetLastError(0);
        let raw = CreateEventW(std::ptr::null(), 0, 0, name.as_ptr());
        (raw, GetLastError())
    };
    if raw.is_null() {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let activation = Activation {
        // SAFETY: CreateEventW returned a new, independently owned handle.
        event: unsafe { OwnedHandle::from_raw_handle(raw) },
        closing: AtomicBool::new(false),
    };
    if status == ERROR_ALREADY_EXISTS {
        activation.signal()?;
        return Ok(None);
    }
    Ok(Some(activation))
}

impl Activation {
    fn signal(&self) -> io::Result<()> {
        // SAFETY: The handle is borrowed for the duration of this call.
        if unsafe { SetEvent(self.event.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn wait(&self, timeout: u32) -> io::Result<bool> {
        // SAFETY: The caller holds an owning reference until the wait completes.
        match unsafe { WaitForSingleObject(self.event.as_raw_handle(), timeout) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }

    pub(super) fn listen(self, app: AppHandle) -> io::Result<()> {
        let window = app
            .get_webview_window(crate::MAIN_WINDOW_LABEL)
            .ok_or_else(|| io::Error::other("CodexHub main window is unavailable."))?;
        let activation = Arc::new(self);
        let shutdown = Arc::downgrade(&activation);
        // Hiding in the tray keeps the listener alive. Destruction releases its wait.
        window.on_window_event(move |event| {
            if matches!(event, WindowEvent::Destroyed) {
                if let Some(owner) = shutdown.upgrade() {
                    owner.closing.store(true, Ordering::Release);
                    let _ = owner.signal();
                }
            }
        });
        std::thread::Builder::new()
            .name("codexhub-activation".into())
            .spawn(move || {
                while let Ok(true) = activation.wait(INFINITE) {
                    if activation.closing.load(Ordering::Acquire) {
                        break;
                    }
                    let handle = app.clone();
                    if app
                        .run_on_main_thread(move || super::show_main_window(&handle))
                        .is_err()
                    {
                        break;
                    }
                }
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel() -> String {
        format!("test.{}", uuid::Uuid::new_v4().simple())
    }

    #[test]
    fn serial_launches_signal_the_owner_and_release_on_exit() {
        let id = channel();
        let owner = reserve(&id).unwrap().unwrap();
        for _ in 0..3 {
            assert!(reserve(&id).unwrap().is_none());
            assert!(owner.wait(0).unwrap());
            assert!(!owner.wait(0).unwrap());
        }
        drop(owner);
        assert!(reserve(&id).unwrap().is_some());
    }

    #[test]
    fn early_launches_coalesce_until_the_listener_starts() {
        let id = channel();
        let owner = reserve(&id).unwrap().unwrap();
        assert!(reserve(&id).unwrap().is_none());
        assert!(reserve(&id).unwrap().is_none());
        assert!(owner.wait(0).unwrap());
        assert!(!owner.wait(0).unwrap());
    }

    #[test]
    fn channels_do_not_share_activation() {
        let id = channel();
        let dev = format!("dev.{id}");
        let stable = format!("app.{id}");
        let a = reserve(&dev).unwrap().unwrap();
        let b = reserve(&stable).unwrap().unwrap();
        assert!(reserve(&dev).unwrap().is_none());
        assert!(a.wait(0).unwrap());
        assert!(!b.wait(0).unwrap());
        assert!(reserve(&stable).unwrap().is_none());
        assert!(b.wait(0).unwrap());
        assert!(!a.wait(0).unwrap());
    }
}

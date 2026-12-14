//! Bind an already-discovered OpenSSH forward without interrupting it.
//! Dropping OwnedHandle closes only our reference, never the user's SSH process.

#[cfg(windows)]
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{FILETIME, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        SystemInformation::GetSystemDirectoryW,
        Threading::{
            GetProcessId, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
            TerminateProcess, WaitForSingleObject, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        },
    },
};

#[cfg(any(windows, test))]
const INVALID: &str = "SSH process identity changed or could not be verified. Refresh Proxy.";

#[cfg(any(windows, test))]
fn creation_time(pid: u32, started: &str) -> Result<u64, String> {
    // Keep all 100 ns FILETIME ticks. Never compare a rounded timestamp.
    let ticks = started.parse::<u64>().map_err(|_| INVALID)?;
    if pid == 0 || ticks == 0 || ticks.to_string() != started {
        return Err(INVALID.into());
    }
    Ok(ticks)
}

#[cfg(any(windows, test))]
fn system_ssh(system: &str, image: &str) -> bool {
    let expected = format!(r"{system}\OpenSSH\ssh.exe");
    system.to_ascii_lowercase().ends_with(r"\system32") && expected.eq_ignore_ascii_case(image)
}

#[cfg(windows)]
pub(super) struct Attached {
    handle: OwnedHandle,
    pid: u32,
    started: u64,
}

#[cfg(windows)]
impl Attached {
    pub(super) fn open(pid: u32, started: &str) -> Result<Self, String> {
        let started = creation_time(pid, started)?;
        // SAFETY: OpenProcess returns either NULL or one new non-inheritable handle.
        let raw = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | PROCESS_TERMINATE,
                0,
                pid,
            )
        };
        if raw.is_null() {
            return Err("Cannot attach to the SSH process. Refresh Proxy.".into());
        }
        // SAFETY: No other owner exists. Every return path now closes this handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let process = Self {
            handle,
            pid,
            started,
        };
        process.verify()?;
        if !process.alive() {
            return Err(INVALID.into());
        }
        Ok(process)
    }

    fn verify(&self) -> Result<(), String> {
        let raw = self.handle.as_raw_handle();
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: The handle is borrowed from self and the four outputs are disjoint.
        let ok = unsafe {
            GetProcessId(raw) == self.pid
                && GetProcessTimes(raw, &mut created, &mut exited, &mut kernel, &mut user) != 0
        };
        let ticks = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        if !ok || ticks != self.started {
            return Err(INVALID.into());
        }

        // Use the OS path, not a caller-controlled SystemRoot or PATH entry.
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        // SAFETY: Both calls receive the actual capacity in UTF-16 code units.
        let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), len) };
        if n == 0 || n >= len {
            return Err(INVALID.into());
        }
        let system = String::from_utf16(&buf[..n as usize]).map_err(|_| INVALID)?;
        let ok = unsafe {
            QueryFullProcessImageNameW(raw, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len)
        };
        if ok == 0 || len == 0 || len as usize >= buf.len() {
            return Err(INVALID.into());
        }
        let image = String::from_utf16(&buf[..len as usize]).map_err(|_| INVALID)?;
        if !system_ssh(&system, &image) {
            return Err(INVALID.into());
        }
        Ok(())
    }

    fn running(&self, timeout_ms: u32) -> Result<bool, String> {
        // SAFETY: A process handle remains valid until this OwnedHandle is dropped.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), timeout_ms) } {
            WAIT_TIMEOUT => Ok(true),
            WAIT_OBJECT_0 => Ok(false),
            _ => Err("Cannot confirm the SSH process state.".into()),
        }
    }

    pub(super) fn alive(&self) -> bool {
        self.running(0).unwrap_or(false)
    }

    /// Only an explicit stop, pause or reconnect may end the attached SSH forward.
    pub(super) fn stop(&mut self) -> Result<(), String> {
        if !self.running(0)? {
            return Ok(());
        }
        self.verify()?;
        // SAFETY: Use the original verified object even if its numeric PID changes owner.
        let requested = unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) };
        if requested == 0 && self.running(0)? {
            return Err("Could not stop the attached SSH forward.".into());
        }
        if self.running(5000)? {
            return Err("Timed out waiting for the attached SSH forward to exit.".into());
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub(super) struct Attached;

#[cfg(not(windows))]
impl Attached {
    const UNSUPPORTED: &str = "Attaching to the existing supervisor requires Windows.";

    pub(super) fn open(_: u32, _: &str) -> Result<Self, String> {
        Err(Self::UNSUPPORTED.into())
    }

    pub(super) fn alive(&self) -> bool {
        false
    }

    pub(super) fn stop(&mut self) -> Result<(), String> {
        Err(Self::UNSUPPORTED.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_identity_keeps_filetime_precision() {
        let ticks = 134_420_966_761_234_567;
        assert_eq!(creation_time(42, "134420966761234567"), Ok(ticks));
        assert_ne!(creation_time(42, "134420966761234566"), Ok(ticks));
        assert!(creation_time(0, "1").is_err());
        for bad in ["", "0", "+1", "01", "1.0", " 1", "18446744073709551616"] {
            assert!(creation_time(42, bad).is_err());
        }
    }

    #[test]
    fn only_exact_system_openssh_image_matches() {
        let root = r"D:\Windows\System32";
        assert!(system_ssh(root, r"d:\WINDOWS\system32\OpenSSH\SSH.EXE"));
        for other in [
            r"C:\Windows\System32\OpenSSH\ssh.exe",
            r"D:\Windows\SysWOW64\OpenSSH\ssh.exe",
            r"D:\Windows\System32\other\ssh.exe",
            r"D:\Windows\System32\OpenSSH\ssh.exe.old",
            r"D:\Windows\System32\OpenSSH\ssh.exe\",
        ] {
            assert!(!system_ssh(root, other));
        }
    }
}

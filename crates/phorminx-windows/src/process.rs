//! Whether a process id still belongs to a running process. Used to ignore
//! registration files that an integration left behind when it stopped.

use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// True when `pid` names a process that has not exited. A process this
/// account may not query counts as running: it exists, so its file is not
/// stale, and the signed status check still decides whether to trust it.
pub fn process_is_running(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => handle,
        Err(error) => {
            // ERROR_ACCESS_DENIED: it exists but belongs to someone else.
            return error.code() == windows::Win32::Foundation::E_ACCESSDENIED;
        }
    };
    let mut code = 0u32;
    let queried = unsafe { GetExitCodeProcess(handle, &mut code) }.is_ok();
    let _ = unsafe { CloseHandle(handle) };
    queried && code == STILL_ACTIVE.0 as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_runs_and_unused_ids_do_not() {
        assert!(process_is_running(std::process::id()));
        assert!(!process_is_running(0));
        // Process ids are multiples of four; an odd id is never a process.
        assert!(!process_is_running(u32::MAX - 2));
    }
}

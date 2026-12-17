//! Detects whether the Marvel Rivals process is running to block mutating operations on locked pak files.

use std::sync::atomic::{AtomicBool, Ordering};

// Off in this crate's own tests, so whether the game happens to be open never decides one.
static CHECK_ENABLED: AtomicBool = AtomicBool::new(!cfg!(test));

pub fn set_check_enabled(enabled: bool) {
    CHECK_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Guard call sites use this; UI surfaces keep using `is_game_running()` so the
/// indicator stays truthful when the user toggles the check off.
pub fn should_block_for_game() -> bool {
    if !CHECK_ENABLED.load(Ordering::Relaxed) {
        return false;
    }
    is_game_running()
}

/// Shipping executable name — locks pak/ucas/utoc file handles while the game
/// runs. The launcher exe does not, so ignore it.
const GAME_PROCESS: &str = "Marvel-Win64-Shipping.exe";

/// Probe the OS process list and return true when the Marvel Rivals shipping
/// executable is running. Returns false when the list can't be read so callers fail open
/// (the backend command guards are the source of truth either way).
pub fn is_game_running() -> bool {
    !game_pids().is_empty()
}

/// The ids of every running game process, which name the logs still being written.
pub fn game_pids() -> Vec<u32> {
    pids_named(GAME_PROCESS)
}

/// Toolhelp opens no process: sysinfo keeps a handle to each, and a held handle keeps a
/// freed process snapshot listed under the game's name for as long as it is held.
#[cfg(windows)]
fn pids_named(exe: &str) -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let mut pids = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return pids;
        }
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let name = &entry.szExeFile;
            let name = &name[..name.iter().position(|&c| c == 0).unwrap_or(name.len())];
            // A process snapshot (PssCaptureSnapshot, as dump tools take) is a clone with no threads.
            if entry.cntThreads > 0 && String::from_utf16_lossy(name).eq_ignore_ascii_case(exe) {
                pids.push(entry.th32ProcessID);
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    pids
}

#[cfg(not(windows))]
fn pids_named(exe: &str) -> Vec<u32> {
    use std::sync::{LazyLock, Mutex};

    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System};

    /// Reused across polls to keep the process-name cache warm and avoid reallocating.
    static SYSTEM: LazyLock<Mutex<System>> = LazyLock::new(|| {
        Mutex::new(System::new_with_specifics(
            RefreshKind::nothing().with_processes(ProcessRefreshKind::nothing()),
        ))
    });

    let Ok(mut sys) = SYSTEM.lock() else {
        return Vec::new();
    };
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    sys.processes()
        .iter()
        .filter(|(_, p)| p.name().to_string_lossy().eq_ignore_ascii_case(exe))
        .map(|(pid, _)| pid.as_u32())
        .collect()
}

/// Short English error for mutating ops attempted while the game is running.
pub fn game_running_error() -> String {
    "Marvel Rivals is running! Close the game before modifying mods.".to_string()
}

#[cfg(all(test, windows))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::process::{Command, Stdio};

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ProcessSnapshotting::{
        HPSS, PSS_CAPTURE_VA_CLONE, PSS_QUERY_VA_CLONE_INFORMATION, PSS_VA_CLONE_INFORMATION,
        PssCaptureSnapshot, PssFreeSnapshot, PssQuerySnapshot,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessId, OpenProcess, PROCESS_ALL_ACCESS,
    };

    use super::pids_named;

    #[test]
    fn a_process_snapshot_is_not_a_running_process() {
        let mut child = Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let (pids, clone_pid) = unsafe {
            let process = OpenProcess(PROCESS_ALL_ACCESS, 0, child.id());
            assert!(!process.is_null());
            let mut snapshot: HPSS = std::ptr::null_mut();
            assert_eq!(
                PssCaptureSnapshot(process, PSS_CAPTURE_VA_CLONE, 0, &mut snapshot),
                0
            );
            let mut clone = PSS_VA_CLONE_INFORMATION {
                VaCloneHandle: std::ptr::null_mut(),
            };
            assert_eq!(
                PssQuerySnapshot(
                    snapshot,
                    PSS_QUERY_VA_CLONE_INFORMATION,
                    (&raw mut clone).cast(),
                    size_of::<PSS_VA_CLONE_INFORMATION>() as u32,
                ),
                0
            );
            let clone_pid = GetProcessId(clone.VaCloneHandle);
            let pids = pids_named("PING.EXE");
            PssFreeSnapshot(GetCurrentProcess(), snapshot);
            CloseHandle(process);
            (pids, clone_pid)
        };
        child.kill().unwrap();
        child.wait().unwrap();

        assert!(pids.contains(&child.id()), "{pids:?}");
        assert!(
            !pids.contains(&clone_pid),
            "the snapshot {clone_pid} counted as running: {pids:?}"
        );
    }
}

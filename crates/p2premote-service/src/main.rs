#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("p2premote-service is a Windows-only SYSTEM service.");
}

#[cfg(target_os = "windows")]
mod win_service {
    use std::ffi::OsStr;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary,
        TokenSessionId, TokenUIAccess, TOKEN_ALL_ACCESS,
    };
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    use windows::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
        SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
        SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
        SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW,
        SERVICE_WIN32_OWN_PROCESS,
    };
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, TerminateProcess,
        WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
    };

    const SERVICE_NAME: &str = "P2PRemoteService";

    static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
    static SESSION_CHANGED: AtomicBool = AtomicBool::new(false);
    static STATUS_HANDLE_RAW: AtomicUsize = AtomicUsize::new(0);

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn log_line(msg: &str) {
        let dir = std::env::var("PROGRAMDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"))
            .join("p2premote");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("service.log");
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "[p2premote-service] {msg}");
        }
    }

    fn report_status(
        handle: SERVICE_STATUS_HANDLE,
        state: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE,
    ) {
        let accepted = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepted,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: 2000,
        };
        unsafe {
            let _ = SetServiceStatus(handle, &status);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut std::ffi::c_void,
        _context: *mut std::ffi::c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                log_line("Received STOP/SHUTDOWN control from SCM");
                STOP_REQUESTED.store(true, Ordering::SeqCst);
                let raw = STATUS_HANDLE_RAW.load(Ordering::SeqCst);
                if raw != 0 {
                    report_status(SERVICE_STATUS_HANDLE(raw as *mut _), SERVICE_STOP_PENDING);
                }
                0
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                log_line("Received SESSIONCHANGE notification from SCM");
                SESSION_CHANGED.store(true, Ordering::SeqCst);
                0
            }
            SERVICE_CONTROL_INTERROGATE => 0,
            _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
        }
    }

    fn worker_exe_path() -> Option<PathBuf> {
        let cur = std::env::current_exe().ok()?;
        let dir = cur.parent()?;
        let candidate = dir.join("p2premote-daemon.exe");
        if candidate.exists() {
            return Some(candidate);
        }
        let fallback = dir.join("p2pkm-daemon.exe");
        if fallback.exists() {
            return Some(fallback);
        }
        None
    }

    fn spawn_worker_in_session(session_id: u32, exe: &PathBuf) -> Option<HANDLE> {
        unsafe {
            let mut cur_token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut cur_token).is_err() {
                log_line("OpenProcessToken failed");
                return None;
            }
            let mut dup_token = HANDLE::default();
            let dup_res = DuplicateTokenEx(
                cur_token,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut dup_token,
            );
            let _ = CloseHandle(cur_token);
            if dup_res.is_err() {
                log_line("DuplicateTokenEx failed");
                return None;
            }

            let sid = session_id;
            if SetTokenInformation(
                dup_token,
                TokenSessionId,
                (&sid as *const u32) as *const std::ffi::c_void,
                std::mem::size_of::<u32>() as u32,
            )
            .is_err()
            {
                log_line(&format!("SetTokenInformation(Session={session_id}) failed"));
                let _ = CloseHandle(dup_token);
                return None;
            }

            // Enable TokenUIAccess=1 (allowed for LocalSystem / SE_TCB_NAME) so SendInput
            // can inject into Windows 11 LogonUI.exe password box and elevated UAC windows!
            let ui_access: u32 = 1;
            if let Err(e) = SetTokenInformation(
                dup_token,
                TokenUIAccess,
                (&ui_access as *const u32) as *const std::ffi::c_void,
                std::mem::size_of::<u32>() as u32,
            ) {
                log_line(&format!("Warning: SetTokenInformation(TokenUIAccess=1) failed: {e}"));
            }

            let mut desktop_w = to_wide("winsta0\\default");
            let mut cmd_w = to_wide(&format!("\"{}\"", exe.display()));
            let mut si = STARTUPINFOW::default();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = PWSTR(desktop_w.as_mut_ptr());
            let mut pi = PROCESS_INFORMATION::default();

            let res = CreateProcessAsUserW(
                dup_token,
                PCWSTR::null(),
                PWSTR(cmd_w.as_mut_ptr()),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            );
            let _ = CloseHandle(dup_token);

            if let Err(e) = res {
                log_line(&format!("CreateProcessAsUserW failed in session {session_id}: {e}"));
                return None;
            }
            let _ = CloseHandle(pi.hThread);
            log_line(&format!(
                "Spawned {} (PID={}) in console session {}",
                exe.display(),
                pi.dwProcessId,
                session_id
            ));
            Some(pi.hProcess)
        }
    }

    fn kill_worker(handle: &mut Option<HANDLE>) {
        if let Some(h) = handle.take() {
            unsafe {
                let _ = TerminateProcess(h, 0);
                let _ = CloseHandle(h);
            }
        }
    }

    fn is_worker_alive(handle: &Option<HANDLE>) -> bool {
        if let Some(h) = handle {
            unsafe { WaitForSingleObject(*h, 0) != WAIT_OBJECT_0 }
        } else {
            false
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        let name_w = to_wide(SERVICE_NAME);
        let Ok(handle) =
            RegisterServiceCtrlHandlerExW(PCWSTR(name_w.as_ptr()), Some(service_ctrl_handler), None)
        else {
            log_line("RegisterServiceCtrlHandlerExW failed");
            return;
        };
        STATUS_HANDLE_RAW.store(handle.0 as usize, Ordering::SeqCst);
        report_status(handle, SERVICE_START_PENDING);
        log_line("P2PRemoteService starting...");
        report_status(handle, SERVICE_RUNNING);

        let mut worker: Option<HANDLE> = None;
        let mut current_session: u32 = u32::MAX;

        while !STOP_REQUESTED.load(Ordering::SeqCst) {
            let active_sid = WTSGetActiveConsoleSessionId();
            let _ = SESSION_CHANGED.swap(false, Ordering::SeqCst);
            let session_switched = active_sid != current_session;

            if active_sid != 0xFFFF_FFFF && (session_switched || !is_worker_alive(&worker)) {
                kill_worker(&mut worker);
                if let Some(exe) = worker_exe_path() {
                    worker = spawn_worker_in_session(active_sid, &exe);
                    if worker.is_some() {
                        current_session = active_sid;
                    }
                } else {
                    log_line("p2premote-daemon.exe not found next to p2premote-service.exe");
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }

        kill_worker(&mut worker);
        log_line("P2PRemoteService stopped cleanly.");
        report_status(handle, SERVICE_STOPPED);
    }

    pub fn run() {
        let mut name_w = to_wide(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(name_w.as_mut_ptr()),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW::default(),
        ];
        unsafe {
            if let Err(e) = StartServiceCtrlDispatcherW(table.as_ptr()) {
                eprintln!(
                    "StartServiceCtrlDispatcherW failed ({e}). Run via Windows Service Manager (scripts\\install-service.ps1)."
                );
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn main() {
    win_service::run();
}

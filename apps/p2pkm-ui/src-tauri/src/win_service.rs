#![cfg(target_os = "windows")]

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
    TokenUIAccess, TOKEN_ALL_ACCESS,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    SC_MANAGER_CONNECT, SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN,
    SERVICE_CONTROL_STOP, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, TerminateProcess,
    WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub const SERVICE_NAME: &str = "P2PRemoteService";
pub const INSTALL_DIR: &str = r"C:\Program Files\P2P Remote";
pub const INSTALLED_EXE: &str = r"C:\Program Files\P2P Remote\p2premote-ui.exe";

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
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| {
            std::env::var("PROGRAMDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from(r"C:\ProgramData"))
                .join("p2premote")
        });
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("service.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[p2premote-service] {msg}");
    }
}

fn hidden_cmd(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW.0);
    cmd
}

/// Checks current Windows Service state directly via Win32 SCM API (zero child processes, no console flash):
/// returns "running", "stopped", or "not_installed".
pub fn query_service_status() -> &'static str {
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return "not_installed";
        };
        let name_w = to_wide(SERVICE_NAME);
        let svc_res = OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS);
        let state = match svc_res {
            Ok(svc) => {
                let mut status = SERVICE_STATUS::default();
                let res = if QueryServiceStatus(svc, &mut status).is_ok() {
                    if status.dwCurrentState == SERVICE_RUNNING
                        || status.dwCurrentState == SERVICE_START_PENDING
                    {
                        "running"
                    } else {
                        "stopped"
                    }
                } else {
                    "stopped"
                };
                let _ = CloseServiceHandle(svc);
                res
            }
            Err(_) => "not_installed",
        };
        let _ = CloseServiceHandle(scm);
        state
    }
}

/// Launches the current executable elevated via UAC (`runas`) with the given CLI flag
/// (e.g. `"--install-service"` or `"--uninstall-service"`).
pub fn launch_elevated_self(arg: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let verb_w = to_wide("runas");
    let exe_w = to_wide(&exe.to_string_lossy());
    let arg_w = to_wide(arg);
    let res = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(arg_w.as_ptr()),
            PCWSTR::null(),
            SW_HIDE,
        )
    };
    if (res.0 as isize) <= 32 {
        Err(format!("UAC elevation canceled or failed (code={})", res.0 as isize))
    } else {
        Ok(())
    }
}

/// Runs inside an elevated (`--install-service`) process:
/// copies self to `C:\Program Files\P2P Remote\p2premote-ui.exe`, registers `P2PRemoteService`,
/// opens Windows Firewall, and starts the service.
pub fn install_and_start_service() -> Result<(), String> {
    log_line("Running --install-service...");
    let cur = std::env::current_exe().map_err(|e| e.to_string())?;
    let install_dir = PathBuf::from(INSTALL_DIR);
    let target_exe = PathBuf::from(INSTALLED_EXE);
    let _ = std::fs::create_dir_all(&install_dir);

    // Stop & remove any previous service instance
    let _ = hidden_cmd("sc.exe").args(["stop", SERVICE_NAME]).output();
    std::thread::sleep(Duration::from_millis(800));
    let _ = hidden_cmd("sc.exe").args(["delete", SERVICE_NAME]).output();
    std::thread::sleep(Duration::from_millis(500));

    // Copy self into Program Files (skip if already running from that exact path)
    let same_path = cur
        .canonicalize()
        .ok()
        .zip(target_exe.canonicalize().ok())
        .map(|(a, b)| a == b)
        .unwrap_or(false);
    if !same_path {
        std::fs::copy(&cur, &target_exe).map_err(|e| format!("Copy to Program Files failed: {e}"))?;
        if let Some(cur_dir) = cur.parent() {
            let src_cfg = cur_dir.join("config.json");
            let dst_cfg = install_dir.join("config.json");
            if src_cfg.exists() && !dst_cfg.exists() {
                let _ = std::fs::copy(&src_cfg, &dst_cfg);
            }
        }
    }

    let bin_path = format!("\"{}\" --service", target_exe.display());
    let create = hidden_cmd("sc.exe")
        .args([
            "create",
            SERVICE_NAME,
            "binPath=",
            &bin_path,
            "start=",
            "auto",
            "obj=",
            "LocalSystem",
            "DisplayName=",
            "P2P Remote System Service",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !create.status.success() {
        let msg = String::from_utf8_lossy(&create.stdout).to_string();
        log_line(&format!("sc create failed: {msg}"));
        return Err(msg);
    }

    let _ = hidden_cmd("sc.exe")
        .args([
            "description",
            SERVICE_NAME,
            "Enables P2P Remote mouse/keyboard control on Windows Lock Screen, Login Screen, and UAC prompts.",
        ])
        .output();

    let _ = hidden_cmd("netsh")
        .args(["advfirewall", "firewall", "delete", "rule", "name=P2P Remote Service"])
        .output();
    let _ = hidden_cmd("netsh")
        .args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            "name=P2P Remote Service",
            "dir=in",
            "action=allow",
            &format!("program={}", target_exe.display()),
            "enable=yes",
            "profile=private,domain",
        ])
        .output();

    let start = hidden_cmd("sc.exe")
        .args(["start", SERVICE_NAME])
        .output()
        .map_err(|e| e.to_string())?;
    if !start.status.success() {
        let msg = String::from_utf8_lossy(&start.stdout).to_string();
        log_line(&format!("sc start failed: {msg}"));
        return Err(msg);
    }

    log_line("P2PRemoteService installed and started successfully.");
    Ok(())
}

/// Runs inside an elevated (`--uninstall-service`) process.
pub fn uninstall_service() {
    log_line("Running --uninstall-service...");
    let _ = hidden_cmd("sc.exe").args(["stop", SERVICE_NAME]).output();
    std::thread::sleep(Duration::from_millis(800));
    let _ = hidden_cmd("sc.exe").args(["delete", SERVICE_NAME]).output();
    let _ = hidden_cmd("netsh")
        .args(["advfirewall", "firewall", "delete", "rule", "name=P2P Remote Service"])
        .output();
    log_line("P2PRemoteService uninstalled.");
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
        _ => 120,
    }
}

fn spawn_daemon_in_session(session_id: u32) -> Option<HANDLE> {
    let exe = std::env::current_exe().ok()?;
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
        let mut cmd_w = to_wide(&format!("\"{}\" --daemon", exe.display()));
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
            "Spawned {} --daemon (PID={}) in console session {}",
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
    log_line("P2PRemoteService starting (single-binary mode)...");
    report_status(handle, SERVICE_RUNNING);

    let mut worker: Option<HANDLE> = None;
    let mut current_session: u32 = u32::MAX;

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        let active_sid = WTSGetActiveConsoleSessionId();
        let _ = SESSION_CHANGED.swap(false, Ordering::SeqCst);
        let session_switched = active_sid != current_session;

        if active_sid != 0xFFFF_FFFF && (session_switched || !is_worker_alive(&worker)) {
            kill_worker(&mut worker);
            worker = spawn_daemon_in_session(active_sid);
            if worker.is_some() {
                current_session = active_sid;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    kill_worker(&mut worker);
    log_line("P2PRemoteService stopped cleanly.");
    report_status(handle, SERVICE_STOPPED);
}

pub fn run_scm_service() {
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
            log_line(&format!("StartServiceCtrlDispatcherW failed: {e}"));
        }
    }
}

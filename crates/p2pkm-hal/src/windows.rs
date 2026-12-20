use crate::{
    ClipboardContent, ClipboardProvider, DisplayInfo, HalError, HookControl, InputInjector,
    RawInputEvent, INJECTED_MAGIC_TAG,
};
use p2pkm_proto::MouseButton;
use rtrb::Producer;
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HANDLE, HGLOBAL, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
const MONITORINFOF_PRIMARY: u32 = 1;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
};
use windows::Win32::UI::Shell::{DragQueryFileW, DROPFILES, HDROP};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    VK_CONTROL, VK_ESCAPE, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, SetCursorPos,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLMHF_INJECTED,
    LLKHF_INJECTED, MSG, MSLLHOOKSTRUCT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
    WM_XBUTTONUP,
};

struct HookState {
    ctrl: Arc<HookControl>,
    prod: Producer<RawInputEvent>,
    last_pt: Option<(i32, i32)>,
    rem_x: f64,
    rem_y: f64,
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
}

#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
}

/// Raises Windows OS timer resolution from 15.625ms (64Hz) to 1ms (1000Hz) so headless
/// daemon / service loops wake up smoothly without 15ms quantization jitter.
pub fn enable_high_res_timer() {
    unsafe {
        let _ = timeBeginPeriod(1);
    }
}

pub fn enable_per_monitor_dpi() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn get_cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe {
        if GetCursorPos(&mut pt).is_ok() {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
}

/// Attaches the current thread (must have no windows/hooks) to the active Windows input desktop.
/// When running with `SYSTEM` privileges (via `p2premote-service`), this switches the thread onto
/// `Winlogon` (Windows 11 Lock Screen / LogonUI password box / UAC) so `SendInput` works.
pub fn attach_thread_to_active_input_desktop() -> Result<(), String> {
    unsafe {
        // MAXIMUM_ALLOWED (0x0200_0000), then GENERIC_ALL (0x1000_0000), then DESKTOP_ALL (0x01FF)
        let access_modes = [0x0200_0000_u32, 0x1000_0000_u32, 0x01FF_u32];
        let mut last_err = String::new();
        for access in access_modes {
            match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(access)) {
                Ok(hdesk) => {
                    let res = SetThreadDesktop(hdesk);
                    let _ = CloseDesktop(hdesk);
                    match res {
                        Ok(()) => return Ok(()),
                        Err(e) => last_err = format!("SetThreadDesktop(0x{access:x}) failed: {e}"),
                    }
                }
                Err(e) => last_err = format!("OpenInputDesktop(0x{access:x}) failed: {e}"),
            }
        }
        Err(last_err)
    }
}

/// Runs `SendInput` on a brand-new OS thread attached to the active input desktop (used when the
/// persistent injector thread gets `ERROR_BUSY` on `SetThreadDesktop` during Default <-> Winlogon switch).
fn send_inputs_on_fresh_desktop_thread(inputs: Vec<INPUT>) -> bool {
    std::thread::spawn(move || {
        if let Err(e) = attach_thread_to_active_input_desktop() {
            tracing::warn!(%e, "Fresh desktop thread failed to attach to input desktop");
            return false;
        }
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) > 0 }
    })
    .join()
    .unwrap_or(false)
}

/// Returns `true` if the active Windows input desktop is accessible to this process.
pub fn is_input_desktop_accessible() -> bool {
    get_cursor_pos().is_some()
}

pub fn set_cursor_pos(x: i32, y: i32) {
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

pub fn enumerate_displays() -> Result<Vec<DisplayInfo>, HalError> {
    enable_per_monitor_dpi();
    let mut displays: Vec<DisplayInfo> = Vec::new();
    let ptr = &mut displays as *mut Vec<DisplayInfo>;

    unsafe extern "system" fn enum_proc(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = &mut *(lparam.0 as *mut Vec<DisplayInfo>);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmonitor, &mut info).as_bool() {
            let mut dpi_x: u32 = 96;
            let mut dpi_y: u32 = 96;
            let _ = GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
            let r = info.rcMonitor;
            list.push(DisplayInfo {
                id: hmonitor.0 as u32,
                is_primary: (info.dwFlags & MONITORINFOF_PRIMARY) != 0,
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(0) as u32,
                height: (r.bottom - r.top).max(0) as u32,
                scale_factor: dpi_x as f32 / 96.0,
            });
        }
        BOOL(1)
    }

    let ok = unsafe { EnumDisplayMonitors(None, None, Some(enum_proc), LPARAM(ptr as isize)) };
    if !ok.as_bool() {
        return Err(HalError::DisplayEnum("EnumDisplayMonitors failed".into()));
    }
    Ok(displays)
}

#[inline]
unsafe fn is_panic_hotkey_down(vk: u32) -> bool {
    if vk != VK_ESCAPE.0 as u32 {
        return false;
    }
    let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
    let alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
    let shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
    ctrl && alt && shift
}

unsafe extern "system" fn mouse_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        if info.dwExtraInfo == INJECTED_MAGIC_TAG || (info.flags & LLMHF_INJECTED) != 0 {
            return CallNextHookEx(None, code, wparam, lparam);
        }

        let mut suppress = false;
        HOOK_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                suppress = st.ctrl.is_suppressed();
                let msg = wparam.0 as u32;
                match msg {
                    WM_MOUSEMOVE => {
                        if suppress {
                            let (rdx, rdy) = if let Some((cx, cy)) = get_cursor_pos() {
                                (info.pt.x - cx, info.pt.y - cy)
                            } else {
                                (0, 0)
                            };
                            let scale = st.ctrl.mouse_scale();
                            let total_x = (rdx as f64) * scale + st.rem_x;
                            let total_y = (rdy as f64) * scale + st.rem_y;
                            let dx = total_x.trunc() as i32;
                            let dy = total_y.trunc() as i32;
                            st.rem_x = total_x - (dx as f64);
                            st.rem_y = total_y - (dy as f64);
                            if dx != 0 || dy != 0 {
                                let _ = st.prod.push(RawInputEvent::MouseMove {
                                    dx,
                                    dy,
                                    abs_x: info.pt.x,
                                    abs_y: info.pt.y,
                                });
                                st.ctrl.notify_input();
                            }
                            return;
                        } else {
                            st.rem_x = 0.0;
                            st.rem_y = 0.0;
                            let (dx, dy) = match st.last_pt {
                                Some((lx, ly)) => (info.pt.x - lx, info.pt.y - ly),
                                None => (0, 0),
                            };
                            st.last_pt = Some((info.pt.x, info.pt.y));
                            let _ = st.prod.push(RawInputEvent::MouseMove {
                                dx,
                                dy,
                                abs_x: info.pt.x,
                                abs_y: info.pt.y,
                            });
                        }
                    }
                    WM_LBUTTONDOWN | WM_LBUTTONUP => {
                        let _ = st.prod.push(RawInputEvent::MouseButton {
                            button: MouseButton::Left,
                            pressed: msg == WM_LBUTTONDOWN,
                        });
                    }
                    WM_RBUTTONDOWN | WM_RBUTTONUP => {
                        let _ = st.prod.push(RawInputEvent::MouseButton {
                            button: MouseButton::Right,
                            pressed: msg == WM_RBUTTONDOWN,
                        });
                    }
                    WM_MBUTTONDOWN | WM_MBUTTONUP => {
                        let _ = st.prod.push(RawInputEvent::MouseButton {
                            button: MouseButton::Middle,
                            pressed: msg == WM_MBUTTONDOWN,
                        });
                    }
                    WM_XBUTTONDOWN | WM_XBUTTONUP => {
                        let xbtn = ((info.mouseData >> 16) & 0xFFFF) as u16;
                        let button = if xbtn == 1 {
                            MouseButton::X1
                        } else {
                            MouseButton::X2
                        };
                        let _ = st.prod.push(RawInputEvent::MouseButton {
                            button,
                            pressed: msg == WM_XBUTTONDOWN,
                        });
                    }
                    WM_MOUSEWHEEL => {
                        let delta = ((info.mouseData >> 16) as i16) as i32;
                        let _ = st.prod.push(RawInputEvent::MouseScroll { dx: 0, dy: delta });
                    }
                    WM_MOUSEHWHEEL => {
                        let delta = ((info.mouseData >> 16) as i16) as i32;
                        let _ = st.prod.push(RawInputEvent::MouseScroll { dx: delta, dy: 0 });
                    }
                    _ => {}
                }
                st.ctrl.notify_input();
            }
        });

        if suppress {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        if info.dwExtraInfo == INJECTED_MAGIC_TAG || (info.flags.0 & LLKHF_INJECTED.0) != 0 {
            return CallNextHookEx(None, code, wparam, lparam);
        }

        let msg = wparam.0 as u32;
        let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
        let released = matches!(msg, WM_KEYUP | WM_SYSKEYUP);

        // Emergency Panic Hotkey checked BEFORE suppression
        if pressed && is_panic_hotkey_down(info.vkCode) {
            HOOK_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.ctrl.trigger_panic();
                    let _ = st.prod.push(RawInputEvent::PanicHotkey);
                }
            });
            return CallNextHookEx(None, code, wparam, lparam);
        }

        // Configurable Pause/Resume Hotkey checked BEFORE suppression (works local, remote, or paused)
        if pressed || released {
            let extended = (info.flags.0 & 0x01) != 0;
            let hid_opt = if info.vkCode == 0x13 {
                Some(0x48) // VK_PAUSE
            } else {
                win_scancode_to_hid(info.scanCode as u16, extended)
            };
            if let Some(hid) = hid_opt {
                let ctrl = (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                let alt = (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0;
                let shift = (GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                let meta = ((GetAsyncKeyState(0x5B) as u16 & 0x8000) != 0)
                    || ((GetAsyncKeyState(0x5C) as u16 & 0x8000) != 0);
                let mut swallow_hotkey = false;
                HOOK_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        let (triggered, swallow) =
                            st.ctrl.check_pause_hotkey(hid, pressed, ctrl, alt, shift, meta);
                        if triggered {
                            let _ = st.prod.push(RawInputEvent::PauseHotkey);
                            st.ctrl.notify_input();
                        }
                        swallow_hotkey = swallow;
                    }
                });
                if swallow_hotkey {
                    return LRESULT(1);
                }
            }
        }

        let mut suppress = false;
        let is_modifier_vk = matches!(
            info.vkCode,
            0x10 | 0x11 | 0x12 | 0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5 | 0x5B | 0x5C
        );
        HOOK_STATE.with(|cell| {
            if let Some(st) = cell.borrow_mut().as_mut() {
                suppress = st.ctrl.is_suppressed();
                if suppress && (pressed || released) {
                    let extended = (info.flags.0 & 0x01) != 0;
                    if let Some(hid) = win_scancode_to_hid(info.scanCode as u16, extended) {
                        let _ = st.prod.push(RawInputEvent::Key {
                            hid_usage: hid,
                            pressed,
                        });
                        st.ctrl.notify_input();
                    }
                }
            }
        });

        // Never swallow modifier KeyUp locally so Alt/Ctrl/Shift/Win can never get stuck
        // if pressed before an edge crossing and released after.
        if suppress && !(released && is_modifier_vk) {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

/// Blocking message loop for Win32 Low-Level Hooks. Run on a dedicated thread.
pub fn run_hook_loop(ctrl: Arc<HookControl>, prod: Producer<RawInputEvent>) -> Result<(), HalError> {
    enable_per_monitor_dpi();
    HOOK_STATE.with(|cell| {
        *cell.borrow_mut() = Some(HookState {
            ctrl,
            prod,
            last_pt: get_cursor_pos(),
            rem_x: 0.0,
            rem_y: 0.0,
        });
    });

    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        let h_mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), None, 0)
            .map_err(|e| HalError::HookInstall(e.to_string()))?;
        let h_kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), None, 0)
            .map_err(|e| HalError::HookInstall(e.to_string()))?;

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnhookWindowsHookEx(h_mouse);
        let _ = UnhookWindowsHookEx(h_kbd);
    }
    Ok(())
}

const CURSOR_POS_UNKNOWN: i64 = i64::MIN;

#[inline]
fn pack_cursor_pos(x: i32, y: i32) -> i64 {
    ((x as i64) << 32) | (y as u32 as i64)
}

#[inline]
fn unpack_cursor_pos(v: i64) -> Option<(i32, i32)> {
    if v == CURSOR_POS_UNKNOWN {
        None
    } else {
        Some(((v >> 32) as i32, v as u32 as i32))
    }
}

enum InjectorCmd {
    MouseMove(i32, i32),
    MoveAbs(i32, i32),
    MouseScroll(i32, i32),
    SendInputOne(INPUT),
    RefreshInteractive,
}

#[inline]
fn clamp_to_win_displays(
    x: i32,
    y: i32,
    displays: &[DisplayInfo],
    fallback_vbounds: (i32, i32, i32, i32),
) -> (i32, i32) {
    if displays.is_empty() {
        let (min_x, min_y, max_x, max_y) = fallback_vbounds;
        return (x.clamp(min_x, max_x.max(min_x)), y.clamp(min_y, max_y.max(min_y)));
    }
    let mut best = (x, y);
    let mut best_dist = i64::MAX;
    for d in displays {
        let min_x = d.x;
        let min_y = d.y;
        let max_x = (d.x + d.width as i32 - 1).max(min_x);
        let max_y = (d.y + d.height as i32 - 1).max(min_y);
        let cx = x.clamp(min_x, max_x);
        let cy = y.clamp(min_y, max_y);
        if cx == x && cy == y {
            return (x, y);
        }
        let dx = (cx - x) as i64;
        let dy = (cy - y) as i64;
        let dist = dx * dx + dy * dy;
        if dist < best_dist {
            best_dist = dist;
            best = (cx, cy);
        }
    }
    best
}

pub struct WinInputInjector {
    held_keys: Mutex<HashSet<u16>>,
    held_buttons: Mutex<HashSet<MouseButton>>,
    button_held: Arc<AtomicBool>,
    tx: Mutex<std::sync::mpsc::Sender<InjectorCmd>>,
    desktop_interactive: Arc<AtomicBool>,
    cached_cursor: Arc<AtomicI64>,
    virtual_bounds: Arc<Mutex<((i32, i32, i32, i32), Vec<DisplayInfo>)>>,
}

#[inline]
unsafe fn send_inputs_with_reattach(
    inputs: &[INPUT],
    send_denied_until: &mut Option<std::time::Instant>,
    desktop_interactive: &AtomicBool,
) -> bool {
    let sent = SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
    if sent > 0 {
        *send_denied_until = None;
        desktop_interactive.store(true, Ordering::Relaxed);
        return true;
    }
    let err = std::io::Error::last_os_error();
    let reattached = attach_thread_to_active_input_desktop();
    let retry = if reattached.is_ok() {
        SendInput(inputs, std::mem::size_of::<INPUT>() as i32)
    } else {
        0
    };
    if retry > 0 {
        *send_denied_until = None;
        desktop_interactive.store(true, Ordering::Relaxed);
        return true;
    }
    if send_inputs_on_fresh_desktop_thread(inputs.to_vec()) {
        *send_denied_until = None;
        desktop_interactive.store(true, Ordering::Relaxed);
        return true;
    }
    *send_denied_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
    desktop_interactive.store(false, Ordering::Relaxed);
    tracing::warn!(%err, ?reattached, "WinInputInjector SendInput returned 0 even on fresh desktop thread");
    false
}

impl WinInputInjector {
    pub fn new() -> Arc<Self> {
        enable_high_res_timer();
        enable_per_monitor_dpi();
        let (tx, rx) = std::sync::mpsc::channel::<InjectorCmd>();
        let desktop_interactive = Arc::new(AtomicBool::new(true));
        let button_held = Arc::new(AtomicBool::new(false));
        let cached_cursor = Arc::new(AtomicI64::new(
            get_cursor_pos()
                .map(|(x, y)| pack_cursor_pos(x, y))
                .unwrap_or(CURSOR_POS_UNKNOWN),
        ));
        let initial_vbounds = unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            (vx, vy, vx + vw - 1, vy + vh - 1)
        };
        let initial_displays = enumerate_displays().unwrap_or_default();
        let virtual_bounds = Arc::new(Mutex::new((initial_vbounds, initial_displays)));
        let interactive_bg = Arc::clone(&desktop_interactive);
        let cursor_bg = Arc::clone(&cached_cursor);
        let button_held_bg = Arc::clone(&button_held);
        let vbounds_bg = Arc::clone(&virtual_bounds);
        std::thread::Builder::new()
            .name("p2premote-win-injector".into())
            .spawn(move || {
                // Elevate injector thread priority so DWM/window drags stay silky smooth,
                // while avoiding USER32 window creation so SetThreadDesktop(Winlogon) works.
                unsafe {
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let mut send_denied_until: Option<std::time::Instant> = None;
                let mut pending_cmd: Option<InjectorCmd> = None;
                let mut last_drag_send =
                    std::time::Instant::now() - std::time::Duration::from_millis(20);
                // Smooth 3ms (~333Hz) pacing ONLY while a mouse button is held so Win11 DWM
                // modal window-drag loops never overflow while keeping drag latency imperceptible (<3ms).
                // Normal pointer movement (no button held) runs with 0ms delay!
                const DRAG_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(3);
                loop {
                    let cmd = match pending_cmd.take() {
                        Some(c) => c,
                        None => match rx.recv() {
                            Ok(c) => c,
                            Err(_) => break,
                        },
                    };
                    match cmd {
                        InjectorCmd::MouseMove(mut dx, mut dy) => {
                            // Coalesce back-to-back queued mouse moves into a single SendInput.
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    InjectorCmd::MouseMove(nx, ny) => {
                                        dx = dx.saturating_add(nx);
                                        dy = dy.saturating_add(ny);
                                    }
                                    other => {
                                        pending_cmd = Some(other);
                                        break;
                                    }
                                }
                            }
                            // When dragging (mouse button held) and no non-move command is waiting,
                            // coalesce deltas up to DRAG_MIN_INTERVAL so DWM never chokes.
                            if pending_cmd.is_none() && button_held_bg.load(Ordering::Relaxed) {
                                let elapsed = last_drag_send.elapsed();
                                if elapsed < DRAG_MIN_INTERVAL {
                                    let deadline = std::time::Instant::now()
                                        + (DRAG_MIN_INTERVAL - elapsed);
                                    loop {
                                        let now = std::time::Instant::now();
                                        if now >= deadline {
                                            break;
                                        }
                                        match rx.recv_timeout(deadline - now) {
                                            Ok(InjectorCmd::MouseMove(nx, ny)) => {
                                                dx = dx.saturating_add(nx);
                                                dy = dy.saturating_add(ny);
                                            }
                                            Ok(other) => {
                                                pending_cmd = Some(other);
                                                break;
                                            }
                                            Err(_) => break,
                                        }
                                    }
                                }
                                last_drag_send = std::time::Instant::now();
                            }
                            if dx != 0 || dy != 0 {
                                let input = INPUT {
                                    r#type: INPUT_MOUSE,
                                    Anonymous: INPUT_0 {
                                        mi: MOUSEINPUT {
                                            dx,
                                            dy,
                                            mouseData: 0,
                                            dwFlags: MOUSEEVENTF_MOVE,
                                            time: 0,
                                            dwExtraInfo: INJECTED_MAGIC_TAG,
                                        },
                                    },
                                };
                                unsafe {
                                    if send_inputs_with_reattach(
                                        &[input],
                                        &mut send_denied_until,
                                        &interactive_bg,
                                    ) {
                                        if let Some((cx, cy)) = get_cursor_pos() {
                                            cursor_bg.store(
                                                pack_cursor_pos(cx, cy),
                                                Ordering::Release,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        InjectorCmd::MouseScroll(mut dx, mut dy) => {
                            // Coalesce back-to-back queued scroll events for smooth, responsive scrolling.
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    InjectorCmd::MouseScroll(nx, ny) => {
                                        dx = dx.saturating_add(nx);
                                        dy = dy.saturating_add(ny);
                                    }
                                    other => {
                                        pending_cmd = Some(other);
                                        break;
                                    }
                                }
                            }
                            let mut buf = [INPUT::default(); 2];
                            let mut len = 0usize;
                            if dy != 0 {
                                buf[len] = INPUT {
                                    r#type: INPUT_MOUSE,
                                    Anonymous: INPUT_0 {
                                        mi: MOUSEINPUT {
                                            dx: 0,
                                            dy: 0,
                                            mouseData: dy as u32,
                                            dwFlags: MOUSEEVENTF_WHEEL,
                                            time: 0,
                                            dwExtraInfo: INJECTED_MAGIC_TAG,
                                        },
                                    },
                                };
                                len += 1;
                            }
                            if dx != 0 {
                                buf[len] = INPUT {
                                    r#type: INPUT_MOUSE,
                                    Anonymous: INPUT_0 {
                                        mi: MOUSEINPUT {
                                            dx: 0,
                                            dy: 0,
                                            mouseData: dx as u32,
                                            dwFlags: MOUSEEVENTF_HWHEEL,
                                            time: 0,
                                            dwExtraInfo: INJECTED_MAGIC_TAG,
                                        },
                                    },
                                };
                                len += 1;
                            }
                            if len > 0 {
                                unsafe {
                                    send_inputs_with_reattach(
                                        &buf[..len],
                                        &mut send_denied_until,
                                        &interactive_bg,
                                    );
                                }
                            }
                        }
                        InjectorCmd::SendInputOne(input) => unsafe {
                            send_inputs_with_reattach(
                                &[input],
                                &mut send_denied_until,
                                &interactive_bg,
                            );
                        },
                        InjectorCmd::MoveAbs(x, y) => unsafe {
                            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
                            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
                            let fresh_disps = enumerate_displays().unwrap_or_default();
                            if let Ok(mut vb) = vbounds_bg.lock() {
                                vb.0 = (vx, vy, vx + vw - 1, vy + vh - 1);
                                if !fresh_disps.is_empty() {
                                    vb.1 = fresh_disps;
                                }
                            }
                            let norm_x = (((x - vx) as f64 / vw as f64) * 65535.0).round() as i32;
                            let norm_y = (((y - vy) as f64 / vh as f64) * 65535.0).round() as i32;
                            let input = INPUT {
                                r#type: INPUT_MOUSE,
                                Anonymous: INPUT_0 {
                                    mi: MOUSEINPUT {
                                        dx: norm_x,
                                        dy: norm_y,
                                        mouseData: 0,
                                        dwFlags: MOUSEEVENTF_MOVE
                                            | MOUSEEVENTF_ABSOLUTE
                                            | MOUSEEVENTF_VIRTUALDESK,
                                        time: 0,
                                        dwExtraInfo: INJECTED_MAGIC_TAG,
                                    },
                                },
                            };
                            if !send_inputs_with_reattach(
                                &[input],
                                &mut send_denied_until,
                                &interactive_bg,
                            ) {
                                let _ = SetCursorPos(x, y);
                            }
                            if let Some((cx, cy)) = get_cursor_pos() {
                                cursor_bg.store(pack_cursor_pos(cx, cy), Ordering::Release);
                            }
                        },
                        InjectorCmd::RefreshInteractive => {
                            let mut last_disps_refresh = false;
                            unsafe {
                                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
                                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
                                let new_b = (vx, vy, vx + vw - 1, vy + vh - 1);
                                if let Ok(mut vb) = vbounds_bg.lock() {
                                    if vb.0 != new_b || vb.1.is_empty() {
                                        vb.0 = new_b;
                                        last_disps_refresh = true;
                                    }
                                }
                            }
                            if last_disps_refresh {
                                if let Ok(fresh) = enumerate_displays() {
                                    if !fresh.is_empty() {
                                        if let Ok(mut vb) = vbounds_bg.lock() {
                                            vb.1 = fresh;
                                        }
                                    }
                                }
                            }
                            let denied = send_denied_until
                                .map(|until| std::time::Instant::now() < until)
                                .unwrap_or(false);
                            let ok = if denied {
                                false
                            } else if let Some((cx, cy)) = get_cursor_pos() {
                                cursor_bg.store(pack_cursor_pos(cx, cy), Ordering::Release);
                                true
                            } else if attach_thread_to_active_input_desktop().is_ok() {
                                if let Some((cx, cy)) = get_cursor_pos() {
                                    cursor_bg.store(pack_cursor_pos(cx, cy), Ordering::Release);
                                }
                                true
                            } else {
                                false
                            };
                            interactive_bg.store(ok, Ordering::Release);
                        }
                    }
                }
            })
            .expect("Failed to spawn Windows injector thread");

        Arc::new(Self {
            held_keys: Mutex::new(HashSet::new()),
            held_buttons: Mutex::new(HashSet::new()),
            button_held,
            tx: Mutex::new(tx),
            desktop_interactive,
            cached_cursor,
            virtual_bounds,
        })
    }

    fn send_cmd(&self, cmd: InjectorCmd) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(cmd);
        }
    }
}

impl InputInjector for WinInputInjector {
    fn inject_mouse_move(&self, dx: i32, dy: i32) {
        // Optimistically advance the cached atomic cursor position (clamped to actual per-monitor
        // display rects so L-shaped multi-monitor edges clamp identically to the Windows kernel)
        // with zero Win32 GetCursorPos syscalls on Tokio threads.
        if let Some((px, py)) = unpack_cursor_pos(self.cached_cursor.load(Ordering::Acquire)) {
            let tx = px.saturating_add(dx);
            let ty = py.saturating_add(dy);
            let (nx, ny) = if let Ok(vb) = self.virtual_bounds.lock() {
                clamp_to_win_displays(tx, ty, &vb.1, vb.0)
            } else {
                (tx, ty)
            };
            self.cached_cursor
                .store(pack_cursor_pos(nx, ny), Ordering::Release);
        }
        self.send_cmd(InjectorCmd::MouseMove(dx, dy));
    }

    fn inject_mouse_abs(&self, x: i32, y: i32) {
        self.cached_cursor
            .store(pack_cursor_pos(x, y), Ordering::Release);
        self.send_cmd(InjectorCmd::MoveAbs(x, y));
    }

    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) {
        {
            let mut guard = self.held_buttons.lock().unwrap();
            if pressed {
                guard.insert(button);
            } else {
                guard.remove(&button);
            }
            self.button_held.store(!guard.is_empty(), Ordering::Relaxed);
        }
        let (flags, mouse_data) = match (button, pressed) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::X1, true) => (MOUSEEVENTF_XDOWN, 1),
            (MouseButton::X1, false) => (MOUSEEVENTF_XUP, 1),
            (MouseButton::X2, true) => (MOUSEEVENTF_XDOWN, 2),
            (MouseButton::X2, false) => (MOUSEEVENTF_XUP, 2),
        };
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECTED_MAGIC_TAG,
                },
            },
        };
        self.send_cmd(InjectorCmd::SendInputOne(input));
    }

    fn inject_mouse_scroll(&self, dx: i32, dy: i32) {
        if dx != 0 || dy != 0 {
            self.send_cmd(InjectorCmd::MouseScroll(dx, dy));
        }
    }

    fn inject_key(&self, hid_usage: u16, pressed: bool) {
        {
            let mut guard = self.held_keys.lock().unwrap();
            if pressed {
                guard.insert(hid_usage);
            } else {
                guard.remove(&hid_usage);
            }
        }
        if let Some((scan_code, extended)) = hid_to_win_scancode(hid_usage) {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: Default::default(),
                        wScan: scan_code,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: INJECTED_MAGIC_TAG,
                    },
                },
            };
            self.send_cmd(InjectorCmd::SendInputOne(input));
        }
    }

    fn release_all_held(&self) {
        let keys: Vec<u16> = self.held_keys.lock().unwrap().drain().collect();
        for k in keys {
            self.inject_key(k, false);
        }
        let buttons: Vec<MouseButton> = self.held_buttons.lock().unwrap().drain().collect();
        for b in buttons {
            self.inject_mouse_button(b, false);
        }
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        // Zero-syscall lock-free atomic read (<1ns) on the hot datagram path;
        // kept continuously fresh by optimistic move updates + post-SendInput GetCursorPos.
        if let Some(pos) = unpack_cursor_pos(self.cached_cursor.load(Ordering::Acquire)) {
            return Some(pos);
        }
        if let Some(pos) = get_cursor_pos() {
            self.cached_cursor
                .store(pack_cursor_pos(pos.0, pos.1), Ordering::Release);
            Some(pos)
        } else {
            None
        }
    }

    fn is_desktop_interactive(&self) -> bool {
        self.desktop_interactive.load(Ordering::Acquire)
    }

    fn poll_desktop_health(&self) {
        self.send_cmd(InjectorCmd::RefreshInteractive);
    }
}

/// Phase 1 core PS/2 Set 1 Scancode -> USB HID Usage ID (Page 0x07)
pub fn win_scancode_to_hid(scan: u16, extended: bool) -> Option<u16> {
    match (scan, extended) {
        (0x01, false) => Some(0x29), // Esc
        (0x1E, false) => Some(0x04), // A
        (0x30, false) => Some(0x05), // B
        (0x2E, false) => Some(0x06), // C
        (0x20, false) => Some(0x07), // D
        (0x12, false) => Some(0x08), // E
        (0x21, false) => Some(0x09), // F
        (0x22, false) => Some(0x0A), // G
        (0x23, false) => Some(0x0B), // H
        (0x17, false) => Some(0x0C), // I
        (0x24, false) => Some(0x0D), // J
        (0x25, false) => Some(0x0E), // K
        (0x26, false) => Some(0x0F), // L
        (0x32, false) => Some(0x10), // M
        (0x31, false) => Some(0x11), // N
        (0x18, false) => Some(0x12), // O
        (0x19, false) => Some(0x13), // P
        (0x10, false) => Some(0x14), // Q
        (0x13, false) => Some(0x15), // R
        (0x1F, false) => Some(0x16), // S
        (0x14, false) => Some(0x17), // T
        (0x16, false) => Some(0x18), // U
        (0x2F, false) => Some(0x19), // V
        (0x11, false) => Some(0x1A), // W
        (0x2D, false) => Some(0x1B), // X
        (0x15, false) => Some(0x1C), // Y
        (0x2C, false) => Some(0x1D), // Z
        (0x02..=0x0A, false) => Some(0x1E + (scan - 0x02)), // 1..9
        (0x0B, false) => Some(0x27), // 0
        (0x1C, false) => Some(0x28), // Enter
        (0x0E, false) => Some(0x2A), // Backspace
        (0x0F, false) => Some(0x2B), // Tab
        (0x39, false) => Some(0x2C), // Space
        (0x1D, false) => Some(0xE0), // L-Ctrl
        (0x2A, false) => Some(0xE1), // L-Shift
        (0x38, false) => Some(0xE2), // L-Alt
        (0x5B, true) => Some(0xE3),  // L-Win
        (0x1D, true) => Some(0xE4),  // R-Ctrl
        (0x36, false) => Some(0xE5), // R-Shift
        (0x38, true) => Some(0xE6),  // R-Alt
        (0x5C, true) => Some(0xE7),  // R-Win
        (0x48, true) => Some(0x52),  // Up
        (0x50, true) => Some(0x51),  // Down
        (0x4B, true) => Some(0x50),  // Left
        (0x4D, true) => Some(0x4F),  // Right
        (0x3A, false) => Some(0x39), // CapsLock
        (0x3B..=0x44, false) => Some(0x3A + (scan - 0x3B)), // F1..F10
        (0x57, false) => Some(0x44), // F11
        (0x58, false) => Some(0x45), // F12
        (0x46, false) => Some(0x47), // ScrollLock
        (0x52, true) => Some(0x49),  // Insert
        (0x47, true) => Some(0x4A),  // Home
        (0x49, true) => Some(0x4B),  // PageUp
        (0x53, true) => Some(0x4C),  // Delete
        (0x4F, true) => Some(0x4D),  // End
        (0x51, true) => Some(0x4E),  // PageDown
        // Punctuation & special characters
        (0x0C, false) => Some(0x2D), // - _
        (0x0D, false) => Some(0x2E), // = +
        (0x1A, false) => Some(0x2F), // [ {
        (0x1B, false) => Some(0x30), // ] }
        (0x2B, false) => Some(0x31), // \ |
        (0x27, false) => Some(0x33), // ; :
        (0x28, false) => Some(0x34), // ' "
        (0x29, false) => Some(0x35), // ` ~
        (0x33, false) => Some(0x36), // , <
        (0x34, false) => Some(0x37), // . >
        (0x35, false) => Some(0x38), // / ?
        // Numpad
        (0x45, true) | (0x45, false) => Some(0x53), // NumLock
        (0x35, true) => Some(0x54),  // KP /
        (0x37, false) => Some(0x55), // KP *
        (0x4A, false) => Some(0x56), // KP -
        (0x4E, false) => Some(0x57), // KP +
        (0x1C, true) => Some(0x58),  // KP Enter
        (0x4F, false) => Some(0x59), // KP 1
        (0x50, false) => Some(0x5A), // KP 2
        (0x51, false) => Some(0x5B), // KP 3
        (0x4B, false) => Some(0x5C), // KP 4
        (0x4C, false) => Some(0x5D), // KP 5
        (0x4D, false) => Some(0x5E), // KP 6
        (0x47, false) => Some(0x5F), // KP 7
        (0x48, false) => Some(0x60), // KP 8
        (0x49, false) => Some(0x61), // KP 9
        (0x52, false) => Some(0x62), // KP 0
        (0x53, false) => Some(0x63), // KP .
        _ => None,
    }
}

pub fn hid_to_win_scancode(hid: u16) -> Option<(u16, bool)> {
    match hid {
        0x29 => Some((0x01, false)),
        0x04 => Some((0x1E, false)),
        0x05 => Some((0x30, false)),
        0x06 => Some((0x2E, false)),
        0x07 => Some((0x20, false)),
        0x08 => Some((0x12, false)),
        0x09 => Some((0x21, false)),
        0x0A => Some((0x22, false)),
        0x0B => Some((0x23, false)),
        0x0C => Some((0x17, false)),
        0x0D => Some((0x24, false)),
        0x0E => Some((0x25, false)),
        0x0F => Some((0x26, false)),
        0x10 => Some((0x32, false)),
        0x11 => Some((0x31, false)),
        0x12 => Some((0x18, false)),
        0x13 => Some((0x19, false)),
        0x14 => Some((0x10, false)),
        0x15 => Some((0x13, false)),
        0x16 => Some((0x1F, false)),
        0x17 => Some((0x14, false)),
        0x18 => Some((0x16, false)),
        0x19 => Some((0x2F, false)),
        0x1A => Some((0x11, false)),
        0x1B => Some((0x2D, false)),
        0x1C => Some((0x15, false)),
        0x1D => Some((0x2C, false)),
        0x1E..=0x26 => Some((0x02 + (hid - 0x1E), false)),
        0x27 => Some((0x0B, false)),
        0x28 => Some((0x1C, false)),
        0x2A => Some((0x0E, false)),
        0x2B => Some((0x0F, false)),
        0x2C => Some((0x39, false)),
        0xE0 => Some((0x1D, false)),
        0xE1 => Some((0x2A, false)),
        0xE2 => Some((0x38, false)),
        0xE3 => Some((0x5B, true)),
        0xE4 => Some((0x1D, true)),
        0xE5 => Some((0x36, false)),
        0xE6 => Some((0x38, true)),
        0xE7 => Some((0x5C, true)),
        0x52 => Some((0x48, true)),
        0x51 => Some((0x50, true)),
        0x50 => Some((0x4B, true)),
        0x4F => Some((0x4D, true)),
        0x39 => Some((0x3A, false)),
        0x3A..=0x43 => Some((0x3B + (hid - 0x3A), false)),
        0x44 => Some((0x57, false)),
        0x45 => Some((0x58, false)),
        0x49 => Some((0x52, true)),
        0x4A => Some((0x47, true)),
        0x4B => Some((0x49, true)),
        0x4C => Some((0x53, true)),
        0x4D => Some((0x4F, true)),
        0x4E => Some((0x51, true)),
        // Punctuation & special characters
        0x2D => Some((0x0C, false)),
        0x2E => Some((0x0D, false)),
        0x2F => Some((0x1A, false)),
        0x30 => Some((0x1B, false)),
        0x31 => Some((0x2B, false)),
        0x33 => Some((0x27, false)),
        0x34 => Some((0x28, false)),
        0x35 => Some((0x29, false)),
        0x36 => Some((0x33, false)),
        0x37 => Some((0x34, false)),
        0x38 => Some((0x35, false)),
        // Numpad
        0x53 => Some((0x45, true)),
        0x54 => Some((0x35, true)),
        0x55 => Some((0x37, false)),
        0x56 => Some((0x4A, false)),
        0x57 => Some((0x4E, false)),
        0x58 => Some((0x1C, true)),
        0x59 => Some((0x4F, false)),
        0x5A => Some((0x50, false)),
        0x5B => Some((0x51, false)),
        0x5C => Some((0x4B, false)),
        0x5D => Some((0x4C, false)),
        0x5E => Some((0x4D, false)),
        0x5F => Some((0x47, false)),
        0x60 => Some((0x48, false)),
        0x61 => Some((0x49, false)),
        0x62 => Some((0x52, false)),
        0x63 => Some((0x53, false)),
        _ => None,
    }
}

/// Moves the Windows cursor once to `(x, y)` (away from the screen edge) without locking it
/// via ClipCursor, so WH_MOUSE_LL can read unclamped relative deltas while suppressing local UI.
pub fn park_cursor_at(x: i32, y: i32) {
    unsafe {
        let _ = SetCursorPos(x, y);
    }
}

/// No-op since we do not lock the cursor with ClipCursor.
pub fn unpark_cursor() {}

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

static LAST_SELF_WRITE_SEQ: AtomicU32 = AtomicU32::new(0);

pub struct WinClipboardProvider;

impl WinClipboardProvider {
    pub fn new() -> Arc<Self> {
        Arc::new(Self)
    }

    /// Watches OS clipboard changes via `GetClipboardSequenceNumber()` polling (150ms).
    /// Unlike `HWND_MESSAGE` + `WM_CLIPBOARDUPDATE`, this works reliably across all
    /// integrity levels including `LocalSystem` Windows Service (`P2PRemoteService`).
    pub fn run_listener<F: Fn(ClipboardContent) + Send + 'static>(
        on_change: F,
    ) -> Result<(), HalError> {
        let _ = attach_thread_to_active_input_desktop();
        let mut last_seq = unsafe { GetClipboardSequenceNumber() };
        tracing::info!(
            initial_seq = last_seq,
            "WinClipboardProvider listener started (GetClipboardSequenceNumber)"
        );
        loop {
            std::thread::sleep(std::time::Duration::from_millis(150));
            let mut cur_seq = unsafe { GetClipboardSequenceNumber() };
            if cur_seq == 0 {
                let _ = attach_thread_to_active_input_desktop();
                cur_seq = unsafe { GetClipboardSequenceNumber() };
            }
            if cur_seq == last_seq {
                continue;
            }
            last_seq = cur_seq;

            let self_seq = LAST_SELF_WRITE_SEQ.load(Ordering::SeqCst);
            if self_seq != 0 && cur_seq == self_seq {
                continue;
            }

            // Brief settle delay so Explorer / IDEs finish populating all clipboard formats
            // and any concurrent self-write finishes recording LAST_SELF_WRITE_SEQ.
            std::thread::sleep(std::time::Duration::from_millis(30));
            let self_seq_after = LAST_SELF_WRITE_SEQ.load(Ordering::SeqCst);
            if self_seq_after != 0 && cur_seq == self_seq_after {
                continue;
            }

            let has_hdrop = unsafe { IsClipboardFormatAvailable(CF_HDROP).is_ok() };
            let content = if has_hdrop {
                WinClipboardProvider
                    .get_files()
                    .map(ClipboardContent::Files)
            } else if let Some(text) = WinClipboardProvider.get_text() {
                Some(ClipboardContent::Text(text))
            } else {
                WinClipboardProvider
                    .get_image_file()
                    .map(|p| ClipboardContent::Files(vec![p]))
            };
            tracing::info!(
                cur_seq,
                has_hdrop,
                has_content = content.is_some(),
                "WinClipboardProvider detected local clipboard change"
            );
            if let Some(item) = content {
                on_change(item);
            }
        }
    }

    /// Captures a clipboard image (`PNG` registered format or `CF_DIB` -> `.bmp`)
    /// into a temporary file so screenshots (`Win+Shift+S`, `PrintScreen`) transfer cleanly.
    fn get_image_file(&self) -> Option<PathBuf> {
        unsafe {
            let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
            let png_fmt = RegisterClipboardFormatW(PCWSTR(png_name.as_ptr()));
            let has_png = png_fmt != 0 && IsClipboardFormatAvailable(png_fmt).is_ok();
            let has_dib = IsClipboardFormatAvailable(CF_DIB).is_ok();
            if !has_png && !has_dib {
                return None;
            }
            if let Err(e) = open_clipboard_with_retry() {
                tracing::warn!(?e, "WinClipboardProvider::get_image_file OpenClipboard failed");
                return None;
            }
            let extracted: Option<(&'static str, Vec<u8>)> = (|| {
                let (fmt, is_png) = if has_png {
                    (png_fmt, true)
                } else {
                    (CF_DIB, false)
                };
                let handle = GetClipboardData(fmt).ok()?;
                let hmem = HGLOBAL(handle.0);
                let size = GlobalSize(hmem);
                if size == 0 || size > 64 * 1024 * 1024 {
                    return None;
                }
                let ptr = GlobalLock(hmem) as *const u8;
                if ptr.is_null() {
                    return None;
                }
                let raw = std::slice::from_raw_parts(ptr, size).to_vec();
                let _ = GlobalUnlock(hmem);
                if is_png {
                    Some(("png", raw))
                } else {
                    dib_to_bmp(&raw).map(|bmp| ("bmp", bmp))
                }
            })();
            let _ = CloseClipboard();

            let (ext, bytes) = extracted?;
            let dir = std::env::temp_dir().join("p2pkm_clipboard");
            let _ = std::fs::create_dir_all(&dir);
            prune_old_clipboard_images(&dir, 10);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let path = dir.join(format!("screenshot_{ts}.{ext}"));
            if std::fs::write(&path, &bytes).is_ok() {
                Some(path)
            } else {
                None
            }
        }
    }
}

fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
    if header_size < 40 || (header_size as usize) > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]);
    let palette_entries = if clr_used > 0 {
        clr_used
    } else if bit_count <= 8 {
        1u32 << bit_count
    } else {
        0
    };
    let mask_bytes = if header_size == 40 && compression == 3 {
        12u32
    } else {
        0u32
    };
    let pixel_offset = 14u32
        .checked_add(header_size)?
        .checked_add(palette_entries.checked_mul(4)?)?
        .checked_add(mask_bytes)?;
    let file_size = 14u32.checked_add(dib.len() as u32)?;

    let mut out = Vec::with_capacity(file_size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&pixel_offset.to_le_bytes());
    out.extend_from_slice(dib);
    Some(out)
}

fn prune_old_clipboard_images(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.is_file() {
                let mtime = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                Some((mtime, p))
            } else {
                None
            }
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, old_path) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(old_path);
    }
}

fn open_clipboard_with_retry() -> Result<(), windows::core::Error> {
    let mut last_err = None;
    for attempt in 0..10 {
        match unsafe { OpenClipboard(None) } {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 9 {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
    }
    Err(last_err.unwrap())
}

impl ClipboardProvider for WinClipboardProvider {
    fn get_text(&self) -> Option<String> {
        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
                return None;
            }
            if let Err(e) = open_clipboard_with_retry() {
                tracing::warn!(?e, "WinClipboardProvider::get_text OpenClipboard failed after retries");
                return None;
            }
            let result = (|| {
                let handle = match GetClipboardData(CF_UNICODETEXT) {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!(?e, "WinClipboardProvider::get_text GetClipboardData failed");
                        return None;
                    }
                };
                let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
                if ptr.is_null() {
                    tracing::warn!("WinClipboardProvider::get_text GlobalLock returned null");
                    return None;
                }
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                let s = match String::from_utf16(slice) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        tracing::warn!(?e, utf16_len = len, "WinClipboardProvider::get_text invalid UTF-16");
                        None
                    }
                };
                let _ = GlobalUnlock(HGLOBAL(handle.0));
                s
            })();
            let _ = CloseClipboard();
            result
        }
    }

    fn set_text(&self, text: &str) {
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes_len = wide.len() * std::mem::size_of::<u16>();
        unsafe {
            if let Err(e) = open_clipboard_with_retry() {
                tracing::warn!(
                    ?e,
                    bytes = text.len(),
                    "WinClipboardProvider::set_text OpenClipboard failed after retries"
                );
                return;
            }
            let _ = EmptyClipboard();
            match GlobalAlloc(GMEM_MOVEABLE, bytes_len) {
                Ok(hmem) => {
                    let ptr = GlobalLock(hmem) as *mut u16;
                    if !ptr.is_null() {
                        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                        let _ = GlobalUnlock(hmem);
                        if let Err(e) = SetClipboardData(CF_UNICODETEXT, HANDLE(hmem.0)) {
                            tracing::warn!(
                                ?e,
                                bytes = text.len(),
                                "WinClipboardProvider::set_text SetClipboardData failed"
                            );
                        }
                    } else {
                        tracing::warn!(
                            bytes = text.len(),
                            "WinClipboardProvider::set_text GlobalLock returned null"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        ?e,
                        bytes = text.len(),
                        "WinClipboardProvider::set_text GlobalAlloc failed"
                    );
                }
            }
            let _ = CloseClipboard();
            LAST_SELF_WRITE_SEQ.store(GetClipboardSequenceNumber(), Ordering::SeqCst);
        }
    }

    fn get_files(&self) -> Option<Vec<PathBuf>> {
        unsafe {
            if IsClipboardFormatAvailable(CF_HDROP).is_err() {
                return None;
            }
            if let Err(e) = open_clipboard_with_retry() {
                tracing::warn!(?e, "WinClipboardProvider::get_files OpenClipboard failed after retries");
                return None;
            }
            let result = (|| {
                let handle = match GetClipboardData(CF_HDROP) {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!(?e, "WinClipboardProvider::get_files GetClipboardData failed");
                        return None;
                    }
                };
                let hdrop = HDROP(handle.0);
                let count = DragQueryFileW(hdrop, u32::MAX, None);
                if count == 0 {
                    return None;
                }
                let mut paths = Vec::with_capacity(count as usize);
                for i in 0..count {
                    let len = DragQueryFileW(hdrop, i, None);
                    if len > 0 {
                        let mut buf = vec![0u16; (len + 1) as usize];
                        let copied = DragQueryFileW(hdrop, i, Some(&mut buf));
                        if copied > 0 {
                            let s = String::from_utf16_lossy(&buf[..copied as usize]);
                            paths.push(PathBuf::from(s));
                        }
                    }
                }
                if paths.is_empty() {
                    None
                } else {
                    Some(paths)
                }
            })();
            let _ = CloseClipboard();
            result
        }
    }

    fn set_files(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        // If staging a single image file (e.g. macOS screenshot PNG), precompute CF_DIB + PNG
        // payloads before locking the OS clipboard so BOTH Windows Explorer (CF_HDROP) AND
        // image-paste apps like MS Paint / Word / Chat (CF_DIB / PNG) work seamlessly.
        let image_payloads = if paths.len() == 1 {
            load_image_clipboard_payloads(&paths[0])
        } else {
            None
        };

        let mut wide_paths: Vec<u16> = Vec::new();
        for p in paths {
            wide_paths.extend(p.to_string_lossy().encode_utf16());
            wide_paths.push(0);
        }
        wide_paths.push(0); // double null terminator

        let header_size = std::mem::size_of::<DROPFILES>();
        let total_bytes = header_size + wide_paths.len() * std::mem::size_of::<u16>();

        unsafe {
            if let Err(e) = open_clipboard_with_retry() {
                tracing::warn!(
                    ?e,
                    count = paths.len(),
                    "WinClipboardProvider::set_files OpenClipboard failed after retries"
                );
                return;
            }
            let _ = EmptyClipboard();
            match GlobalAlloc(GMEM_MOVEABLE, total_bytes) {
                Ok(hmem) => {
                    let ptr = GlobalLock(hmem) as *mut u8;
                    if !ptr.is_null() {
                        let df = DROPFILES {
                            pFiles: header_size as u32,
                            pt: POINT { x: 0, y: 0 },
                            fNC: BOOL(0),
                            fWide: BOOL(1),
                        };
                        std::ptr::write(ptr as *mut DROPFILES, df);
                        std::ptr::copy_nonoverlapping(
                            wide_paths.as_ptr() as *const u8,
                            ptr.add(header_size),
                            wide_paths.len() * std::mem::size_of::<u16>(),
                        );
                        let _ = GlobalUnlock(hmem);
                        if let Err(e) = SetClipboardData(CF_HDROP, HANDLE(hmem.0)) {
                            tracing::warn!(
                                ?e,
                                count = paths.len(),
                                "WinClipboardProvider::set_files SetClipboardData failed"
                            );
                        }
                    } else {
                        tracing::warn!(
                            count = paths.len(),
                            "WinClipboardProvider::set_files GlobalLock returned null"
                        );
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        ?e,
                        count = paths.len(),
                        "WinClipboardProvider::set_files GlobalAlloc failed"
                    );
                }
            }
            if let Some((png_opt, dib_bytes)) = image_payloads {
                set_clipboard_raw_bytes(CF_DIB, &dib_bytes);
                if let Some(png_bytes) = png_opt {
                    let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
                    let png_fmt = RegisterClipboardFormatW(PCWSTR(png_name.as_ptr()));
                    if png_fmt != 0 {
                        set_clipboard_raw_bytes(png_fmt, &png_bytes);
                    }
                }
            }
            let _ = CloseClipboard();
            LAST_SELF_WRITE_SEQ.store(GetClipboardSequenceNumber(), Ordering::SeqCst);
        }
    }
}

unsafe fn set_clipboard_raw_bytes(format: u32, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, data.len()) {
        let ptr = GlobalLock(hmem) as *mut u8;
        if !ptr.is_null() {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            let _ = GlobalUnlock(hmem);
            if let Err(e) = SetClipboardData(format, HANDLE(hmem.0)) {
                tracing::warn!(
                    format,
                    bytes = data.len(),
                    ?e,
                    "WinClipboardProvider SetClipboardData failed for image format"
                );
            }
        }
    }
}

fn is_supported_image_ext(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "bmp" | "webp" | "gif"
    )
}

fn encode_rgba_to_dib(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if rgba.len() < expected {
        return None;
    }
    let image_size = u32::try_from(expected).ok()?;
    let mut dib = Vec::with_capacity(40 + expected);

    // 40-byte BITMAPINFOHEADER (32bpp BI_RGB bottom-up BGRA)
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (>0 => bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    dib.extend_from_slice(&image_size.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let row_bytes = (width as usize) * 4;
    for y in (0..height as usize).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(4) {
            dib.push(px[2]); // B
            dib.push(px[1]); // G
            dib.push(px[0]); // R
            dib.push(px[3]); // A
        }
    }
    Some(dib)
}

fn load_image_clipboard_payloads(path: &std::path::Path) -> Option<(Option<Vec<u8>>, Vec<u8>)> {
    if !is_supported_image_ext(path) || !path.is_file() {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    if raw.len() > 64 * 1024 * 1024 {
        return None;
    }
    let dyn_img = image::load_from_memory(&raw).ok()?;
    let rgba = dyn_img.to_rgba8();
    let dib = encode_rgba_to_dib(rgba.width(), rgba.height(), rgba.as_raw())?;
    let is_png = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("png"))
        .unwrap_or(false);
    let png_bytes = if is_png { Some(raw) } else { None };
    Some((png_bytes, dib))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_enumerate_displays_works() {
        let displays = enumerate_displays().expect("should enumerate displays on Windows");
        assert!(!displays.is_empty(), "at least one display must exist");
        assert!(displays.iter().any(|d| d.is_primary));
        for d in &displays {
            assert!(d.width > 0 && d.height > 0);
            assert!(d.scale_factor >= 1.0);
        }
    }

    #[test]
    fn scancode_hid_roundtrip() {
        for hid in [
            0x04u16, 0x1E, 0x27, 0x28, 0x2C, 0x2D, 0x2E, 0x2F, 0x30, 0x31, 0x33, 0x34, 0x35, 0x36,
            0x37, 0x38, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5E, 0x62, 0x63, 0xE0, 0xE3,
            0xE4, 0xE5, 0xE6, 0xE7,
        ] {
            let (scan, ext) = hid_to_win_scancode(hid).unwrap();
            assert_eq!(win_scancode_to_hid(scan, ext), Some(hid));
        }
    }

    #[test]
    fn dib_to_bmp_prepends_valid_bmp_header() {
        let mut dib = vec![0u8; 44]; // 40-byte BITMAPINFOHEADER + 4-byte 1x1 32bpp pixel
        dib[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
        dib[4..8].copy_from_slice(&1i32.to_le_bytes()); // biWidth
        dib[8..12].copy_from_slice(&1i32.to_le_bytes()); // biHeight
        dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib[14..16].copy_from_slice(&32u16.to_le_bytes()); // biBitCount
        let bmp = dib_to_bmp(&dib).expect("valid DIB should convert to BMP");
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp[2..6].try_into().unwrap()), 58);
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 54);
        assert_eq!(&bmp[14..], &dib[..]);
    }

    #[test]
    fn encode_rgba_to_dib_produces_valid_bottom_up_bgra() {
        // 1x2 image: top pixel red (255,0,0,255), bottom pixel blue (0,0,255,255)
        let rgba = [255u8, 0, 0, 255, 0, 0, 255, 255];
        let dib = encode_rgba_to_dib(1, 2, &rgba).expect("should encode 1x2 DIB");
        assert_eq!(dib.len(), 40 + 8);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 1);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32);
        // Bottom-up: first pixel in DIB is bottom row (blue -> BGRA = 255,0,0,255)
        assert_eq!(&dib[40..44], &[255, 0, 0, 255]);
        // Second pixel in DIB is top row (red -> BGRA = 0,0,255,255)
        assert_eq!(&dib[44..48], &[0, 0, 255, 255]);
    }
}

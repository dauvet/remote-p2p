use crate::{
    ClipboardContent, ClipboardProvider, DisplayInfo, HalError, HookControl, InputInjector,
    RawInputEvent, INJECTED_MAGIC_TAG,
};
use core_foundation::base::{CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::mach_port::{CFMachPort, CFMachPortRef};
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop};
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::display::{CGDisplay, CGGetActiveDisplayList, CGPoint};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use p2pkm_proto::MouseButton;
use rtrb::Producer;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
}

type RawCGEventRef = *mut std::ffi::c_void;
type RawCGEventTapProxy = *mut std::ffi::c_void;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSMainConnectionID() -> i32;
    fn CGSSetConnectionProperty(
        cid: i32,
        target_cid: i32,
        key: CFStringRef,
        value: CFTypeRef,
    ) -> i32;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(
            RawCGEventTapProxy,
            u32,
            RawCGEventRef,
            *mut std::ffi::c_void,
        ) -> RawCGEventRef,
        user_info: *mut std::ffi::c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventGetIntegerValueField(event: RawCGEventRef, field: u32) -> i64;
    fn CGEventGetDoubleValueField(event: RawCGEventRef, field: u32) -> f64;
    fn CGEventGetFlags(event: RawCGEventRef) -> u64;
    fn CGEventGetLocation(event: RawCGEventRef) -> CGPoint;
}

extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFPreferencesCurrentApplication: CFStringRef;
    fn CFPreferencesSetAppValue(key: CFStringRef, value: CFTypeRef, application_id: CFStringRef);
    fn CFPreferencesAppSynchronize(application_id: CFStringRef) -> bool;
}

#[link(name = "objc", kind = "dylib")]
extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn objc_msgSend();
}

/// Calls `[[NSProcessInfo processInfo] beginActivityWithOptions:reason:]` with
/// `NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical` so macOS
/// never puts the app into App Nap or throttles timers/network when running in the background.
unsafe fn disable_macos_app_nap_runtime() {
    let cls = objc_getClass(b"NSProcessInfo\0".as_ptr() as *const std::ffi::c_char);
    if cls.is_null() {
        return;
    }
    let sel_proc = sel_registerName(b"processInfo\0".as_ptr() as *const std::ffi::c_char);
    let sel_begin =
        sel_registerName(b"beginActivityWithOptions:reason:\0".as_ptr() as *const std::ffi::c_char);
    let msg_0: unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let proc_info = msg_0(cls, sel_proc);
    if proc_info.is_null() {
        return;
    }
    // NSActivityUserInitiatedAllowingIdleSystemSleep (0x00EF_FFFF)
    // | NSActivityLatencyCritical (0x00FF_0000_0000, i.e. 0xFF00000000ULL).
    // Note: 0xFF00_0000_0000 (10 zeros) is invalid on macOS and throws NSInvalidArgumentException.
    const NS_ACTIVITY_IDLE_SYSTEM_SLEEP_DISABLED: u64 = 1 << 20;
    const NS_ACTIVITY_USER_INITIATED_ALLOWING_IDLE_SYSTEM_SLEEP: u64 =
        0x00FF_FFFF & !NS_ACTIVITY_IDLE_SYSTEM_SLEEP_DISABLED;
    const NS_ACTIVITY_LATENCY_CRITICAL: u64 = 0x00FF_0000_0000;
    const ACTIVITY_OPTS: u64 =
        NS_ACTIVITY_USER_INITIATED_ALLOWING_IDLE_SYSTEM_SLEEP | NS_ACTIVITY_LATENCY_CRITICAL;
    let reason = CFString::new("P2P Remote low-latency input streaming");
    let msg_begin: unsafe extern "C" fn(
        *mut std::ffi::c_void,
        *mut std::ffi::c_void,
        u64,
        *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void = std::mem::transmute(objc_msgSend as *const ());
    // Intentionally retain the returned activity token for the process lifetime.
    let token = msg_begin(
        proc_info,
        sel_begin,
        ACTIVITY_OPTS,
        reason.as_concrete_TypeRef() as *mut std::ffi::c_void,
    );
    if !token.is_null() {
        let sel_retain = sel_registerName(b"retain\0".as_ptr() as *const std::ffi::c_char);
        let _ = msg_0(token, sel_retain);
    }
}

/// Fast (~5us, zero child processes) query of `[[NSPasteboard generalPasteboard] changeCount]`.
unsafe fn pasteboard_change_count() -> Option<isize> {
    let cls = objc_getClass(b"NSPasteboard\0".as_ptr() as *const std::ffi::c_char);
    if cls.is_null() {
        return None;
    }
    let sel_general = sel_registerName(b"generalPasteboard\0".as_ptr() as *const std::ffi::c_char);
    let sel_count = sel_registerName(b"changeCount\0".as_ptr() as *const std::ffi::c_char);
    let msg_0: unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> *mut std::ffi::c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let pb = msg_0(cls, sel_general);
    if pb.is_null() {
        return None;
    }
    let msg_count: unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void) -> isize =
        std::mem::transmute(objc_msgSend as *const ());
    Some(msg_count(pb, sel_count))
}

/// Allows macOS WindowServer to hide/park the cursor even when `p2pkm-ui` is not the frontmost app
/// (e.g. when Chrome or another app is focused) and disables macOS App Nap so background event
/// tap, timers & QUIC transport are never throttled.
fn enable_background_cursor_control() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        disable_macos_app_nap_runtime();

        let cid = CGSMainConnectionID();
        let key = CFString::new("SetsCursorInBackground");
        let val = CFBoolean::true_value();
        let _ = CGSSetConnectionProperty(
            cid,
            cid,
            key.as_concrete_TypeRef(),
            val.as_CFTypeRef(),
        );

        let sleep_key = CFString::new("NSAppSleepDisabled");
        CFPreferencesSetAppValue(
            sleep_key.as_concrete_TypeRef(),
            val.as_CFTypeRef(),
            kCFPreferencesCurrentApplication,
        );
        let _ = CFPreferencesAppSynchronize(kCFPreferencesCurrentApplication);
    });
}

pub fn is_accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

/// Triggers the native macOS Accessibility permission prompt (registering the app in the
/// Accessibility list) and opens System Settings directly to Privacy & Security -> Accessibility.
pub fn request_accessibility_permission() -> bool {
    let trusted = unsafe {
        let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let val = CFBoolean::true_value();
        let dict = CFDictionary::from_CFType_pairs(&[(key, val)]);
        AXIsProcessTrustedWithOptions(dict.as_concrete_TypeRef())
    };
    if !trusted {
        let _ = std::process::Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
            .spawn();
    }
    trusted
}

pub fn enumerate_displays() -> Result<Vec<DisplayInfo>, HalError> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    let err = unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) };
    if err != 0 {
        return Err(HalError::DisplayEnum(format!("CGError {err}")));
    }
    let main_id = CGDisplay::main().id;
    let mut out = Vec::with_capacity(count as usize);
    for &id in &ids[..count as usize] {
        let disp = CGDisplay::new(id);
        let bounds = disp.bounds();
        out.push(DisplayInfo {
            id,
            is_primary: id == main_id,
            x: bounds.origin.x as i32,
            y: bounds.origin.y as i32,
            width: bounds.size.width as u32,
            height: bounds.size.height as u32,
            scale_factor: 1.0, // Logical points on macOS
        });
    }
    Ok(out)
}

struct TapState {
    prod: Producer<RawInputEvent>,
    rem_x: f64,
    rem_y: f64,
}

struct TapContext {
    ctrl: Arc<HookControl>,
    tap_ref: std::sync::atomic::AtomicPtr<std::ffi::c_void>,
    /// Accessed exclusively on the dedicated `CFRunLoop` thread running `event_tap_callback`.
    state: std::cell::UnsafeCell<TapState>,
}

extern "C" fn event_tap_callback(
    _proxy: RawCGEventTapProxy,
    event_type: u32,
    event: RawCGEventRef,
    user_info: *mut std::ffi::c_void,
) -> RawCGEventRef {
    if user_info.is_null() || event.is_null() {
        return event;
    }
    let ctx = unsafe { &*(user_info as *const TapContext) };
    let st = unsafe { &mut *ctx.state.get() };

    // kCGEventTapDisabledByTimeout (0xFFFFFFFE) | kCGEventTapDisabledByUserInput (0xFFFFFFFF)
    if event_type == 0xFFFF_FFFE || event_type == 0xFFFF_FFFF {
        let tap = ctx.tap_ref.load(std::sync::atomic::Ordering::Relaxed);
        if !tap.is_null() {
            unsafe {
                CGEventTapEnable(tap as CFMachPortRef, true);
            }
        }
        st.rem_x = 0.0;
        st.rem_y = 0.0;
        tracing::warn!(
            event_type,
            "macOS CGEventTap disabled -> re-enabled tap & triggering safe local recovery"
        );
        ctx.ctrl.trigger_panic();
        unpark_cursor();
        let _ = st.prod.push(RawInputEvent::PanicHotkey);
        ctx.ctrl.notify_input();
        return event;
    }

    let tag = unsafe { CGEventGetIntegerValueField(event, EventField::EVENT_SOURCE_USER_DATA) };
    if tag == INJECTED_MAGIC_TAG as i64 {
        return event;
    }

    // Emergency Panic Hotkey: Cmd+Opt+Ctrl+Esc (kCGEventKeyDown = 10, kVK_Escape = 0x35)
    if event_type == 10 {
        let keycode =
            unsafe { CGEventGetIntegerValueField(event, EventField::KEYBOARD_EVENT_KEYCODE) };
        let flags = CGEventFlags::from_bits_truncate(unsafe { CGEventGetFlags(event) });
        let panic_mods = CGEventFlags::CGEventFlagCommand
            | CGEventFlags::CGEventFlagAlternate
            | CGEventFlags::CGEventFlagControl;
        if keycode == 0x35 && flags.contains(panic_mods) {
            tracing::warn!("macOS emergency panic hotkey pressed -> unparking cursor");
            st.rem_x = 0.0;
            st.rem_y = 0.0;
            ctx.ctrl.trigger_panic();
            unpark_cursor();
            let _ = st.prod.push(RawInputEvent::PanicHotkey);
            ctx.ctrl.notify_input();
            return event;
        }
    }

    // Configurable Pause/Resume Hotkey checked BEFORE suppression (KeyDown=10, KeyUp=11)
    if event_type == 10 || event_type == 11 {
        let kc = unsafe { CGEventGetIntegerValueField(event, EventField::KEYBOARD_EVENT_KEYCODE) }
            as u16;
        if let Some(hid) = mac_keycode_to_hid(kc) {
            let flags = CGEventFlags::from_bits_truncate(unsafe { CGEventGetFlags(event) });
            let ctrl = flags.contains(CGEventFlags::CGEventFlagControl);
            let alt = flags.contains(CGEventFlags::CGEventFlagAlternate);
            let shift = flags.contains(CGEventFlags::CGEventFlagShift);
            let meta = flags.contains(CGEventFlags::CGEventFlagCommand);
            let (triggered, swallow) =
                ctx.ctrl
                    .check_pause_hotkey(hid, event_type == 10, ctrl, alt, shift, meta);
            if triggered {
                if let Ok(mut p) = ctx.prod.try_lock() {
                    let _ = p.push(RawInputEvent::PauseHotkey);
                }
                ctx.ctrl.notify_input();
            }
            if swallow {
                return std::ptr::null_mut();
            }
        }
    }

    let mut pass_through_modifier_up = false;
    let mut pushed = false;
    let suppressed = ctx.ctrl.is_suppressed();
    if !suppressed {
        st.rem_x = 0.0;
        st.rem_y = 0.0;
    }

    match event_type {
        // MouseMoved (5), LeftMouseDragged (6), RightMouseDragged (7), OtherMouseDragged (27)
        5 | 6 | 7 | 27 => {
            let raw_dx =
                unsafe { CGEventGetDoubleValueField(event, EventField::MOUSE_EVENT_DELTA_X) };
            let raw_dy =
                unsafe { CGEventGetDoubleValueField(event, EventField::MOUSE_EVENT_DELTA_Y) };
            if suppressed {
                let scale = ctx.ctrl.mouse_scale();
                let total_x = raw_dx * scale + st.rem_x;
                let total_y = raw_dy * scale + st.rem_y;
                let dx = total_x.trunc() as i32;
                let dy = total_y.trunc() as i32;
                st.rem_x = total_x - (dx as f64);
                st.rem_y = total_y - (dy as f64);
                if dx != 0 || dy != 0 {
                    pushed = st
                        .prod
                        .push(RawInputEvent::MouseMove {
                            dx,
                            dy,
                            abs_x: 0,
                            abs_y: 0,
                        })
                        .is_ok();
                }
            } else {
                let dx = raw_dx.round() as i32;
                let dy = raw_dy.round() as i32;
                let loc = unsafe { CGEventGetLocation(event) };
                pushed = st
                    .prod
                    .push(RawInputEvent::MouseMove {
                        dx,
                        dy,
                        abs_x: loc.x as i32,
                        abs_y: loc.y as i32,
                    })
                    .is_ok();
            }
        }
        // LeftMouseDown (1), LeftMouseUp (2)
        1 | 2 => {
            pushed = st
                .prod
                .push(RawInputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: event_type == 1,
                })
                .is_ok();
        }
        // RightMouseDown (3), RightMouseUp (4)
        3 | 4 => {
            pushed = st
                .prod
                .push(RawInputEvent::MouseButton {
                    button: MouseButton::Right,
                    pressed: event_type == 3,
                })
                .is_ok();
        }
        // OtherMouseDown (25), OtherMouseUp (26)
        25 | 26 => {
            pushed = st
                .prod
                .push(RawInputEvent::MouseButton {
                    button: MouseButton::Middle,
                    pressed: event_type == 25,
                })
                .is_ok();
        }
        // ScrollWheel (22)
        22 if suppressed => {
            const CG_SCROLL_EVENT_IS_CONTINUOUS: u32 = 88;
            const CG_SCROLL_EVENT_POINT_DELTA_AXIS_1: u32 = 96;
            const CG_SCROLL_EVENT_POINT_DELTA_AXIS_2: u32 = 97;
            // Normalize to Windows WHEEL_DELTA units (120 = 1 standard scroll notch)
            // so Mac -> Windows scrolling has full native responsiveness instead of 1/120th notches.
            let is_continuous =
                unsafe { CGEventGetIntegerValueField(event, CG_SCROLL_EVENT_IS_CONTINUOUS) } != 0;
            let (dx, dy) = if is_continuous {
                let py = unsafe {
                    CGEventGetIntegerValueField(event, CG_SCROLL_EVENT_POINT_DELTA_AXIS_1)
                } as i32;
                let px = unsafe {
                    CGEventGetIntegerValueField(event, CG_SCROLL_EVENT_POINT_DELTA_AXIS_2)
                } as i32;
                if px != 0 || py != 0 {
                    (px.saturating_mul(4), py.saturating_mul(4))
                } else {
                    let ly = unsafe {
                        CGEventGetIntegerValueField(
                            event,
                            EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
                        )
                    } as i32;
                    let lx = unsafe {
                        CGEventGetIntegerValueField(
                            event,
                            EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2,
                        )
                    } as i32;
                    (lx.saturating_mul(40), ly.saturating_mul(40))
                }
            } else {
                let ly = unsafe {
                    CGEventGetIntegerValueField(event, EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1)
                } as i32;
                let lx = unsafe {
                    CGEventGetIntegerValueField(event, EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2)
                } as i32;
                (lx.saturating_mul(120), ly.saturating_mul(120))
            };
            if dx != 0 || dy != 0 {
                pushed = st.prod.push(RawInputEvent::MouseScroll { dx, dy }).is_ok();
            }
        }
        // KeyDown (10), KeyUp (11)
        10 | 11 if suppressed => {
            let kc = unsafe {
                CGEventGetIntegerValueField(event, EventField::KEYBOARD_EVENT_KEYCODE)
            } as u16;
            if let Some(hid) = mac_keycode_to_hid(kc) {
                pushed = st
                    .prod
                    .push(RawInputEvent::Key {
                        hid_usage: hid,
                        pressed: event_type == 10,
                    })
                    .is_ok();
            }
        }
        // FlagsChanged (12) — Shift, Control, Option, Command, CapsLock
        12 if suppressed => {
            let kc = unsafe {
                CGEventGetIntegerValueField(event, EventField::KEYBOARD_EVENT_KEYCODE)
            } as u16;
            let flags = CGEventFlags::from_bits_truncate(unsafe { CGEventGetFlags(event) });
            let pressed_opt = match kc {
                0x38 | 0x3C => Some(flags.contains(CGEventFlags::CGEventFlagShift)),
                0x3B | 0x3E => Some(flags.contains(CGEventFlags::CGEventFlagControl)),
                0x3A | 0x3D => Some(flags.contains(CGEventFlags::CGEventFlagAlternate)),
                0x37 | 0x36 => Some(flags.contains(CGEventFlags::CGEventFlagCommand)),
                0x39 => Some(flags.contains(CGEventFlags::CGEventFlagAlphaShift)),
                _ => None,
            };
            if let (Some(hid), Some(pressed)) = (mac_keycode_to_hid(kc), pressed_opt) {
                pushed = st
                    .prod
                    .push(RawInputEvent::Key {
                        hid_usage: hid,
                        pressed,
                    })
                    .is_ok();
                if !pressed {
                    pass_through_modifier_up = true;
                }
            }
        }
        _ => {}
    }
    if pushed {
        ctx.ctrl.notify_input();
    }

    // Returning NULL at the C ABI level guarantees CoreGraphics swallows the event
    // for all apps (working around core-graphics 0.24's Option::None passthrough bug).
    // Never swallow modifier releases so Option/Cmd/Ctrl/Shift never get stuck locally.
    if suppressed && !pass_through_modifier_up {
        std::ptr::null_mut()
    } else {
        event
    }
}

pub fn run_hook_loop(ctrl: Arc<HookControl>, prod: Producer<RawInputEvent>) -> Result<(), HalError> {
    // QOS_CLASS_USER_INTERACTIVE (0x21) pins the event tap runloop onto a high-priority
    // Performance core on Apple Silicon so mouse callbacks never experience E-core scheduling jitter.
    unsafe {
        let _ = pthread_set_qos_class_self_np(0x21, 0);
    }
    enable_background_cursor_control();
    let mask: u64 = (1 << 1) // LeftMouseDown
        | (1 << 2)           // LeftMouseUp
        | (1 << 3)           // RightMouseDown
        | (1 << 4)           // RightMouseUp
        | (1 << 5)           // MouseMoved
        | (1 << 6)           // LeftMouseDragged
        | (1 << 7)           // RightMouseDragged
        | (1 << 10)          // KeyDown
        | (1 << 11)          // KeyUp
        | (1 << 12)          // FlagsChanged
        | (1 << 22)          // ScrollWheel
        | (1 << 25)          // OtherMouseDown
        | (1 << 26)          // OtherMouseUp
        | (1 << 27);         // OtherMouseDragged

    let ctx_ptr = Box::into_raw(Box::new(TapContext {
        ctrl,
        tap_ref: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
        state: std::cell::UnsafeCell::new(TapState {
            prod,
            rem_x: 0.0,
            rem_y: 0.0,
        }),
    }));

    // kCGSessionEventTap = 1, kCGHeadInsertEventTap = 0, kCGEventTapOptionDefault = 0
    let tap_ref = unsafe {
        CGEventTapCreate(
            1,
            0,
            0,
            mask,
            event_tap_callback,
            ctx_ptr as *mut std::ffi::c_void,
        )
    };
    if tap_ref.is_null() {
        unsafe {
            drop(Box::from_raw(ctx_ptr));
        }
        return Err(HalError::PermissionDenied);
    }
    unsafe {
        (*ctx_ptr)
            .tap_ref
            .store(tap_ref as *mut std::ffi::c_void, std::sync::atomic::Ordering::Release);
    }

    unsafe {
        let mach_port = CFMachPort::wrap_under_create_rule(tap_ref);
        let loop_source = mach_port
            .create_runloop_source(0)
            .map_err(|_| HalError::HookInstall("create_runloop_source failed".into()))?;
        CFRunLoop::get_current().add_source(&loop_source, kCFRunLoopCommonModes);
        CGEventTapEnable(tap_ref, true);
        CFRunLoop::run_current();
        drop(Box::from_raw(ctx_ptr));
    }
    Ok(())
}

pub struct MacInputInjector {
    held_keys: Mutex<HashSet<u16>>,
    held_buttons: Mutex<HashSet<MouseButton>>,
    active_flags: Mutex<CGEventFlags>,
    cursor_pos: Mutex<CGPoint>,
    last_click: Mutex<(std::time::Instant, CGPoint, i64, MouseButton)>,
    cached_displays: Mutex<(std::time::Instant, Vec<DisplayInfo>)>,
}

impl MacInputInjector {
    pub fn new() -> Arc<Self> {
        let initial_displays = enumerate_displays().unwrap_or_default();
        Arc::new(Self {
            held_keys: Mutex::new(HashSet::new()),
            held_buttons: Mutex::new(HashSet::new()),
            active_flags: Mutex::new(CGEventFlags::empty()),
            cursor_pos: Mutex::new(CGPoint::new(500.0, 500.0)),
            last_click: Mutex::new((
                std::time::Instant::now() - std::time::Duration::from_secs(5),
                CGPoint::new(0.0, 0.0),
                1,
                MouseButton::Left,
            )),
            cached_displays: Mutex::new((std::time::Instant::now(), initial_displays)),
        })
    }

    fn source() -> CGEventSource {
        CGEventSource::new(CGEventSourceStateID::HIDSystemState).unwrap()
    }

    fn clamp_to_cached_displays(&self, x: f64, y: f64, force_refresh: bool) -> CGPoint {
        let mut guard = self.cached_displays.lock().unwrap();
        if force_refresh || guard.0.elapsed() >= std::time::Duration::from_secs(2) {
            if let Ok(fresh) = enumerate_displays() {
                if !fresh.is_empty() {
                    guard.1 = fresh;
                }
            }
            guard.0 = std::time::Instant::now();
        }
        clamp_point_to_displays(x, y, &guard.1)
    }
}

fn clamp_point_to_displays(x: f64, y: f64, displays: &[DisplayInfo]) -> CGPoint {
    if displays.is_empty() {
        let bounds = CGDisplay::main().bounds();
        let max_x = (bounds.origin.x + bounds.size.width - 1.0).max(bounds.origin.x);
        let max_y = (bounds.origin.y + bounds.size.height - 1.0).max(bounds.origin.y);
        return CGPoint::new(x.clamp(bounds.origin.x, max_x), y.clamp(bounds.origin.y, max_y));
    }
    let mut best = CGPoint::new(x, y);
    let mut best_dist = f64::MAX;
    for d in displays {
        let min_x = d.x as f64;
        let min_y = d.y as f64;
        let max_x = (d.x + d.width as i32 - 1) as f64;
        let max_y = (d.y + d.height as i32 - 1) as f64;
        let cx = x.clamp(min_x, max_x.max(min_x));
        let cy = y.clamp(min_y, max_y.max(min_y));
        if (cx - x).abs() < 0.5 && (cy - y).abs() < 0.5 {
            return CGPoint::new(x, y);
        }
        let dist = (cx - x).powi(2) + (cy - y).powi(2);
        if dist < best_dist {
            best_dist = dist;
            best = CGPoint::new(cx, cy);
        }
    }
    best
}

impl InputInjector for MacInputInjector {
    fn inject_mouse_move(&self, dx: i32, dy: i32) {
        let pos = {
            let mut p = self.cursor_pos.lock().unwrap();
            let clamped = self.clamp_to_cached_displays(p.x + dx as f64, p.y + dy as f64, false);
            *p = clamped;
            clamped
        };
        let (ev_type, cg_btn) = {
            let held = self.held_buttons.lock().unwrap();
            if held.contains(&MouseButton::Left) {
                (CGEventType::LeftMouseDragged, CGMouseButton::Left)
            } else if held.contains(&MouseButton::Right) {
                (CGEventType::RightMouseDragged, CGMouseButton::Right)
            } else if !held.is_empty() {
                (CGEventType::OtherMouseDragged, CGMouseButton::Center)
            } else {
                (CGEventType::MouseMoved, CGMouseButton::Left)
            }
        };
        if let Ok(ev) = CGEvent::new_mouse_event(Self::source(), ev_type, pos, cg_btn) {
            ev.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx as i64);
            ev.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy as i64);
            ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED_MAGIC_TAG as i64);
            ev.set_flags(*self.active_flags.lock().unwrap());
            ev.post(CGEventTapLocation::HID);
        }
    }

    fn inject_mouse_abs(&self, x: i32, y: i32) {
        let clamped = self.clamp_to_cached_displays(x as f64, y as f64, true);
        {
            let mut pos = self.cursor_pos.lock().unwrap();
            *pos = clamped;
        }
        if let Ok(ev) = CGEvent::new_mouse_event(
            Self::source(),
            CGEventType::MouseMoved,
            clamped,
            CGMouseButton::Left,
        ) {
            ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED_MAGIC_TAG as i64);
            ev.post(CGEventTapLocation::HID);
        }
    }

    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) {
        {
            let mut guard = self.held_buttons.lock().unwrap();
            if pressed {
                guard.insert(button);
            } else {
                guard.remove(&button);
            }
        }
        let pos = *self.cursor_pos.lock().unwrap();
        let click_state = {
            let mut lc = self.last_click.lock().unwrap();
            let now = std::time::Instant::now();
            if pressed {
                let dist = ((pos.x - lc.1.x).powi(2) + (pos.y - lc.1.y).powi(2)).sqrt();
                if lc.3 == button
                    && now.duration_since(lc.0) <= std::time::Duration::from_millis(500)
                    && dist <= 6.0
                {
                    lc.2 = (lc.2 % 3) + 1;
                } else {
                    lc.2 = 1;
                }
                lc.0 = now;
                lc.1 = pos;
                lc.3 = button;
            }
            lc.2
        };
        let (ev_type, cg_btn) = match (button, pressed) {
            (MouseButton::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
            (MouseButton::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            (MouseButton::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
            (MouseButton::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
            (_, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
            (_, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        };
        if let Ok(ev) = CGEvent::new_mouse_event(Self::source(), ev_type, pos, cg_btn) {
            ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
            ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED_MAGIC_TAG as i64);
            ev.set_flags(*self.active_flags.lock().unwrap());
            ev.post(CGEventTapLocation::HID);
        }
    }

    fn inject_mouse_scroll(&self, dx: i32, dy: i32) {
        let scale = |v: i32| -> i64 {
            if v == 0 {
                0
            } else {
                let s = (v as f64 / 30.0).round() as i64;
                if s == 0 {
                    v.signum() as i64
                } else {
                    s
                }
            }
        };
        if let Ok(ev) = CGEvent::new(Self::source()) {
            ev.set_type(CGEventType::ScrollWheel);
            ev.set_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1, scale(dy));
            ev.set_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2, scale(dx));
            ev.set_integer_value_field(
                EventField::EVENT_SOURCE_USER_DATA,
                INJECTED_MAGIC_TAG as i64,
            );
            ev.post(CGEventTapLocation::HID);
        }
    }

    fn inject_key(&self, hid_usage: u16, pressed: bool) {
        let computed_flags = {
            let mut guard = self.held_keys.lock().unwrap();
            if pressed {
                guard.insert(hid_usage);
            } else {
                guard.remove(&hid_usage);
            }
            let mut f = CGEventFlags::empty();
            if guard.contains(&0xE0) || guard.contains(&0xE4) {
                f.insert(CGEventFlags::CGEventFlagControl);
            }
            if guard.contains(&0xE1) || guard.contains(&0xE5) {
                f.insert(CGEventFlags::CGEventFlagShift);
            }
            if guard.contains(&0xE2) || guard.contains(&0xE6) {
                f.insert(CGEventFlags::CGEventFlagAlternate);
            }
            if guard.contains(&0xE3) || guard.contains(&0xE7) {
                f.insert(CGEventFlags::CGEventFlagCommand);
            }
            f
        };
        {
            let mut flags = self.active_flags.lock().unwrap();
            *flags = computed_flags;
        }
        if let Some(kc) = hid_to_mac_keycode(hid_usage) {
            if let Ok(ev) = CGEvent::new_keyboard_event(Self::source(), kc, pressed) {
                ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, INJECTED_MAGIC_TAG as i64);
                ev.set_flags(computed_flags);
                ev.post(CGEventTapLocation::HID);
            }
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
        *self.active_flags.lock().unwrap() = CGEventFlags::empty();
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        let p = self.cursor_pos.lock().unwrap();
        Some((p.x as i32, p.y as i32))
    }
}

pub fn mac_keycode_to_hid(kc: u16) -> Option<u16> {
    match kc {
        0x35 => Some(0x29), // Esc
        0x00 => Some(0x04), // A
        0x0B => Some(0x05), // B
        0x08 => Some(0x06), // C
        0x02 => Some(0x07), // D
        0x0E => Some(0x08), // E
        0x03 => Some(0x09), // F
        0x05 => Some(0x0A), // G
        0x04 => Some(0x0B), // H
        0x22 => Some(0x0C), // I
        0x26 => Some(0x0D), // J
        0x28 => Some(0x0E), // K
        0x25 => Some(0x0F), // L
        0x2E => Some(0x10), // M
        0x2D => Some(0x11), // N
        0x1F => Some(0x12), // O
        0x23 => Some(0x13), // P
        0x0C => Some(0x14), // Q
        0x0F => Some(0x15), // R
        0x01 => Some(0x16), // S
        0x11 => Some(0x17), // T
        0x20 => Some(0x18), // U
        0x09 => Some(0x19), // V
        0x0D => Some(0x1A), // W
        0x07 => Some(0x1B), // X
        0x10 => Some(0x1C), // Y
        0x06 => Some(0x1D), // Z
        0x24 => Some(0x28), // Return
        0x33 => Some(0x2A), // Delete/Backspace
        0x30 => Some(0x2B), // Tab
        0x31 => Some(0x2C), // Space
        0x3B => Some(0xE0), // L-Control
        0x38 => Some(0xE1), // L-Shift
        0x3A => Some(0xE2), // L-Option
        0x37 => Some(0xE3), // L-Command
        0x7E => Some(0x52), // Up
        0x7D => Some(0x51), // Down
        0x7B => Some(0x50), // Left
        0x7C => Some(0x4F), // Right
        0x39 => Some(0x39), // CapsLock
        0x73 => Some(0x4A), // Home
        0x74 => Some(0x4B), // PageUp
        0x75 => Some(0x4C), // ForwardDelete
        0x77 => Some(0x4D), // End
        0x79 => Some(0x4E), // PageDown
        0x7A => Some(0x3A), // F1
        0x78 => Some(0x3B), // F2
        0x63 => Some(0x3C), // F3
        0x76 => Some(0x3D), // F4
        0x60 => Some(0x3E), // F5
        0x61 => Some(0x3F), // F6
        0x62 => Some(0x40), // F7
        0x64 => Some(0x41), // F8
        0x65 => Some(0x42), // F9
        0x6D => Some(0x43), // F10
        0x67 => Some(0x44), // F11
        0x6F => Some(0x45), // F12
        // Number row 1..9, 0
        0x12 => Some(0x1E), // 1
        0x13 => Some(0x1F), // 2
        0x14 => Some(0x20), // 3
        0x15 => Some(0x21), // 4
        0x17 => Some(0x22), // 5
        0x16 => Some(0x23), // 6
        0x1A => Some(0x24), // 7
        0x1C => Some(0x25), // 8
        0x19 => Some(0x26), // 9
        0x1D => Some(0x27), // 0
        // Punctuation & special characters
        0x1B => Some(0x2D), // - _
        0x18 => Some(0x2E), // = +
        0x21 => Some(0x2F), // [ {
        0x1E => Some(0x30), // ] }
        0x2A => Some(0x31), // \ |
        0x29 => Some(0x33), // ; :
        0x27 => Some(0x34), // ' "
        0x32 => Some(0x35), // ` ~
        0x2B => Some(0x36), // , <
        0x2F => Some(0x37), // . >
        0x2C => Some(0x38), // / ?
        // Right modifiers
        0x3E => Some(0xE4), // R-Control
        0x3C => Some(0xE5), // R-Shift
        0x3D => Some(0xE6), // R-Option
        0x36 => Some(0xE7), // R-Command
        // Numpad
        0x47 => Some(0x53), // Clear / NumLock
        0x4B => Some(0x54), // KP /
        0x43 => Some(0x55), // KP *
        0x4E => Some(0x56), // KP -
        0x45 => Some(0x57), // KP +
        0x4C => Some(0x58), // KP Enter
        0x53 => Some(0x59), // KP 1
        0x54 => Some(0x5A), // KP 2
        0x55 => Some(0x5B), // KP 3
        0x56 => Some(0x5C), // KP 4
        0x57 => Some(0x5D), // KP 5
        0x58 => Some(0x5E), // KP 6
        0x59 => Some(0x5F), // KP 7
        0x5B => Some(0x60), // KP 8
        0x5C => Some(0x61), // KP 9
        0x52 => Some(0x62), // KP 0
        0x41 => Some(0x63), // KP .
        _ => None,
    }
}

pub fn hid_to_mac_keycode(hid: u16) -> Option<u16> {
    match hid {
        0x29 => Some(0x35),
        0x04 => Some(0x00),
        0x05 => Some(0x0B),
        0x06 => Some(0x08),
        0x07 => Some(0x02),
        0x08 => Some(0x0E),
        0x09 => Some(0x03),
        0x0A => Some(0x05),
        0x0B => Some(0x04),
        0x0C => Some(0x22),
        0x0D => Some(0x26),
        0x0E => Some(0x28),
        0x0F => Some(0x25),
        0x10 => Some(0x2E),
        0x11 => Some(0x2D),
        0x12 => Some(0x1F),
        0x13 => Some(0x23),
        0x14 => Some(0x0C),
        0x15 => Some(0x0F),
        0x16 => Some(0x01),
        0x17 => Some(0x11),
        0x18 => Some(0x20),
        0x19 => Some(0x09),
        0x1A => Some(0x0D),
        0x1B => Some(0x07),
        0x1C => Some(0x10),
        0x1D => Some(0x06),
        0x28 => Some(0x24),
        0x2A => Some(0x33),
        0x2B => Some(0x30),
        0x2C => Some(0x31),
        0xE0 => Some(0x3B),
        0xE1 => Some(0x38),
        0xE2 => Some(0x3A),
        0xE3 => Some(0x37),
        0x52 => Some(0x7E),
        0x51 => Some(0x7D),
        0x50 => Some(0x7B),
        0x4F => Some(0x7C),
        0x39 => Some(0x39),
        0x4A => Some(0x73),
        0x4B => Some(0x74),
        0x4C => Some(0x75),
        0x4D => Some(0x77),
        0x4E => Some(0x79),
        0x3A => Some(0x7A),
        0x3B => Some(0x78),
        0x3C => Some(0x63),
        0x3D => Some(0x76),
        0x3E => Some(0x60),
        0x3F => Some(0x61),
        0x40 => Some(0x62),
        0x41 => Some(0x64),
        0x42 => Some(0x65),
        0x43 => Some(0x6D),
        0x44 => Some(0x67),
        0x45 => Some(0x6F),
        // Number row 1..9, 0
        0x1E => Some(0x12),
        0x1F => Some(0x13),
        0x20 => Some(0x14),
        0x21 => Some(0x15),
        0x22 => Some(0x17),
        0x23 => Some(0x16),
        0x24 => Some(0x1A),
        0x25 => Some(0x1C),
        0x26 => Some(0x19),
        0x27 => Some(0x1D),
        // Punctuation & special characters
        0x2D => Some(0x1B),
        0x2E => Some(0x18),
        0x2F => Some(0x21),
        0x30 => Some(0x1E),
        0x31 => Some(0x2A),
        0x33 => Some(0x29),
        0x34 => Some(0x27),
        0x35 => Some(0x32),
        0x36 => Some(0x2B),
        0x37 => Some(0x2F),
        0x38 => Some(0x2C),
        // Right modifiers
        0xE4 => Some(0x3E),
        0xE5 => Some(0x3C),
        0xE6 => Some(0x3D),
        0xE7 => Some(0x36),
        // Numpad
        0x53 => Some(0x47),
        0x54 => Some(0x4B),
        0x55 => Some(0x43),
        0x56 => Some(0x4E),
        0x57 => Some(0x45),
        0x58 => Some(0x4C),
        0x59 => Some(0x53),
        0x5A => Some(0x54),
        0x5B => Some(0x55),
        0x5C => Some(0x56),
        0x5D => Some(0x57),
        0x5E => Some(0x58),
        0x5F => Some(0x59),
        0x60 => Some(0x5B),
        0x61 => Some(0x5C),
        0x62 => Some(0x52),
        0x63 => Some(0x41),
        _ => None,
    }
}

pub fn park_cursor_at(x: i32, y: i32) {
    enable_background_cursor_control();
    let _ = CGDisplay::warp_mouse_cursor_position(CGPoint::new(x as f64, y as f64));
    let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(false);
    let _ = CGDisplay::main().hide_cursor();
}

pub fn unpark_cursor() {
    let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(true);
    let _ = CGDisplay::main().show_cursor();
}

static LAST_SELF_WRITE_COUNT: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(isize::MIN);

pub struct MacClipboardProvider;

impl MacClipboardProvider {
    pub fn new() -> Arc<Self> {
        Arc::new(Self)
    }

    /// Zero-overhead clipboard watcher: polls `NSPasteboard.changeCount` in-process (~5us)
    /// and only invokes `osascript`/`pbpaste` when the clipboard actually changes.
    pub fn run_listener<F: Fn(ClipboardContent) + Send + 'static>(on_change: F) {
        tracing::info!("MacClipboardProvider listener started (NSPasteboard.changeCount)");
        let mut last_count: Option<isize> = unsafe { pasteboard_change_count() };
        let mut last: Option<ClipboardContent> = None;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let cur_count = unsafe { pasteboard_change_count() };
            if cur_count.is_some() && cur_count == last_count {
                continue;
            }
            last_count = cur_count;

            let self_count = LAST_SELF_WRITE_COUNT.load(std::sync::atomic::Ordering::SeqCst);
            if let Some(c) = cur_count {
                if self_count != isize::MIN && c == self_count {
                    continue;
                }
            }

            // Small settle delay so Finder / apps finish populating pasteboard & self-write finishes.
            std::thread::sleep(std::time::Duration::from_millis(30));
            let self_count_after = LAST_SELF_WRITE_COUNT.load(std::sync::atomic::Ordering::SeqCst);
            if let Some(c) = cur_count {
                if self_count_after != isize::MIN && c == self_count_after {
                    continue;
                }
            }

            let current = if let Some(files) = Self.get_files() {
                Some(ClipboardContent::Files(files))
            } else if let Some(img_path) = Self.get_image_file() {
                tracing::info!(
                    path = %img_path.display(),
                    "MacClipboardProvider captured clipboard image as PNG"
                );
                Some(ClipboardContent::Files(vec![img_path]))
            } else {
                Self.get_text().map(ClipboardContent::Text)
            };
            if let Some(item) = current {
                if cur_count.is_some() || last.as_ref() != Some(&item) {
                    last = Some(item.clone());
                    on_change(item);
                }
            }
        }
    }

    /// Captures a clipboard image (`public.png`, or `public.tiff` when no plain text is present)
    /// into a temporary PNG file so it can be transferred over the file-clipboard pipeline and
    /// pasted directly into Windows Explorer / Finder.
    fn get_image_file(&self) -> Option<std::path::PathBuf> {
        let dir = std::env::temp_dir().join("p2pkm_clipboard");
        let _ = std::fs::create_dir_all(&dir);
        prune_old_clipboard_images(&dir, 10);

        let escaped_dir = dir
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let script = format!(
            r#"ObjC.import("Foundation");
ObjC.import("AppKit");
var pb = $.NSPasteboard.generalPasteboard;
var outDir = "{escaped_dir}";
var result = "";
try {{
  var pngData = pb.dataForType("public.png");
  var hasPng = pngData && !pngData.isNil() && pngData.length > 0;
  if (!hasPng) {{
    var txt = pb.stringForType("public.utf8-plain-text");
    var hasText = txt && !txt.isNil() && ObjC.unwrap(txt).length > 0;
    if (!hasText) {{
      var tiffData = pb.dataForType("public.tiff");
      if (tiffData && !tiffData.isNil() && tiffData.length > 0) {{
        var rep = $.NSBitmapImageRep.imageRepWithData(tiffData);
        if (rep && !rep.isNil()) {{
          // 4 == NSBitmapImageFileTypePNG
          pngData = rep.representationUsingTypeProperties(4, $({{}}));
          hasPng = pngData && !pngData.isNil() && pngData.length > 0;
        }}
      }}
    }}
  }}
  if (hasPng) {{
    var d = new Date();
    function pad(n) {{ return (n < 10 ? "0" : "") + n; }}
    var ms = ("00" + d.getMilliseconds()).slice(-3);
    var name = "screenshot_" + d.getFullYear() + pad(d.getMonth() + 1) + pad(d.getDate())
      + "_" + pad(d.getHours()) + pad(d.getMinutes()) + pad(d.getSeconds()) + "_" + ms + ".png";
    var fullPath = outDir + "/" + name;
    if (pngData.writeToFileAtomically(fullPath, true)) {{
      result = fullPath;
    }}
  }}
}} catch (e) {{}}
result;"#
        );
        let out = match std::process::Command::new("osascript")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .args(["-l", "JavaScript", "-e", &script])
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(?e, "MacClipboardProvider::get_image_file failed to spawn osascript");
                return None;
            }
        };
        if !out.status.success() {
            return None;
        }
        let path_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if path_str.is_empty() {
            None
        } else {
            let p = std::path::PathBuf::from(path_str);
            if p.is_file() {
                Some(p)
            } else {
                None
            }
        }
    }
}

fn prune_old_clipboard_images(dir: &std::path::Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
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

impl ClipboardProvider for MacClipboardProvider {
    fn get_text(&self) -> Option<String> {
        let out = match std::process::Command::new("pbpaste")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(?e, "MacClipboardProvider::get_text failed to spawn pbpaste");
                return None;
            }
        };
        if !out.status.success() {
            tracing::warn!(
                status = ?out.status,
                stderr = %String::from_utf8_lossy(&out.stderr),
                "MacClipboardProvider::get_text pbpaste exited with error"
            );
            return None;
        }
        match String::from_utf8(out.stdout) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(?e, "MacClipboardProvider::get_text invalid UTF-8 from pbpaste");
                None
            }
        }
    }

    fn set_text(&self, text: &str) {
        use std::io::Write;
        match std::process::Command::new("pbcopy")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .stdin(std::process::Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    if let Err(e) = stdin.write_all(text.as_bytes()) {
                        tracing::warn!(
                            bytes = text.len(),
                            ?e,
                            "MacClipboardProvider::set_text failed writing to pbcopy stdin"
                        );
                    }
                }
                match child.wait() {
                    Ok(status) if !status.success() => {
                        tracing::warn!(
                            ?status,
                            bytes = text.len(),
                            "MacClipboardProvider::set_text pbcopy exited with error"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            ?e,
                            bytes = text.len(),
                            "MacClipboardProvider::set_text failed waiting for pbcopy"
                        );
                    }
                    _ => {
                        if let Some(c) = unsafe { pasteboard_change_count() } {
                            LAST_SELF_WRITE_COUNT.store(c, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    ?e,
                    bytes = text.len(),
                    "MacClipboardProvider::set_text failed to spawn pbcopy"
                );
            }
        }
    }

    fn get_files(&self) -> Option<Vec<std::path::PathBuf>> {
        let script = r#"ObjC.import("Foundation");
ObjC.import("AppKit");
var pb = $.NSPasteboard.generalPasteboard;
var out = [];
try {
  var opts = $({ NSPasteboardURLReadingFileURLsOnlyKey: true });
  var urls = pb.readObjectsForClassesOptions($([$.NSURL]), opts);
  if (urls && urls.count > 0) {
    for (var i = 0; i < urls.count; i++) {
      var u = urls.objectAtIndex(i);
      if (u.isFileURL) {
        var fp = u.filePathURL;
        var p = fp ? fp.path : u.path;
        if (p) out.push(ObjC.unwrap(p));
      }
    }
  }
} catch (e) {}
if (out.length === 0) {
  try {
    var plist = pb.propertyListForType("NSFilenamesPboardType");
    if (plist && plist.count > 0) {
      for (var i = 0; i < plist.count; i++) {
        out.push(ObjC.unwrap(plist.objectAtIndex(i)));
      }
    }
  } catch (e) {}
}
out.join("\n");"#;
        let out = match std::process::Command::new("osascript")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .args(["-l", "JavaScript", "-e", script])
            .output()
        {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(?e, "MacClipboardProvider::get_files failed to spawn osascript");
                return None;
            }
        };
        if !out.status.success() {
            tracing::warn!(
                status = ?out.status,
                stderr = %String::from_utf8_lossy(&out.stderr),
                "MacClipboardProvider::get_files osascript exited with error"
            );
            return None;
        }
        let s = match String::from_utf8(out.stdout) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(?e, "MacClipboardProvider::get_files invalid UTF-8 from osascript");
                return None;
            }
        };
        let paths: Vec<std::path::PathBuf> = s
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(std::path::PathBuf::from)
            .collect();
        if paths.is_empty() {
            None
        } else {
            Some(paths)
        }
    }

    fn set_files(&self, paths: &[std::path::PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let arr_items: Vec<String> = paths
            .iter()
            .map(|p| {
                let escaped = p
                    .to_string_lossy()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
                    .replace('\n', "\\n");
                format!("\"{escaped}\"")
            })
            .collect();
        let script = format!(
            r#"ObjC.import("Foundation");
ObjC.import("AppKit");
var pb = $.NSPasteboard.generalPasteboard;
pb.clearContents;
var arr = $.NSMutableArray.alloc.init;
var paths = [{}];
for (var i = 0; i < paths.length; i++) {{
  arr.addObject($.NSURL.fileURLWithPath(paths[i]));
}}
var ok = pb.writeObjects(arr);
if (!ok) {{ throw new Error("NSPasteboard.writeObjects returned false"); }}"#,
            arr_items.join(", ")
        );
        match std::process::Command::new("osascript")
            .env("LANG", "en_US.UTF-8")
            .env("LC_CTYPE", "en_US.UTF-8")
            .args(["-l", "JavaScript", "-e", &script])
            .output()
        {
            Ok(out) => {
                if !out.status.success() {
                    tracing::warn!(
                        status = ?out.status,
                        stderr = %String::from_utf8_lossy(&out.stderr),
                        "MacClipboardProvider::set_files osascript failed"
                    );
                } else if let Some(c) = unsafe { pasteboard_change_count() } {
                    LAST_SELF_WRITE_COUNT.store(c, std::sync::atomic::Ordering::SeqCst);
                }
            }
            Err(e) => {
                tracing::warn!(?e, "MacClipboardProvider::set_files failed to spawn osascript");
            }
        }
    }
}

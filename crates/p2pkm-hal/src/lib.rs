use p2pkm_proto::MouseButton;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use thiserror::Error;

pub const INJECTED_MAGIC_TAG: usize = 0x5032_504B; // "P2PK"

#[derive(Debug, Error)]
pub enum HalError {
    #[error("failed to install OS input hook: {0}")]
    HookInstall(String),
    #[error("accessibility or input monitoring permission denied")]
    PermissionDenied,
    #[error("failed to enumerate displays: {0}")]
    DisplayEnum(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawInputEvent {
    MouseMove {
        dx: i32,
        dy: i32,
        abs_x: i32,
        abs_y: i32,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    MouseScroll {
        dx: i32,
        dy: i32,
    },
    Key {
        hid_usage: u16,
        pressed: bool,
    },
    /// Emitted when physical user hits the emergency panic hotkey (Ctrl+Alt+Shift+Esc).
    PanicHotkey,
    /// Emitted when physical user hits the configurable Pause/Resume hotkey.
    PauseHotkey,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub is_primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
}

pub const HOTKEY_MOD_CTRL: u32 = 1 << 16;
pub const HOTKEY_MOD_ALT: u32 = 1 << 17;
pub const HOTKEY_MOD_SHIFT: u32 = 1 << 18;
pub const HOTKEY_MOD_META: u32 = 1 << 19;

pub struct HookControl {
    /// True when this machine is CONTROLLING another peer (local input suppressed).
    pub suppress_local: AtomicBool,
    /// True when emergency panic hotkey was triggered.
    pub panic_triggered: AtomicBool,
    /// IEEE-754 f64 bits for outgoing remote pointer speed/DPI multiplier (default 1.0).
    mouse_scale_bits: AtomicU64,
    /// Packed pause/resume hotkey: low 16 bits = USB HID usage (0 = disabled), bits 16..20 = modifiers.
    pause_hotkey: AtomicU32,
    /// Debounce flag so holding the pause hotkey doesn't rapidly toggle on OS key repeat.
    pause_hotkey_held: AtomicBool,
    /// Lock-free optional callback invoked by OS hooks to wake the async input loop immediately
    /// without waiting for OS timer coalescing / App Nap sleep intervals.
    waker: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
}

impl HookControl {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            suppress_local: AtomicBool::new(false),
            panic_triggered: AtomicBool::new(false),
            mouse_scale_bits: AtomicU64::new(1.0_f64.to_bits()),
            pause_hotkey: AtomicU32::new(0),
            pause_hotkey_held: AtomicBool::new(false),
            waker: std::sync::OnceLock::new(),
        })
    }

    #[inline(always)]
    pub fn set_mouse_scale(&self, scale: f64) {
        let clamped = if scale.is_finite() {
            scale.clamp(0.25, 6.0)
        } else {
            1.0
        };
        self.mouse_scale_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn mouse_scale(&self) -> f64 {
        f64::from_bits(self.mouse_scale_bits.load(Ordering::Relaxed))
    }

    /// Parses a human-readable shortcut string (e.g. `"Ctrl+Alt+P"`, `"Cmd+Shift+F9"`, `"ScrollLock"`)
    /// into a packed `u32` (low 16 bits = USB HID usage, bits 16..20 = modifier mask). Returns `0` if empty/invalid.
    pub fn parse_hotkey_str(s: &str) -> u32 {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return 0;
        }
        let mut mods: u32 = 0;
        let mut hid: u16 = 0;
        for raw_tok in trimmed.split('+') {
            let tok = raw_tok.trim().to_ascii_lowercase();
            if tok.is_empty() {
                continue;
            }
            match tok.as_str() {
                "ctrl" | "control" => mods |= HOTKEY_MOD_CTRL,
                "alt" | "opt" | "option" => mods |= HOTKEY_MOD_ALT,
                "shift" => mods |= HOTKEY_MOD_SHIFT,
                "win" | "cmd" | "command" | "meta" | "super" => mods |= HOTKEY_MOD_META,
                key => {
                    if let Some(code) = Self::key_name_to_hid(key) {
                        hid = code;
                    }
                }
            }
        }
        if hid == 0 {
            0
        } else {
            mods | (hid as u32)
        }
    }

    fn key_name_to_hid(key: &str) -> Option<u16> {
        if key.len() == 1 {
            let b = key.as_bytes()[0];
            if b.is_ascii_lowercase() {
                return Some(0x04 + (b - b'a') as u16);
            }
            if (b'1'..=b'9').contains(&b) {
                return Some(0x1E + (b - b'1') as u16);
            }
            if b == b'0' {
                return Some(0x27);
            }
        }
        match key {
            "enter" | "return" => Some(0x28),
            "esc" | "escape" => Some(0x29),
            "backspace" => Some(0x2A),
            "tab" => Some(0x2B),
            "space" | " " => Some(0x2C),
            "-" | "minus" => Some(0x2D),
            "=" | "equal" => Some(0x2E),
            "[" | "bracketleft" => Some(0x2F),
            "]" | "bracketright" => Some(0x30),
            "\\" | "backslash" => Some(0x31),
            ";" | "semicolon" => Some(0x33),
            "'" | "quote" => Some(0x34),
            "`" | "backquote" => Some(0x35),
            "," | "comma" => Some(0x36),
            "." | "period" => Some(0x37),
            "/" | "slash" => Some(0x38),
            "f1" => Some(0x3A),
            "f2" => Some(0x3B),
            "f3" => Some(0x3C),
            "f4" => Some(0x3D),
            "f5" => Some(0x3E),
            "f6" => Some(0x3F),
            "f7" => Some(0x40),
            "f8" => Some(0x41),
            "f9" => Some(0x42),
            "f10" => Some(0x43),
            "f11" => Some(0x44),
            "f12" => Some(0x45),
            "printscreen" | "prtsc" => Some(0x46),
            "scrolllock" => Some(0x47),
            "pause" | "break" => Some(0x48),
            "insert" => Some(0x49),
            "home" => Some(0x4A),
            "pageup" => Some(0x4B),
            "delete" | "del" => Some(0x4C),
            "end" => Some(0x4D),
            "pagedown" => Some(0x4E),
            "arrowright" | "right" => Some(0x4F),
            "arrowleft" | "left" => Some(0x50),
            "arrowdown" | "down" => Some(0x51),
            "arrowup" | "up" => Some(0x52),
            _ => None,
        }
    }

    pub fn set_pause_hotkey_str(&self, s: &str) {
        let packed = Self::parse_hotkey_str(s);
        self.pause_hotkey.store(packed, Ordering::Release);
        self.pause_hotkey_held.store(false, Ordering::Release);
    }

    /// Evaluates a physical key event against the configured pause hotkey.
    /// Returns `(triggered, swallow_os_event)`.
    #[inline]
    pub fn check_pause_hotkey(
        &self,
        hid: u16,
        pressed: bool,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) -> (bool, bool) {
        let packed = self.pause_hotkey.load(Ordering::Acquire);
        if packed == 0 {
            return (false, false);
        }
        let target_hid = (packed & 0xFFFF) as u16;
        if hid != target_hid {
            return (false, false);
        }
        if !pressed {
            let was_held = self.pause_hotkey_held.swap(false, Ordering::AcqRel);
            return (false, was_held);
        }
        let mut mods = 0u32;
        if ctrl {
            mods |= HOTKEY_MOD_CTRL;
        }
        if alt {
            mods |= HOTKEY_MOD_ALT;
        }
        if shift {
            mods |= HOTKEY_MOD_SHIFT;
        }
        if meta {
            mods |= HOTKEY_MOD_META;
        }
        let target_mods = packed & 0x000F_0000;
        if mods == target_mods {
            let was_held = self.pause_hotkey_held.swap(true, Ordering::AcqRel);
            (!was_held, true)
        } else {
            (false, false)
        }
    }

    pub fn set_waker<F: Fn() + Send + Sync + 'static>(&self, f: F) {
        let _ = self.waker.set(Box::new(f));
    }

    #[inline(always)]
    pub fn notify_input(&self) {
        if let Some(f) = self.waker.get() {
            f();
        }
    }

    #[inline(always)]
    pub fn is_suppressed(&self) -> bool {
        self.suppress_local.load(Ordering::Relaxed)
    }

    #[inline(always)]
    pub fn set_suppressed(&self, suppress: bool) {
        self.suppress_local.store(suppress, Ordering::Release);
    }

    #[inline(always)]
    pub fn trigger_panic(&self) {
        self.suppress_local.store(false, Ordering::Release);
        self.panic_triggered.store(true, Ordering::Release);
    }
}

pub trait InputInjector: Send + Sync {
    fn inject_mouse_move(&self, dx: i32, dy: i32);
    fn inject_mouse_abs(&self, x: i32, y: i32);
    fn inject_mouse_button(&self, button: MouseButton, pressed: bool);
    fn inject_mouse_scroll(&self, dx: i32, dy: i32);
    fn inject_key(&self, hid_usage: u16, pressed: bool);
    fn release_all_held(&self);
    fn cursor_pos(&self) -> Option<(i32, i32)> {
        None
    }
    /// Returns `false` when the OS is on a locked / secure desktop (e.g. Windows Lock Screen / UAC)
    /// where user-mode input injection is blocked by the kernel.
    fn is_desktop_interactive(&self) -> bool {
        true
    }
    /// Non-blocking background tick (called every ~100ms by lease watchdog) to refresh cached
    /// OS desktop accessibility & cursor coordinates off the hot datagram path.
    fn poll_desktop_health(&self) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Text(String),
    Files(Vec<std::path::PathBuf>),
}

pub trait ClipboardProvider: Send + Sync {
    fn get_text(&self) -> Option<String>;
    fn set_text(&self, text: &str);
    fn get_files(&self) -> Option<Vec<std::path::PathBuf>> {
        None
    }
    fn set_files(&self, _paths: &[std::path::PathBuf]) {}
}

#[derive(Default)]
pub struct MockClipboard {
    pub text: Mutex<Option<String>>,
    pub files: Mutex<Vec<std::path::PathBuf>>,
}

impl MockClipboard {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
}

impl ClipboardProvider for MockClipboard {
    fn get_text(&self) -> Option<String> {
        self.text.lock().unwrap().clone()
    }

    fn set_text(&self, text: &str) {
        *self.text.lock().unwrap() = Some(text.to_string());
    }

    fn get_files(&self) -> Option<Vec<std::path::PathBuf>> {
        let f = self.files.lock().unwrap();
        if f.is_empty() {
            None
        } else {
            Some(f.clone())
        }
    }

    fn set_files(&self, paths: &[std::path::PathBuf]) {
        *self.files.lock().unwrap() = paths.to_vec();
    }
}

/// Deterministic mock injector for unit & integration tests.
pub struct MockInputHal {
    pub events: Mutex<Vec<RawInputEvent>>,
    pub release_all_count: Mutex<u32>,
    pub pos: Mutex<(i32, i32)>,
    pub desktop_interactive: AtomicBool,
}

impl Default for MockInputHal {
    fn default() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            release_all_count: Mutex::new(0),
            pos: Mutex::new((0, 0)),
            desktop_interactive: AtomicBool::new(true),
        }
    }
}

impl MockInputHal {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn take_events(&self) -> Vec<RawInputEvent> {
        let mut guard = self.events.lock().unwrap();
        std::mem::take(&mut *guard)
    }
}

impl InputInjector for MockInputHal {
    fn inject_mouse_move(&self, dx: i32, dy: i32) {
        {
            let mut p = self.pos.lock().unwrap();
            p.0 = (p.0 + dx).max(0);
            p.1 = (p.1 + dy).max(0);
        }
        self.events.lock().unwrap().push(RawInputEvent::MouseMove {
            dx,
            dy,
            abs_x: 0,
            abs_y: 0,
        });
    }

    fn inject_mouse_abs(&self, x: i32, y: i32) {
        *self.pos.lock().unwrap() = (x, y);
        self.events.lock().unwrap().push(RawInputEvent::MouseMove {
            dx: 0,
            dy: 0,
            abs_x: x,
            abs_y: y,
        });
    }

    fn cursor_pos(&self) -> Option<(i32, i32)> {
        if self.desktop_interactive.load(Ordering::Relaxed) {
            Some(*self.pos.lock().unwrap())
        } else {
            None
        }
    }

    fn is_desktop_interactive(&self) -> bool {
        self.desktop_interactive.load(Ordering::Relaxed)
    }

    fn inject_mouse_button(&self, button: MouseButton, pressed: bool) {
        self.events
            .lock()
            .unwrap()
            .push(RawInputEvent::MouseButton { button, pressed });
    }

    fn inject_mouse_scroll(&self, dx: i32, dy: i32) {
        self.events
            .lock()
            .unwrap()
            .push(RawInputEvent::MouseScroll { dx, dy });
    }

    fn inject_key(&self, hid_usage: u16, pressed: bool) {
        self.events
            .lock()
            .unwrap()
            .push(RawInputEvent::Key { hid_usage, pressed });
    }

    fn release_all_held(&self) {
        *self.release_all_count.lock().unwrap() += 1;
    }
}

#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_control_panic_resets_suppression() {
        let ctrl = HookControl::new();
        ctrl.set_suppressed(true);
        assert!(ctrl.is_suppressed());
        ctrl.trigger_panic();
        assert!(!ctrl.is_suppressed());
        assert!(ctrl.panic_triggered.load(Ordering::Acquire));
    }

    #[test]
    fn mock_hal_records_events() {
        let hal = MockInputHal::new();
        hal.inject_mouse_move(10, -5);
        hal.inject_key(0x04, true);
        hal.inject_mouse_button(MouseButton::Left, true);
        hal.release_all_held();

        let evs = hal.take_events();
        assert_eq!(evs.len(), 3);
        assert_eq!(*hal.release_all_count.lock().unwrap(), 1);
    }

    #[test]
    fn pause_hotkey_parse_match_and_debounce() {
        let ctrl = HookControl::new();
        ctrl.set_pause_hotkey_str("Ctrl+Alt+P");
        // Wrong modifiers
        assert_eq!(ctrl.check_pause_hotkey(0x13, true, true, false, false, false), (false, false));
        // Extra shift modifier
        assert_eq!(ctrl.check_pause_hotkey(0x13, true, true, true, true, false), (false, false));
        // Exact match triggers once and swallows
        assert_eq!(ctrl.check_pause_hotkey(0x13, true, true, true, false, false), (true, true));
        // Key repeat does not re-trigger but still swallows
        assert_eq!(ctrl.check_pause_hotkey(0x13, true, true, true, false, false), (false, true));
        // Key release clears debounce and swallows
        assert_eq!(ctrl.check_pause_hotkey(0x13, false, true, true, false, false), (false, true));
        // Next press triggers again
        assert_eq!(ctrl.check_pause_hotkey(0x13, true, true, true, false, false), (true, true));
        // Empty string disables
        ctrl.set_pause_hotkey_str("");
        assert_eq!(ctrl.check_pause_hotkey(0x13, true, true, true, false, false), (false, false));
    }
}

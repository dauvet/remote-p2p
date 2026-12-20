#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
mod win_service;

use p2pkm_engine::{
    facing_peer_logical_size, AppConfig, CustomKeyMap, KeyMapMode, Language, PeerDisplayNode,
    PeerPlacement, VirtualDesktop,
};
use p2pkm_hal::{ClipboardContent, ClipboardProvider, HookControl, InputInjector, RawInputEvent};
use p2pkm_net::{FocusState, MdnsDiscovery, MeshNode};
use p2pkm_proto::{OsKind, PeerId, ScreenEdge};
use rtrb::RingBuffer;
#[cfg(target_os = "windows")]
use serde::Deserialize;
use serde::Serialize;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{Manager, WindowEvent};
use tokio::sync::{mpsc, RwLock};
use tracing::{error, info};
use uuid::Uuid;

#[cfg(target_os = "windows")]
fn platform_os() -> OsKind {
    OsKind::Windows
}
#[cfg(target_os = "macos")]
fn platform_os() -> OsKind {
    OsKind::MacOS
}

#[cfg(target_os = "windows")]
fn create_injector() -> Arc<dyn InputInjector> {
    p2pkm_hal::windows::WinInputInjector::new()
}
#[cfg(target_os = "macos")]
fn create_injector() -> Arc<dyn InputInjector> {
    p2pkm_hal::macos::MacInputInjector::new()
}

#[cfg(target_os = "windows")]
fn create_clipboard() -> Option<Arc<dyn ClipboardProvider>> {
    Some(p2pkm_hal::windows::WinClipboardProvider::new())
}
#[cfg(target_os = "macos")]
fn create_clipboard() -> Option<Arc<dyn ClipboardProvider>> {
    Some(p2pkm_hal::macos::MacClipboardProvider::new())
}

#[cfg(target_os = "windows")]
fn park_cursor(x: i32, y: i32) {
    p2pkm_hal::windows::park_cursor_at(x, y);
}
#[cfg(target_os = "macos")]
fn park_cursor(x: i32, y: i32) {
    p2pkm_hal::macos::park_cursor_at(x, y);
}

#[cfg(target_os = "windows")]
fn unpark_cursor() {
    p2pkm_hal::windows::unpark_cursor();
}
#[cfg(target_os = "macos")]
fn unpark_cursor() {
    p2pkm_hal::macos::unpark_cursor();
}

#[cfg(target_os = "windows")]
fn enumerate_displays() -> Vec<p2pkm_hal::DisplayInfo> {
    p2pkm_hal::windows::enumerate_displays().unwrap_or_default()
}
#[cfg(target_os = "macos")]
fn enumerate_displays() -> Vec<p2pkm_hal::DisplayInfo> {
    p2pkm_hal::macos::enumerate_displays().unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn can_suppress_outgoing() -> bool {
    true
}
#[cfg(target_os = "macos")]
fn can_suppress_outgoing() -> bool {
    p2pkm_hal::macos::is_accessibility_trusted()
}

fn os_label(os: OsKind) -> &'static str {
    match os {
        OsKind::Windows => "Windows",
        OsKind::MacOS => "macOS",
        OsKind::Linux => "Linux",
    }
}

struct AppState {
    node: Arc<MeshNode>,
    hook_ctrl: Arc<HookControl>,
    desktop: Arc<RwLock<VirtualDesktop>>,
    local_node: Arc<RwLock<PeerDisplayNode>>,
    local_rects: Arc<RwLock<Vec<p2pkm_proto::RemoteDisplayRect>>>,
    config: Arc<RwLock<AppConfig>>,
    config_path: PathBuf,
    overshoot_limit: Arc<AtomicI32>,
    allow_outgoing: Arc<AtomicBool>,
    pause_menu: Arc<std::sync::Mutex<Option<MenuItem<tauri::Wry>>>>,
    tray_icon: Arc<std::sync::Mutex<Option<TrayIcon<tauri::Wry>>>>,
}

static OSD_GENERATION: AtomicU64 = AtomicU64::new(0);

fn init_osd_window(app: &tauri::AppHandle) {
    if app.get_webview_window("osd").is_some() {
        return;
    }
    let builder = tauri::WebviewWindowBuilder::new(
        app,
        "osd",
        tauri::WebviewUrl::App("osd.html".into()),
    )
    .title("P2P Remote Status")
    .inner_size(560.0, 160.0)
    .resizable(false)
    .decorations(false)
    .transparent(true)
    .always_on_top(true)
    .skip_taskbar(true)
    .focused(false)
    .shadow(false)
    .visible(false);

    if let Ok(win) = builder.build() {
        let _ = win.set_ignore_cursor_events(true);
        #[cfg(target_os = "windows")]
        if let Ok(hwnd) = win.hwnd() {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::{
                GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
            };
            unsafe {
                let h = HWND(hwnd.0);
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
                let new_ex = ex
                    | (WS_EX_NOACTIVATE.0 as isize)
                    | (WS_EX_TRANSPARENT.0 as isize)
                    | (WS_EX_TOOLWINDOW.0 as isize);
                SetWindowLongPtrW(h, GWL_EXSTYLE, new_ex);
            }
        }
    }
}

fn show_status_osd(app: &tauri::AppHandle, paused: bool, is_vi: bool) {
    let gen = OSD_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let label = match (paused, is_vi) {
        (true, true) => "⏸ TẠM DỪNG",
        (false, true) => "▶ ĐANG CHẠY",
        (true, false) => "⏸ PAUSED",
        (false, false) => "▶ ACTIVE",
    };

    let app_show = app.clone();
    let _ = app.run_on_main_thread(move || {
        init_osd_window(&app_show);
        if let Some(win) = app_show.get_webview_window("osd") {
            let _ = win.set_ignore_cursor_events(true);
            if let Ok(Some(mon)) = app_show.primary_monitor() {
                let sf = mon.scale_factor();
                let pos = mon.position();
                let size = mon.size();
                let w_phys = (560.0 * sf) as i32;
                let h_phys = (160.0 * sf) as i32;
                let x = pos.x + (size.width as i32 - w_phys) / 2;
                let y = pos.y + (size.height as i32 - h_phys) / 2;
                let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
            }
            let js = format!(
                "if (window.showOsd) window.showOsd({}, {:?});",
                if paused { "true" } else { "false" },
                label
            );
            let _ = win.eval(&js);
            #[cfg(target_os = "windows")]
            {
                if let Ok(hwnd) = win.hwnd() {
                    use windows::Win32::Foundation::HWND;
                    use windows::Win32::UI::WindowsAndMessaging::{
                        SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
                        SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE,
                    };
                    unsafe {
                        let h = HWND(hwnd.0);
                        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                        let _ = SetWindowPos(
                            h,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                        );
                    }
                } else {
                    let _ = win.show();
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = win.show();
            }
        }
    });

    let app_hide = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1050));
        if OSD_GENERATION.load(Ordering::SeqCst) == gen {
            let app_hide2 = app_hide.clone();
            let _ = app_hide.run_on_main_thread(move || {
                if OSD_GENERATION.load(Ordering::SeqCst) == gen {
                    if let Some(win) = app_hide2.get_webview_window("osd") {
                        let _ = win.hide();
                    }
                }
            });
        }
    });
}

#[derive(Serialize)]
struct UiPeer {
    hostname: String,
    os: &'static str,
    addr: String,
    logical_w: u32,
    logical_h: u32,
    physical_w: u32,
    physical_h: u32,
    display_count: usize,
    displays: Vec<p2pkm_proto::RemoteDisplayRect>,
}

#[derive(Serialize)]
struct UiStateResponse {
    hostname: String,
    os: &'static str,
    actual_port: u16,
    local_resolution: String,
    local_display_count: usize,
    local_displays: Vec<p2pkm_proto::RemoteDisplayRect>,
    focus_state: String,
    paused: bool,
    accessibility_ok: bool,
    service_status: &'static str,
    effective_mouse_scale: f64,
    config: AppConfig,
    peers: Vec<UiPeer>,
}

fn current_service_status() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        win_service::query_service_status()
    }
    #[cfg(not(target_os = "windows"))]
    {
        "unsupported"
    }
}

fn compute_local_display_snapshot(
    peer_id: PeerId,
    hostname: &str,
) -> (
    PeerDisplayNode,
    Vec<p2pkm_proto::RemoteDisplayRect>,
    i32,
    i32,
    i32,
    i32,
) {
    let displays = enumerate_displays();
    let primary = displays.iter().find(|d| d.is_primary).or(displays.first());
    let (min_x, min_y, max_x, max_y) = if displays.is_empty() {
        (0, 0, 1920, 1080)
    } else {
        (
            displays.iter().map(|d| d.x).min().unwrap_or(0),
            displays.iter().map(|d| d.y).min().unwrap_or(0),
            displays
                .iter()
                .map(|d| d.x + d.width as i32)
                .max()
                .unwrap_or(1920),
            displays
                .iter()
                .map(|d| d.y + d.height as i32)
                .max()
                .unwrap_or(1080),
        )
    };
    let phys_w = (max_x - min_x).max(1) as u32;
    let phys_h = (max_y - min_y).max(1) as u32;
    let scale = primary.map(|d| d.scale_factor).unwrap_or(1.0);
    let center_x = primary
        .map(|d| d.x + (d.width as i32) / 2)
        .unwrap_or(960);
    let center_y = primary
        .map(|d| d.y + (d.height as i32) / 2)
        .unwrap_or(540);
    let rects: Vec<p2pkm_proto::RemoteDisplayRect> = displays
        .iter()
        .map(|d| p2pkm_proto::RemoteDisplayRect {
            x: d.x,
            y: d.y,
            width: d.width,
            height: d.height,
            scale_factor_x100: (d.scale_factor * 100.0).round() as u16,
            is_primary: d.is_primary,
        })
        .collect();
    let node = PeerDisplayNode {
        peer_id,
        hostname: hostname.to_string(),
        canvas_x: 0.0,
        canvas_y: 0.0,
        logical_w: phys_w as f32 / scale,
        logical_h: phys_h as f32 / scale,
        physical_w: phys_w,
        physical_h: phys_h,
        scale_factor: scale,
        origin_x: min_x,
        origin_y: min_y,
    };
    (node, rects, min_x, min_y, center_x, center_y)
}

async fn sync_desktop_from_peers(
    cfg: &AppConfig,
    local: &PeerDisplayNode,
    node: &MeshNode,
    vd: &mut VirtualDesktop,
) {
    let mut new_nodes = vec![local.clone()];
    for (pid, hostname, _os, _addr, lw, lh, pw, ph, rects) in node.peer_display_summaries().await {
        let placement = cfg
            .peer_placements
            .get(&hostname)
            .copied()
            .unwrap_or_default();
        let entry_edge = match placement {
            PeerPlacement::Right => ScreenEdge::Left,
            PeerPlacement::Left => ScreenEdge::Right,
            PeerPlacement::Bottom => ScreenEdge::Top,
            PeerPlacement::Top => ScreenEdge::Bottom,
        };
        let (facing_w, facing_h) = facing_peer_logical_size(entry_edge, lw, lh, &rects);
        let (peer_w, peer_h) = match placement {
            // Match the facing monitor's height (kept at least as tall as local for convenient side-edge crossing)
            // so L-shaped portrait+landscape setups align 1:1 with the adjacent monitor.
            PeerPlacement::Left | PeerPlacement::Right => {
                (facing_w.max(1.0), facing_h.max(local.logical_h))
            }
            PeerPlacement::Top | PeerPlacement::Bottom => {
                (facing_w.max(local.logical_w), facing_h.max(1.0))
            }
        };
        let (cx, cy) = cfg.compute_peer_canvas_pos(local, &hostname, peer_w, peer_h);
        new_nodes.push(PeerDisplayNode {
            peer_id: pid,
            hostname,
            canvas_x: cx,
            canvas_y: cy,
            logical_w: peer_w,
            logical_h: peer_h,
            physical_w: pw.max(1),
            physical_h: ph.max(1),
            scale_factor: 1.0,
            origin_x: 0,
            origin_y: 0,
        });
    }
    vd.nodes = new_nodes;
}

#[tauri::command]
async fn get_state(state: tauri::State<'_, AppState>) -> Result<UiStateResponse, String> {
    let cfg = state.config.read().await.clone();
    let (fresh_local, fresh_rects, _, _, _, _) =
        compute_local_display_snapshot(state.node.peer_id, &state.node.hostname);
    let changed = {
        let cur = state.local_node.read().await;
        let cur_rects = state.local_rects.read().await;
        *cur != fresh_local || *cur_rects != fresh_rects
    };
    if changed {
        *state.local_node.write().await = fresh_local.clone();
        *state.local_rects.write().await = fresh_rects.clone();
        state
            .node
            .update_local_display(fresh_local.clone(), fresh_rects.clone())
            .await;
    }
    {
        let mut vd = state.desktop.write().await;
        sync_desktop_from_peers(&cfg, &fresh_local, &state.node, &mut vd).await;
    }
    let peers = state
        .node
        .peer_display_summaries()
        .await
        .into_iter()
        .map(
            |(_, hostname, os, addr, logical_w, logical_h, physical_w, physical_h, displays)| UiPeer {
                hostname,
                os: os_label(os),
                addr: addr.to_string(),
                logical_w,
                logical_h,
                physical_w,
                physical_h,
                display_count: displays.len().max(1),
                displays,
            },
        )
        .collect();
    let fstate = match state.node.focus_state().await {
        FocusState::Local => "Local".to_string(),
        FocusState::Controlling { .. } => "Controlling Remote".to_string(),
        FocusState::Controlled { .. } => "Controlled by Peer".to_string(),
    };
    let effective_mouse_scale = state.node.refresh_hook_mouse_scale().await;
    Ok(UiStateResponse {
        hostname: state.node.hostname.clone(),
        os: os_label(state.node.os),
        actual_port: state.node.local_addr().port(),
        local_resolution: format!("{}x{}", fresh_local.physical_w, fresh_local.physical_h),
        local_display_count: fresh_rects.len().max(1),
        local_displays: fresh_rects,
        focus_state: fstate,
        paused: state.node.is_paused(),
        accessibility_ok: can_suppress_outgoing(),
        service_status: current_service_status(),
        effective_mouse_scale,
        config: cfg,
        peers,
    })
}

#[cfg(target_os = "windows")]
fn apply_launch_at_login(enabled: bool, is_system_service: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const VALUE_NAME: &str = "P2P Remote";
    const HKCU_RUN: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    const HKLM_RUN: &str = r"HKLM\Software\Microsoft\Windows\CurrentVersion\Run";

    let key = if is_system_service { HKLM_RUN } else { HKCU_RUN };
    if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cmd_val = format!("\"{}\"", exe.display());
        let out = std::process::Command::new("reg.exe")
            .args(["add", key, "/v", VALUE_NAME, "/t", "REG_SZ", "/d", &cmd_val, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
    } else {
        let _ = std::process::Command::new("reg.exe")
            .args(["delete", key, "/v", VALUE_NAME, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if is_system_service {
            let _ = std::process::Command::new("reg.exe")
                .args(["delete", HKCU_RUN, "/v", VALUE_NAME, "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_launch_at_login(enabled: bool, _is_system_service: bool) -> Result<(), String> {
    let home = std::env::var("HOME").map_err(|_| "HOME not set".to_string())?;
    let agents_dir = PathBuf::from(home).join("Library").join("LaunchAgents");
    let plist_path = agents_dir.join("com.p2premote.login.plist");

    if !enabled {
        if plist_path.exists() {
            let _ = std::fs::remove_file(&plist_path);
        }
        return Ok(());
    }

    std::fs::create_dir_all(&agents_dir).map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let app_bundle = exe
        .ancestors()
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
        .map(|p| p.to_path_buf());

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    let args_xml = if let Some(bundle) = app_bundle {
        format!(
            "    <string>/usr/bin/open</string>\n    <string>{}</string>",
            xml_escape(&bundle.to_string_lossy())
        )
    } else {
        format!("    <string>{}</string>", xml_escape(&exe.to_string_lossy()))
    };

    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.p2premote.login</string>
  <key>ProgramArguments</key>
  <array>
{args_xml}
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <false/>
</dict>
</plist>
"#
    );
    std::fs::write(&plist_path, plist).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn apply_launch_at_login(_enabled: bool, _is_system_service: bool) -> Result<(), String> {
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn save_config(
    listen_port: u16,
    overshoot_px: i32,
    mouse_speed: Option<f32>,
    adaptive_mouse_speed: Option<bool>,
    keymap_mode: KeyMapMode,
    custom_keymap: Option<CustomKeyMap>,
    allow_outgoing: Option<bool>,
    launch_at_login: Option<bool>,
    pause_hotkey: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let mut cfg = state.config.write().await;
    cfg.listen_port = listen_port;
    cfg.overshoot_px = overshoot_px.clamp(10, 300);
    if let Some(ms) = mouse_speed {
        if ms.is_finite() {
            cfg.mouse_speed = ms.clamp(0.3, 4.0);
        }
    }
    if let Some(ams) = adaptive_mouse_speed {
        cfg.adaptive_mouse_speed = ams;
    }
    cfg.keymap_mode = keymap_mode;
    if let Some(ck) = custom_keymap {
        cfg.custom_keymap = ck;
    }
    if let Some(ao) = allow_outgoing {
        cfg.allow_outgoing = ao;
        state.allow_outgoing.store(ao, Ordering::Relaxed);
    }
    if let Some(lal) = launch_at_login {
        if cfg.launch_at_login != lal {
            if let Err(e) = apply_launch_at_login(lal, false) {
                error!(?e, launch_at_login = lal, "Failed to update OS launch-at-login");
            }
        }
        cfg.launch_at_login = lal;
    }
    if let Some(hk) = pause_hotkey {
        let trimmed = hk.trim().to_string();
        state.hook_ctrl.set_pause_hotkey_str(&trimmed);
        cfg.pause_hotkey = trimmed;
    }
    state
        .overshoot_limit
        .store(cfg.overshoot_px, Ordering::Relaxed);
    state.node.set_return_overshoot_px(cfg.overshoot_px);
    state
        .node
        .set_mouse_speed(cfg.mouse_speed, cfg.adaptive_mouse_speed)
        .await;
    state
        .node
        .set_key_map(cfg.keymap_mode, cfg.custom_keymap.clone())
        .await;
    cfg.save_to(&state.config_path)
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn set_placement(
    hostname: String,
    placement: PeerPlacement,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let mut cfg = state.config.write().await;
    cfg.peer_placements.insert(hostname, placement);
    let _ = cfg.save_to(&state.config_path);
    let local_r = state.local_node.read().await.clone();
    let mut vd = state.desktop.write().await;
    sync_desktop_from_peers(&cfg, &local_r, &state.node, &mut vd).await;
    Ok(())
}

#[tauri::command]
async fn add_manual_peer(addr: String, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let sock: SocketAddr = addr.parse().map_err(|e: std::net::AddrParseError| e.to_string())?;
    state.node.register_manual_addr(sock).await;
    {
        let mut cfg = state.config.write().await;
        if !cfg.manual_peers.contains(&addr) {
            cfg.manual_peers.push(addr);
            let _ = cfg.save_to(&state.config_path);
        }
    }
    let node_c = Arc::clone(&state.node);
    tokio::spawn(async move {
        let _ = node_c.connect_peer(sock).await;
    });
    Ok(())
}

#[tauri::command]
async fn trigger_panic(state: tauri::State<'_, AppState>) -> Result<(), String> {
    unpark_cursor();
    state.node.revoke_focus(1).await;
    Ok(())
}

#[tauri::command]
async fn toggle_pause(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<bool, String> {
    let next = !state.node.is_paused();
    state.node.set_paused(next);
    if next {
        unpark_cursor();
        state.node.revoke_focus(1).await;
    }
    let is_vi = {
        let mut cfg = state.config.write().await;
        if cfg.paused != next {
            cfg.paused = next;
            let _ = cfg.save_to(&state.config_path);
        }
        cfg.language == Language::Vi
    };
    let menu_opt = state.pause_menu.lock().ok().and_then(|g| g.clone());
    let tray_opt = state.tray_icon.lock().ok().and_then(|g| g.clone());
    update_tray_visuals(tray_opt.as_ref(), menu_opt.as_ref(), next, false);
    show_status_osd(&app, next, is_vi);
    std::thread::spawn(move || {
        let _ = post_local_service_pause(Some(next));
    });
    info!(paused = next, "Toggled Remote P2P pause state");
    Ok(next)
}

#[tauri::command]
fn request_accessibility() -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        Ok(p2pkm_hal::macos::request_accessibility_permission())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(true)
    }
}

#[tauri::command]
async fn install_service(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        win_service::launch_elevated_self("--install-service")?;
        // Release port 51999 & relaunch UI in 2.5s so it attaches to the newly started Service
        unpark_cursor();
        state.node.revoke_focus(1).await;
        let _ = std::fs::remove_file(pid_file_path());
        if let Ok(exe) = std::env::current_exe() {
            use std::os::windows::process::CommandExt;
            let cmd = format!(
                "Start-Sleep -Milliseconds 2500; Start-Process '{}'",
                exe.display()
            );
            let _ = std::process::Command::new("powershell")
                .args(["-WindowStyle", "Hidden", "-Command", &cmd])
                .creation_flags(0x0800_0000)
                .spawn();
        }
        app.exit(0);
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, state);
        Err("Windows Service is only available on Windows".into())
    }
}

#[tauri::command]
fn uninstall_service() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        win_service::launch_elevated_self("--uninstall-service")
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Windows Service is only available on Windows".into())
    }
}

#[tauri::command]
async fn refresh_peers(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.node.refresh_peers().await;
    let cfg = state.config.read().await.clone();
    let local_r = state.local_node.read().await.clone();
    let mut vd = state.desktop.write().await;
    sync_desktop_from_peers(&cfg, &local_r, &state.node, &mut vd).await;
    Ok(())
}

#[tauri::command]
async fn set_language(
    language: Language,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let mut cfg = state.config.write().await;
    cfg.language = language;
    cfg.save_to(&state.config_path)
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
async fn exit_app(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<(), String> {
    unpark_cursor();
    state.node.revoke_focus(1).await;
    let _ = std::fs::remove_file(pid_file_path());
    app.exit(0);
    Ok(())
}

fn pid_file_path() -> PathBuf {
    std::env::temp_dir().join("p2premote-ui.pid")
}

/// Returns `true` if this process should continue starting, or `false` if an existing healthy
/// instance is already running (after signaling it to show its window).
fn ensure_single_instance() -> bool {
    use std::io::Write;
    let addr: SocketAddr = "127.0.0.1:51997".parse().unwrap();
    if let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(30)) {
        let _ = stream.write_all(b"SHOW");
        return false; // Existing healthy instance is running
    }

    // Existing control port didn't answer -> if a stale/hung PID exists, force-kill it
    let pid_path = pid_file_path();
    if let Ok(pid_str) = std::fs::read_to_string(&pid_path) {
        if let Ok(old_pid) = pid_str.trim().parse::<u32>() {
            if old_pid != std::process::id() {
                #[cfg(target_os = "windows")]
                let killed = {
                    use std::os::windows::process::CommandExt;
                    std::process::Command::new("taskkill")
                        .args(["/F", "/PID", &old_pid.to_string()])
                        .creation_flags(0x0800_0000)
                        .output()
                        .map(|o| o.status.success())
                        .unwrap_or(false)
                };
                #[cfg(not(target_os = "windows"))]
                let killed = std::process::Command::new("kill")
                    .args(["-9", &old_pid.to_string()])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
                if killed {
                    std::thread::sleep(Duration::from_millis(120));
                }
            }
        }
    }
    let _ = std::fs::write(&pid_path, std::process::id().to_string());
    true
}

fn build_tray_icon(paused: bool) -> Image<'static> {
    let (w, h, mut rgba) = match Image::from_bytes(include_bytes!("../icons/32x32.png")) {
        Ok(img) => (img.width(), img.height(), img.rgba().to_vec()),
        Err(_) => {
            // Fallback 32x32 cyan-blue rounded square icon in RGBA
            let mut buf = Vec::with_capacity(32 * 32 * 4);
            for y in 0..32 {
                for x in 0..32 {
                    let border = x <= 1 || x >= 30 || y <= 1 || y >= 30;
                    if border {
                        buf.extend_from_slice(&[15, 23, 42, 255]);
                    } else {
                        buf.extend_from_slice(&[56, 189, 248, 255]);
                    }
                }
            }
            (32u32, 32u32, buf)
        }
    };

    let wf = w as f32;
    let hf = h as f32;

    if paused {
        // Desaturate and dim base icon so disabled/paused state is immediately obvious
        for px in rgba.chunks_exact_mut(4) {
            let luma = 0.299 * (px[0] as f32) + 0.587 * (px[1] as f32) + 0.114 * (px[2] as f32);
            let dimmed = (luma * 0.62).clamp(0.0, 255.0) as u8;
            px[0] = dimmed;
            px[1] = dimmed;
            px[2] = dimmed;
            px[3] = ((px[3] as f32) * 0.80).clamp(0.0, 255.0) as u8;
        }

        // Draw prominent amber circular badge with white "||" pause bars in bottom-right
        let cx = wf - (wf * 0.27);
        let cy = hf - (hf * 0.27);
        let outer_r = wf * 0.26;
        let inner_r = wf * 0.215;
        let bar_half_h = hf * 0.115;
        let bar_inner_x = wf * 0.03;
        let bar_outer_x = wf * 0.105;

        for y in 0..h {
            for x in 0..w {
                let dx = (x as f32 + 0.5) - cx;
                let dy = (y as f32 + 0.5) - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let idx = ((y * w + x) * 4) as usize;
                if dist <= inner_r {
                    let in_left_bar =
                        dx >= -bar_outer_x && dx <= -bar_inner_x && dy.abs() <= bar_half_h;
                    let in_right_bar =
                        dx >= bar_inner_x && dx <= bar_outer_x && dy.abs() <= bar_half_h;
                    if in_left_bar || in_right_bar {
                        rgba[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
                    } else {
                        rgba[idx..idx + 4].copy_from_slice(&[245, 158, 11, 255]);
                    }
                } else if dist <= outer_r {
                    rgba[idx..idx + 4].copy_from_slice(&[15, 23, 42, 255]);
                }
            }
        }
    } else {
        // Draw crisp emerald-green active indicator dot in bottom-right
        let cx = wf - (wf * 0.21);
        let cy = hf - (hf * 0.21);
        let outer_r = wf * 0.19;
        let inner_r = wf * 0.145;

        for y in 0..h {
            for x in 0..w {
                let dx = (x as f32 + 0.5) - cx;
                let dy = (y as f32 + 0.5) - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let idx = ((y * w + x) * 4) as usize;
                if dist <= inner_r {
                    rgba[idx..idx + 4].copy_from_slice(&[34, 197, 94, 255]);
                } else if dist <= outer_r {
                    rgba[idx..idx + 4].copy_from_slice(&[15, 23, 42, 255]);
                }
            }
        }
    }

    Image::new_owned(rgba, w, h)
}

fn tray_pause_menu_label(paused: bool) -> &'static str {
    if paused {
        "▶ Resume P2P Remote (Paused)"
    } else {
        "⏸ Pause P2P Remote"
    }
}

fn tray_tooltip_text(paused: bool, service_mode: bool) -> &'static str {
    match (paused, service_mode) {
        (true, true) => "P2P Remote — Paused (Service)",
        (false, true) => "P2P Remote — Active (Service)",
        (true, false) => "P2P Remote — Paused",
        (false, false) => "P2P Remote — Active",
    }
}

fn update_tray_visuals(
    tray: Option<&TrayIcon<tauri::Wry>>,
    pause_item: Option<&MenuItem<tauri::Wry>>,
    paused: bool,
    service_mode: bool,
) {
    if let Some(t) = tray {
        let _ = t.set_icon(Some(build_tray_icon(paused)));
        let _ = t.set_tooltip(Some(tray_tooltip_text(paused, service_mode)));
    }
    if let Some(item) = pause_item {
        let _ = item.set_text(tray_pause_menu_label(paused));
    }
}

struct TeeWriter {
    file: Option<Arc<std::sync::Mutex<std::fs::File>>>,
}

impl std::io::Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        if let Some(f) = &self.file {
            if let Ok(mut g) = f.lock() {
                let _ = g.write_all(buf);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        if let Some(f) = &self.file {
            if let Ok(mut g) = f.lock() {
                let _ = g.flush();
            }
        }
        Ok(())
    }
}

fn init_logging(config_path: &std::path::Path) -> PathBuf {
    let log_path = config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("p2premote.log");
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Cap log file at 2 MB on startup so it never grows unboundedly
    if let Ok(meta) = std::fs::metadata(&log_path) {
        if meta.len() > 2 * 1024 * 1024 {
            let _ = std::fs::write(&log_path, b"");
        }
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok()
        .map(|f| Arc::new(std::sync::Mutex::new(f)));

    let make_writer = move || TeeWriter { file: file.clone() };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,mdns_sd=off".into()),
        )
        .with_ansi(false)
        .with_writer(make_writer)
        .init();
    log_path
}

fn local_service_http(method: &str, path: &str, body: Option<&str>) -> Option<String> {
    use std::io::{Read, Write};
    let addr: SocketAddr = "127.0.0.1:51998".parse().unwrap();
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let body_bytes = body.unwrap_or("").as_bytes();
    let req = if body.is_some() {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:51998\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body_bytes.len()
        )
    } else {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:51998\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    };
    stream.write_all(req.as_bytes()).ok()?;
    if !body_bytes.is_empty() {
        stream.write_all(body_bytes).ok()?;
    }
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);

    let mut resp = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    while resp.len() < 64 * 1024 {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => resp.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&resp);
    let (_, resp_body) = text.split_once("\r\n\r\n")?;
    Some(resp_body.to_string())
}

fn post_local_service_api(path: &str) {
    let _ = local_service_http("POST", path, None);
}

fn post_local_service_pause(explicit: Option<bool>) -> Option<bool> {
    let payload = explicit.map(|p| format!(r#"{{"paused":{p}}}"#));
    let body = local_service_http("POST", "/api/pause", payload.as_deref())?;
    let val: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    val.get("paused").and_then(|v| v.as_bool())
}

fn query_local_service_status() -> Option<(bool, bool)> {
    let body = local_service_http("GET", "/api/state", None)?;
    let val: serde_json::Value = serde_json::from_str(body.trim()).ok()?;
    let paused = val.get("paused").and_then(|v| v.as_bool())?;
    let is_vi = val
        .get("config")
        .and_then(|c| c.get("language"))
        .and_then(|l| l.as_str())
        .map(|s| s.eq_ignore_ascii_case("vi"))
        .unwrap_or(true);
    Some((paused, is_vi))
}

fn query_local_service_paused() -> Option<bool> {
    query_local_service_status().map(|(p, _)| p)
}

fn is_service_daemon_running() -> bool {
    let addr: SocketAddr = "127.0.0.1:51998".parse().unwrap();
    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(30)).is_ok()
}

/// Thin-client UI mode: attaches the native P2P Remote window & System Tray directly to the
/// running `P2PRemoteService` daemon (`http://127.0.0.1:51998`) without duplicating QUIC/hooks.
fn run_service_client_ui(context: tauri::Context<tauri::Wry>) {
    info!("Detected P2PRemoteService on 127.0.0.1:51998 -> launching P2P Remote in Service-Client UI mode");
    tauri::Builder::default()
        .setup(|app| {
            if let Some(win) = app.get_webview_window("main") {
                if let Ok(url) = "http://127.0.0.1:51998".parse() {
                    let _ = win.navigate(url);
                }
                let _ = win.show();
                let _ = win.set_focus();
            }

            let initial_paused = query_local_service_paused().unwrap_or(false);
            let service_paused = Arc::new(AtomicBool::new(initial_paused));

            init_osd_window(app.handle());
            let app_handle = app.handle().clone();
            #[cfg(target_os = "windows")]
            {
                let clip_paused = Arc::clone(&service_paused);
                std::thread::Builder::new()
                    .name("p2premote-user-clipboard".into())
                    .spawn(move || {
                        fn post_to_daemon(path: &str, content_type: &str, body: &[u8]) {
                            use std::io::Write;
                            let Ok(mut stream) = std::net::TcpStream::connect_timeout(
                                &"127.0.0.1:51998".parse().unwrap(),
                                Duration::from_millis(500),
                            ) else {
                                return;
                            };
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                            let header = format!(
                                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:51998\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(body);
                        }

                        if let Err(e) =
                            p2pkm_hal::windows::WinClipboardProvider::run_listener(move |item| {
                                if clip_paused.load(Ordering::Relaxed) {
                                    return;
                                }
                                match item {
                                    ClipboardContent::Text(txt) => {
                                        post_to_daemon(
                                            "/api/clipboard/text",
                                            "text/plain; charset=utf-8",
                                            txt.as_bytes(),
                                        );
                                    }
                                    ClipboardContent::Files(paths) => {
                                        let list: Vec<String> = paths
                                            .iter()
                                            .map(|p| p.to_string_lossy().into_owned())
                                            .collect();
                                        if let Ok(json) = serde_json::to_vec(&list) {
                                            post_to_daemon(
                                                "/api/clipboard/files",
                                                "application/json",
                                                &json,
                                            );
                                        }
                                    }
                                }
                            })
                        {
                            error!(?e, "User-session WinClipboardProvider listener failed");
                        }
                    })
                    .ok();
            }

            std::thread::Builder::new()
                .name("p2premote-single-instance".into())
                .spawn(move || {
                    use std::io::Read;
                    if let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:51997") {
                        for mut stream in listener.incoming().flatten() {
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(80)));
                            let mut buf = [0u8; 16];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            drop(stream);
                            if n >= 4 && &buf[..4] == b"EXIT" {
                                let _ = std::fs::remove_file(pid_file_path());
                                app_handle.exit(0);
                                break;
                            }
                            if let Some(win) = app_handle.get_webview_window("main") {
                                let _ = win.show();
                                let _ = win.unminimize();
                                let _ = win.set_focus();
                            }
                        }
                    }
                })
                .ok();

            let show = MenuItem::with_id(app, "show", "Show Control Center", true, None::<&str>)?;
            let pause = MenuItem::with_id(
                app,
                "pause",
                tray_pause_menu_label(initial_paused),
                true,
                None::<&str>,
            )?;
            let panic = MenuItem::with_id(app, "panic", "Panic Reset (Local)", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Close UI (Keep Service)", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &pause, &panic, &quit])?;

            let tray_slot: Arc<std::sync::Mutex<Option<TrayIcon<tauri::Wry>>>> =
                Arc::new(std::sync::Mutex::new(None));
            let tray_ev = Arc::clone(&tray_slot);
            let pause_ev = pause.clone();
            let paused_ev = Arc::clone(&service_paused);

            let tray = TrayIconBuilder::new()
                .icon(build_tray_icon(initial_paused))
                .tooltip(tray_tooltip_text(initial_paused, true))
                .menu(&menu)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                    "pause" => {
                        let t_slot = Arc::clone(&tray_ev);
                        let p_item = pause_ev.clone();
                        let p_flag = Arc::clone(&paused_ev);
                        let app_osd = app.clone();
                        std::thread::spawn(move || {
                            if let Some(next) = post_local_service_pause(None) {
                                p_flag.store(next, Ordering::Relaxed);
                                let t = t_slot.lock().ok().and_then(|g| g.clone());
                                update_tray_visuals(t.as_ref(), Some(&p_item), next, true);
                                let is_vi = query_local_service_status()
                                    .map(|(_, vi)| vi)
                                    .unwrap_or(true);
                                show_status_osd(&app_osd, next, is_vi);
                                info!(paused = next, "Toggled P2P Remote Service pause state from tray");
                            }
                        });
                    }
                    "panic" => {
                        std::thread::spawn(|| post_local_service_api("/api/panic"));
                    }
                    "quit" => {
                        let _ = std::fs::remove_file(pid_file_path());
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;

            if let Ok(mut g) = tray_slot.lock() {
                *g = Some(tray);
            }

            // Keep tray icon/tooltip/menu synchronized and show OSD when pause is toggled from Web UI or Hotkey
            let tray_sync = Arc::clone(&tray_slot);
            let pause_sync = pause.clone();
            let paused_sync = Arc::clone(&service_paused);
            let app_osd_sync = app.handle().clone();
            std::thread::Builder::new()
                .name("p2premote-tray-sync".into())
                .spawn(move || loop {
                    std::thread::sleep(Duration::from_millis(200));
                    if let Some((remote_paused, is_vi)) = query_local_service_status() {
                        let prev = paused_sync.swap(remote_paused, Ordering::Relaxed);
                        if prev != remote_paused {
                            let t = tray_sync.lock().ok().and_then(|g| g.clone());
                            update_tray_visuals(t.as_ref(), Some(&pause_sync), remote_paused, true);
                            show_status_osd(&app_osd_sync, remote_paused, is_vi);
                        }
                    }
                })
                .ok();
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .run(context)
        .expect("error while running tauri service-client UI");
}

#[cfg(target_os = "windows")]
fn run_embedded_daemon() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[derive(Deserialize)]
    struct ConfigUpdateReq {
        listen_port: u16,
        overshoot_px: i32,
        mouse_speed: Option<f32>,
        adaptive_mouse_speed: Option<bool>,
        keymap_mode: KeyMapMode,
        custom_keymap: Option<CustomKeyMap>,
        allow_outgoing: Option<bool>,
        launch_at_login: Option<bool>,
        pause_hotkey: Option<String>,
    }
    #[derive(Deserialize)]
    struct PlacementReq {
        hostname: String,
        placement: PeerPlacement,
    }
    #[derive(Deserialize)]
    struct AddPeerReq {
        addr: String,
    }
    #[derive(Deserialize)]
    struct LanguageReq {
        language: Language,
    }
    #[derive(Deserialize)]
    struct PauseReq {
        paused: bool,
    }

    const EMBEDDED_HTML: &str = include_str!("../../dist/index.html");

    let config_path = AppConfig::default_path();
    let _ = init_logging(&config_path);
    info!(?config_path, "Starting P2P Remote embedded --daemon (SYSTEM + TokenUIAccess)");

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let cfg = AppConfig::load_from(&config_path);
    if !config_path.exists() {
        let _ = cfg.save_to(&config_path);
    }
    let peer_id: PeerId = *Uuid::new_v4().as_bytes();
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "p2premote-node".into());

    let (local_node_init, local_rects_init, mut min_x, mut min_y, mut center_x, mut center_y) =
        compute_local_display_snapshot(peer_id, &hostname);
    let desktop = Arc::new(RwLock::new(VirtualDesktop::new(vec![local_node_init.clone()])));
    let local_node = Arc::new(RwLock::new(local_node_init.clone()));
    let local_rects = Arc::new(RwLock::new(local_rects_init.clone()));
    let hook_ctrl = HookControl::new();
    let injector = create_injector();
    let clipboard = create_clipboard();
    let overshoot_limit = Arc::new(AtomicI32::new(cfg.overshoot_px));
    let allow_outgoing = Arc::new(AtomicBool::new(cfg.allow_outgoing));
    let config_state = Arc::new(RwLock::new(cfg.clone()));

    let bind_addr: SocketAddr = format!("0.0.0.0:{}", cfg.listen_port).parse().unwrap();
    let node = match rt.block_on(MeshNode::bind_with_options(
        bind_addr,
        peer_id,
        platform_os(),
        hostname.clone(),
        local_node_init.clone(),
        cfg.keymap_mode,
        hook_ctrl.clone(),
        injector.clone(),
        clipboard.clone(),
    )) {
        Ok(n) => n,
        Err(e) => {
            error!(?e, "Port busy, falling back to ephemeral port");
            let fallback: SocketAddr = "0.0.0.0:0".parse().unwrap();
            rt.block_on(MeshNode::bind_with_options(
                fallback,
                peer_id,
                platform_os(),
                hostname.clone(),
                local_node_init.clone(),
                cfg.keymap_mode,
                hook_ctrl.clone(),
                injector,
                clipboard,
            ))
            .expect("Failed to bind QUIC MeshNode")
        }
    };
    node.set_return_overshoot_px(cfg.overshoot_px);
    node.set_paused(cfg.paused);
    rt.block_on(node.set_mouse_speed(cfg.mouse_speed, cfg.adaptive_mouse_speed));
    hook_ctrl.set_pause_hotkey_str(&cfg.pause_hotkey);
    rt.block_on(node.set_key_map(cfg.keymap_mode, cfg.custom_keymap.clone()));
    rt.block_on(node.update_local_display(local_node_init, local_rects_init));

    let port = node.local_addr().port();

    rt.block_on(async move {
        // 1. Embedded HTTP Control Center API on 127.0.0.1:51998
        let http_node = Arc::clone(&node);
        let http_desktop = Arc::clone(&desktop);
        let http_local = Arc::clone(&local_node);
        let http_rects = Arc::clone(&local_rects);
        let http_cfg = Arc::clone(&config_state);
        let http_cfg_path = config_path.clone();
        let http_overshoot = Arc::clone(&overshoot_limit);
        let http_allow_out = Arc::clone(&allow_outgoing);
        let http_hook = Arc::clone(&hook_ctrl);

        tokio::spawn(async move {
            let Ok(listener) = TcpListener::bind("127.0.0.1:51998").await else {
                error!("Failed to bind daemon HTTP API on 127.0.0.1:51998");
                return;
            };
            info!("Embedded daemon HTTP API listening on http://127.0.0.1:51998");
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    continue;
                };
                let n = Arc::clone(&http_node);
                let d = Arc::clone(&http_desktop);
                let l = Arc::clone(&http_local);
                let r = Arc::clone(&http_rects);
                let c = Arc::clone(&http_cfg);
                let cp = http_cfg_path.clone();
                let ov = Arc::clone(&http_overshoot);
                let ao = Arc::clone(&http_allow_out);
                let hk = Arc::clone(&http_hook);

                tokio::spawn(async move {
                    let mut req_buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 8192];
                    let mut header_end = None;
                    let mut content_length: usize = 0;
                    let max_body = p2pkm_proto::MAX_CLIPBOARD_TEXT_BYTES + 64 * 1024;
                    loop {
                        let Ok(nread) = stream.read(&mut tmp).await else { return };
                        if nread == 0 {
                            break;
                        }
                        req_buf.extend_from_slice(&tmp[..nread]);
                        if header_end.is_none() {
                            if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let hdr_str = String::from_utf8_lossy(&req_buf[..pos]);
                                for line in hdr_str.lines() {
                                    if let Some((k, v)) = line.split_once(':') {
                                        if k.trim().eq_ignore_ascii_case("content-length") {
                                            content_length =
                                                v.trim().parse::<usize>().unwrap_or(0).min(max_body);
                                        }
                                    }
                                }
                            } else if req_buf.len() > 16 * 1024 {
                                return;
                            }
                        }
                        if let Some(hend) = header_end {
                            if req_buf.len() >= hend + content_length {
                                break;
                            }
                        }
                    }
                    let Some(hend) = header_end else { return };
                    let hdr_str = String::from_utf8_lossy(&req_buf[..hend - 4]);
                    let first = hdr_str.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    let body_bytes = &req_buf[hend..(hend + content_length).min(req_buf.len())];
                    let raw_body = String::from_utf8_lossy(body_bytes);
                    let body = raw_body.trim();

                    let (status, ctype, resp_body) = match (method, path) {
                        ("GET", "/") | ("GET", "/index.html") => {
                            ("200 OK", "text/html; charset=utf-8", EMBEDDED_HTML.to_string())
                        }
                        ("GET", "/api/state") => {
                            let cfg_r = c.read().await.clone();
                            let loc_r = l.read().await.clone();
                            let rects_r = r.read().await.clone();
                            {
                                let mut vd = d.write().await;
                                sync_desktop_from_peers(&cfg_r, &loc_r, &n, &mut vd).await;
                            }
                            let peers = n
                                .peer_display_summaries()
                                .await
                                .into_iter()
                                .map(|(_, hostname, os, addr, lw, lh, pw, ph, displays)| UiPeer {
                                    hostname,
                                    os: os_label(os),
                                    addr: addr.to_string(),
                                    logical_w: lw,
                                    logical_h: lh,
                                    physical_w: pw,
                                    physical_h: ph,
                                    display_count: displays.len().max(1),
                                    displays,
                                })
                                .collect();
                            let fstate = match n.focus_state().await {
                                FocusState::Local => "Local".to_string(),
                                FocusState::Controlling { .. } => "Controlling Remote".to_string(),
                                FocusState::Controlled { .. } => "Controlled by Peer".to_string(),
                            };
                            let effective_mouse_scale = n.refresh_hook_mouse_scale().await;
                            let resp = UiStateResponse {
                                hostname: n.hostname.clone(),
                                os: os_label(n.os),
                                actual_port: n.local_addr().port(),
                                local_resolution: format!("{}x{}", loc_r.physical_w, loc_r.physical_h),
                                local_display_count: rects_r.len().max(1),
                                local_displays: rects_r,
                                focus_state: fstate,
                                paused: n.is_paused(),
                                accessibility_ok: true,
                                service_status: "running",
                                effective_mouse_scale,
                                config: cfg_r,
                                peers,
                            };
                            (
                                "200 OK",
                                "application/json",
                                serde_json::to_string(&resp).unwrap_or_else(|_| "{}".into()),
                            )
                        }
                        ("POST", "/api/config") => {
                            if let Ok(upd) = serde_json::from_str::<ConfigUpdateReq>(body) {
                                let mut cfg_w = c.write().await;
                                cfg_w.listen_port = upd.listen_port;
                                cfg_w.overshoot_px = upd.overshoot_px.clamp(10, 300);
                                if let Some(ms) = upd.mouse_speed {
                                    if ms.is_finite() {
                                        cfg_w.mouse_speed = ms.clamp(0.3, 4.0);
                                    }
                                }
                                if let Some(ams) = upd.adaptive_mouse_speed {
                                    cfg_w.adaptive_mouse_speed = ams;
                                }
                                cfg_w.keymap_mode = upd.keymap_mode;
                                if let Some(ck) = upd.custom_keymap {
                                    cfg_w.custom_keymap = ck;
                                }
                                if let Some(a) = upd.allow_outgoing {
                                    cfg_w.allow_outgoing = a;
                                    ao.store(a, Ordering::Relaxed);
                                }
                                if let Some(lal) = upd.launch_at_login {
                                    if cfg_w.launch_at_login != lal {
                                        if let Err(e) = apply_launch_at_login(lal, true) {
                                            error!(
                                                ?e,
                                                launch_at_login = lal,
                                                "Failed to update OS launch-at-login from service"
                                            );
                                        }
                                    }
                                    cfg_w.launch_at_login = lal;
                                }
                                if let Some(hks) = upd.pause_hotkey {
                                    let trimmed = hks.trim().to_string();
                                    hk.set_pause_hotkey_str(&trimmed);
                                    cfg_w.pause_hotkey = trimmed;
                                }
                                ov.store(cfg_w.overshoot_px, Ordering::Relaxed);
                                n.set_return_overshoot_px(cfg_w.overshoot_px);
                                n.set_mouse_speed(cfg_w.mouse_speed, cfg_w.adaptive_mouse_speed)
                                    .await;
                                n.set_key_map(cfg_w.keymap_mode, cfg_w.custom_keymap.clone()).await;
                                let _ = cfg_w.save_to(&cp);
                            }
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        ("POST", "/api/placement") => {
                            if let Ok(req) = serde_json::from_str::<PlacementReq>(body) {
                                let mut cfg_w = c.write().await;
                                cfg_w.peer_placements.insert(req.hostname, req.placement);
                                let _ = cfg_w.save_to(&cp);
                                let loc_r = l.read().await.clone();
                                let mut vd = d.write().await;
                                sync_desktop_from_peers(&cfg_w, &loc_r, &n, &mut vd).await;
                            }
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        ("POST", "/api/peers/add") => {
                            if let Ok(req) = serde_json::from_str::<AddPeerReq>(body) {
                                if let Ok(sock) = req.addr.parse::<SocketAddr>() {
                                    n.register_manual_addr(sock).await;
                                    let mut cfg_w = c.write().await;
                                    if !cfg_w.manual_peers.contains(&req.addr) {
                                        cfg_w.manual_peers.push(req.addr);
                                        let _ = cfg_w.save_to(&cp);
                                    }
                                    let nc = Arc::clone(&n);
                                    tokio::spawn(async move {
                                        let _ = nc.connect_peer(sock).await;
                                    });
                                }
                            }
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        ("POST", "/api/peers/refresh") => {
                            n.refresh_peers().await;
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        ("POST", "/api/panic") => {
                            unpark_cursor();
                            n.revoke_focus(1).await;
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        ("POST", "/api/pause") => {
                            let next = serde_json::from_str::<PauseReq>(body)
                                .map(|r| r.paused)
                                .unwrap_or_else(|_| !n.is_paused());
                            n.set_paused(next);
                            if next {
                                unpark_cursor();
                                n.revoke_focus(1).await;
                            }
                            {
                                let mut cfg_w = c.write().await;
                                if cfg_w.paused != next {
                                    cfg_w.paused = next;
                                    let _ = cfg_w.save_to(&cp);
                                }
                            }
                            info!(paused = next, "Updated P2P Remote service daemon pause state");
                            ("200 OK", "application/json", format!(r#"{{"paused":{next}}}"#))
                        }
                        ("POST", "/api/language") => {
                            if let Ok(req) = serde_json::from_str::<LanguageReq>(body) {
                                let mut cfg_w = c.write().await;
                                cfg_w.language = req.language;
                                let _ = cfg_w.save_to(&cp);
                            }
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        ("POST", "/api/service/uninstall") => {
                            std::thread::spawn(|| {
                                std::thread::sleep(Duration::from_millis(200));
                                win_service::uninstall_service();
                            });
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        ("POST", "/api/clipboard/text") => {
                            let txt = raw_body.into_owned();
                            let node_c = Arc::clone(&n);
                            tokio::spawn(async move {
                                node_c.broadcast_clipboard_text(&txt).await;
                            });
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        ("POST", "/api/clipboard/files") => {
                            if let Ok(raw_paths) = serde_json::from_str::<Vec<String>>(body) {
                                let paths: Vec<std::path::PathBuf> =
                                    raw_paths.into_iter().map(std::path::PathBuf::from).collect();
                                let node_c = Arc::clone(&n);
                                tokio::spawn(async move {
                                    node_c.broadcast_copied_paths(&paths).await;
                                });
                                ("200 OK", "application/json", r#"{"ok":true}"#.into())
                            } else {
                                ("400 Bad Request", "application/json", r#"{"ok":false}"#.into())
                            }
                        }
                        ("POST", "/api/exit") => {
                            std::thread::spawn(|| {
                                use std::io::Write;
                                if let Ok(mut s) = std::net::TcpStream::connect_timeout(
                                    &"127.0.0.1:51997".parse().unwrap(),
                                    Duration::from_millis(200),
                                ) {
                                    let _ = s.write_all(b"EXIT");
                                }
                            });
                            ("200 OK", "application/json", r#"{"ok":true}"#.into())
                        }
                        _ => ("404 Not Found", "text/plain", "Not Found".into()),
                    };

                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(resp_body.as_bytes()).await;
                });
            }
        });

        // 2. mDNS + Manual peers
        let (_mdns, mut rx_peers) =
            MdnsDiscovery::start(peer_id, &hostname, platform_os(), port)
                .expect("Failed to start mDNS discovery");
        for raw in &cfg.manual_peers {
            if let Ok(addr) = raw.parse::<SocketAddr>() {
                node.register_manual_addr(addr).await;
                let nm = Arc::clone(&node);
                let dm = Arc::clone(&desktop);
                let cm = Arc::clone(&config_state);
                let lm = Arc::clone(&local_node);
                tokio::spawn(async move {
                    if nm.connect_peer(addr).await.is_ok() {
                        let cr = cm.read().await;
                        let lr = lm.read().await.clone();
                        let mut vd = dm.write().await;
                        sync_desktop_from_peers(&cr, &lr, &nm, &mut vd).await;
                    }
                });
            }
        }
        let nc = Arc::clone(&node);
        let dc = Arc::clone(&desktop);
        let cc = Arc::clone(&config_state);
        let lc = Arc::clone(&local_node);
        tokio::spawn(async move {
            while let Some(peer) = rx_peers.recv().await {
                nc.register_peer_addr(peer.peer_id, peer.addr).await;
                if nc.is_peer_connected_at(&peer.peer_id, peer.addr).await {
                    continue;
                }
                if nc.connect_peer(peer.addr).await.is_err() {
                    continue;
                }
                let cr = cc.read().await;
                let lr = lc.read().await.clone();
                let mut vd = dc.write().await;
                sync_desktop_from_peers(&cr, &lr, &nc, &mut vd).await;
            }
        });

        // 3. Clipboard listener note:
        // In Windows Service mode (LocalSystem), Windows Clipboard User-SID Isolation blocks
        // LocalSystem from reading Explorer/user clipboard formats (CF_HDROP / CF_UNICODETEXT).
        // Outgoing clipboard watching runs in the normal-user Service-Client UI and forwards
        // text/files via POST /api/clipboard/text and /api/clipboard/files, while this daemon
        // writes incoming remote clipboard payloads into the OS clipboard via WinClipboardProvider.

        // 4. OS hook loop
        let input_notify = Arc::new(tokio::sync::Notify::new());
        {
            let n = Arc::clone(&input_notify);
            hook_ctrl.set_waker(move || n.notify_one());
        }
        let (prod, mut cons) = RingBuffer::<RawInputEvent>::new(4096);
        let h_thread = Arc::clone(&hook_ctrl);
        std::thread::Builder::new()
            .name("p2premote-os-hook".into())
            .spawn(move || {
                if let Err(e) = p2pkm_hal::windows::run_hook_loop(h_thread, prod) {
                    error!(?e, "Win32 hook loop failed");
                }
            })
            .expect("Failed to spawn OS hook thread");

        // Sub-millisecond burst guard (750us ≈ 1333Hz cap): 125Hz BLE, 240Hz Trackpad, 500Hz & 1000Hz
        // mice transmit with 0.00ms artificial delay, while 4kHz/8kHz esports bursts coalesce cleanly.
        const MIN_MOVE_SEND_GAP: Duration = Duration::from_micros(750);
        let mut was_suppressed = false;
        let mut last_focus_req = std::time::Instant::now() - Duration::from_secs(1);
        let mut last_display_poll = std::time::Instant::now();
        let mut last_desync_check = std::time::Instant::now();
        let mut last_move_sent = std::time::Instant::now() - MIN_MOVE_SEND_GAP;
        let mut outgoing_overshoot: i32 = 0;
        let mut pending_move: Option<(i32, i32)> = None;
        let mut pending_scroll: Option<(i32, i32)> = None;

        loop {
            let wait_dur = if pending_move.is_some() {
                MIN_MOVE_SEND_GAP.saturating_sub(last_move_sent.elapsed())
            } else {
                Duration::from_millis(16)
            };
            if !wait_dur.is_zero() {
                let _ = tokio::time::timeout(wait_dur, input_notify.notified()).await;
            }
            if last_desync_check.elapsed() >= Duration::from_millis(250) {
                last_desync_check = std::time::Instant::now();
                if hook_ctrl.is_suppressed()
                    && !matches!(node.focus_state().await, FocusState::Controlling { .. })
                {
                    hook_ctrl.set_suppressed(false);
                    unpark_cursor();
                }
            }
            if !was_suppressed && last_display_poll.elapsed() >= Duration::from_secs(1) {
                last_display_poll = std::time::Instant::now();
                let (fresh_node, fresh_rects, new_min_x, new_min_y, new_cx, new_cy) =
                    compute_local_display_snapshot(peer_id, &hostname);
                min_x = new_min_x;
                min_y = new_min_y;
                center_x = new_cx;
                center_y = new_cy;
                let changed = {
                    let cur = local_node.read().await;
                    let cur_r = local_rects.read().await;
                    *cur != fresh_node || *cur_r != fresh_rects
                };
                if changed {
                    *local_node.write().await = fresh_node.clone();
                    *local_rects.write().await = fresh_rects.clone();
                    node.update_local_display(fresh_node.clone(), fresh_rects)
                        .await;
                }
                let cr = config_state.read().await;
                let mut vd = desktop.write().await;
                sync_desktop_from_peers(&cr, &fresh_node, &node, &mut vd).await;
            }

            let is_suppressed = hook_ctrl.is_suppressed();
            if is_suppressed && !was_suppressed {
                outgoing_overshoot = 0;
                pending_move = None;
                pending_scroll = None;
                park_cursor(center_x, center_y);
            } else if !is_suppressed && was_suppressed {
                outgoing_overshoot = 0;
                pending_move = None;
                pending_scroll = None;
                unpark_cursor();
            }
            was_suppressed = is_suppressed;

            while let Ok(ev) = cons.pop() {
                match ev {
                    RawInputEvent::MouseMove { dx, dy, .. } if is_suppressed => {
                        let (px, py) = pending_move.unwrap_or((0, 0));
                        pending_move = Some((px.saturating_add(dx), py.saturating_add(dy)));
                    }
                    RawInputEvent::MouseScroll { dx, dy } if is_suppressed => {
                        let (px, py) = pending_scroll.unwrap_or((0, 0));
                        pending_scroll = Some((px.saturating_add(dx), py.saturating_add(dy)));
                    }
                    RawInputEvent::PanicHotkey => {
                        pending_move = None;
                        pending_scroll = None;
                        outgoing_overshoot = 0;
                        unpark_cursor();
                        node.revoke_focus(1).await;
                    }
                    RawInputEvent::PauseHotkey => {
                        let next = !node.is_paused();
                        node.set_paused(next);
                        if next {
                            pending_move = None;
                            pending_scroll = None;
                            outgoing_overshoot = 0;
                            unpark_cursor();
                            node.revoke_focus(1).await;
                        }
                        {
                            let mut cfg_w = config_state.write().await;
                            if cfg_w.paused != next {
                                cfg_w.paused = next;
                                let _ = cfg_w.save_to(&config_path);
                            }
                        }
                        info!(paused = next, "Toggled P2P Remote service daemon pause via hotkey");
                    }
                    RawInputEvent::MouseButton { pressed: true, .. } if !is_suppressed => {
                        node.preempt_if_controlled().await;
                    }
                    RawInputEvent::Key { pressed: true, .. } if !is_suppressed => {
                        node.preempt_if_controlled().await;
                    }
                    RawInputEvent::MouseMove { dx, dy, abs_x, abs_y } if !is_suppressed => {
                        if dx.abs() + dy.abs() >= 20 {
                            node.preempt_if_controlled().await;
                        }
                        if node.is_paused() {
                            outgoing_overshoot = 0;
                        } else if allow_outgoing.load(Ordering::Relaxed)
                            && last_focus_req.elapsed() >= Duration::from_millis(200)
                        {
                            let crossing = desktop.read().await.detect_edge_crossing(
                                peer_id,
                                abs_x - min_x,
                                abs_y - min_y,
                                2.0,
                            );
                            if let Some(c) = crossing {
                                let push = match c.entry_edge {
                                    ScreenEdge::Left => dx.max(0),
                                    ScreenEdge::Right => (-dx).max(0),
                                    ScreenEdge::Top => dy.max(0),
                                    ScreenEdge::Bottom => (-dy).max(0),
                                };
                                outgoing_overshoot += push.max(8);
                                if outgoing_overshoot >= overshoot_limit.load(Ordering::Relaxed) {
                                    outgoing_overshoot = 0;
                                    last_focus_req = std::time::Instant::now();
                                    let _ = node
                                        .request_focus(c.target_peer, c.entry_edge, c.edge_ratio)
                                        .await;
                                }
                            } else {
                                outgoing_overshoot = 0;
                            }
                        }
                    }
                    other => {
                        if let Some((dx, dy)) = pending_move.take() {
                            if dx != 0 || dy != 0 {
                                if !node.send_mouse_move_fast(dx, dy) {
                                    node.send_input_event(RawInputEvent::MouseMove {
                                        dx,
                                        dy,
                                        abs_x: 0,
                                        abs_y: 0,
                                    })
                                    .await;
                                }
                                last_move_sent = std::time::Instant::now();
                            }
                        }
                        if let Some((dx, dy)) = pending_scroll.take() {
                            if (dx != 0 || dy != 0) && !node.send_mouse_scroll_fast(dx, dy) {
                                node.send_input_event(RawInputEvent::MouseScroll { dx, dy })
                                    .await;
                            }
                        }
                        node.send_input_event(other).await;
                    }
                }
            }
            if let Some((dx, dy)) = pending_scroll.take() {
                if (dx != 0 || dy != 0) && !node.send_mouse_scroll_fast(dx, dy) {
                    node.send_input_event(RawInputEvent::MouseScroll { dx, dy })
                        .await;
                }
            }
            if last_move_sent.elapsed() >= MIN_MOVE_SEND_GAP {
                if let Some((dx, dy)) = pending_move.take() {
                    if dx != 0 || dy != 0 {
                        if !node.send_mouse_move_fast(dx, dy) {
                            node.send_input_event(RawInputEvent::MouseMove {
                                dx,
                                dy,
                                abs_x: 0,
                                abs_y: 0,
                            })
                            .await;
                        }
                        last_move_sent = std::time::Instant::now();
                    }
                }
            }
        }
    });
}

fn main() {
    #[cfg(target_os = "windows")]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|a| a == "--service") {
            win_service::run_scm_service();
            return;
        }
        if args.iter().any(|a| a == "--install-service") {
            let _ = win_service::install_and_start_service();
            return;
        }
        if args.iter().any(|a| a == "--uninstall-service") {
            win_service::uninstall_service();
            return;
        }
        if args.iter().any(|a| a == "--daemon") {
            run_embedded_daemon();
            return;
        }
    }

    if !ensure_single_instance() {
        return;
    }
    let config_path = AppConfig::default_path();
    let log_path = init_logging(&config_path);
    info!(?log_path, "Initialized persistent logging");

    let tauri_context = tauri::generate_context!();
    if is_service_daemon_running() {
        run_service_client_ui(tauri_context);
        return;
    }

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let cfg = AppConfig::load_from(&config_path);
    if !config_path.exists() {
        let _ = cfg.save_to(&config_path);
    }

    let peer_id: PeerId = *Uuid::new_v4().as_bytes();
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "p2premote-node".into());

    let (local_node_init, local_rects_init, mut min_x, mut min_y, mut center_x, mut center_y) =
        compute_local_display_snapshot(peer_id, &hostname);
    let desktop = Arc::new(RwLock::new(VirtualDesktop::new(vec![local_node_init.clone()])));
    let local_node = Arc::new(RwLock::new(local_node_init.clone()));
    let local_rects = Arc::new(RwLock::new(local_rects_init.clone()));
    let hook_ctrl = HookControl::new();
    let injector = create_injector();
    let clipboard = create_clipboard();
    let overshoot_limit = Arc::new(AtomicI32::new(cfg.overshoot_px));

    let bind_addr: SocketAddr = format!("0.0.0.0:{}", cfg.listen_port).parse().unwrap();
    let node = match rt.block_on(MeshNode::bind_with_options(
        bind_addr,
        peer_id,
        platform_os(),
        hostname.clone(),
        local_node_init.clone(),
        cfg.keymap_mode,
        hook_ctrl.clone(),
        injector.clone(),
        clipboard.clone(),
    )) {
        Ok(n) => n,
        Err(e) => {
            error!(?e, port = cfg.listen_port, "Port busy, falling back to ephemeral port");
            let fallback: SocketAddr = "0.0.0.0:0".parse().unwrap();
            rt.block_on(MeshNode::bind_with_options(
                fallback,
                peer_id,
                platform_os(),
                hostname.clone(),
                local_node_init.clone(),
                cfg.keymap_mode,
                hook_ctrl.clone(),
                injector,
                clipboard,
            ))
            .expect("Failed to bind QUIC MeshNode on fallback port")
        }
    };
    rt.block_on(node.set_mouse_speed(cfg.mouse_speed, cfg.adaptive_mouse_speed));
    rt.block_on(node.update_local_display(local_node_init.clone(), local_rects_init));
    node.set_return_overshoot_px(cfg.overshoot_px);
    node.set_paused(cfg.paused);
    hook_ctrl.set_pause_hotkey_str(&cfg.pause_hotkey);
    rt.block_on(node.set_key_map(cfg.keymap_mode, cfg.custom_keymap.clone()));

    let config_state = Arc::new(RwLock::new(cfg.clone()));
    let allow_outgoing = Arc::new(AtomicBool::new(cfg.allow_outgoing));
    let port = node.local_addr().port();

    let pause_menu: Arc<std::sync::Mutex<Option<MenuItem<tauri::Wry>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let pause_menu_setup = Arc::clone(&pause_menu);
    let pause_menu_bg = Arc::clone(&pause_menu);
    let tray_icon: Arc<std::sync::Mutex<Option<TrayIcon<tauri::Wry>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let tray_icon_setup = Arc::clone(&tray_icon);
    let tray_icon_bg = Arc::clone(&tray_icon);
    let app_handle_slot: Arc<std::sync::Mutex<Option<tauri::AppHandle>>> =
        Arc::new(std::sync::Mutex::new(None));
    let app_handle_setup = Arc::clone(&app_handle_slot);
    let app_handle_bg = Arc::clone(&app_handle_slot);

    // Start mDNS, manual peers, clipboard, and OS hook inside Tokio runtime
    let node_bg = Arc::clone(&node);
    let desktop_bg = Arc::clone(&desktop);
    let cfg_bg = Arc::clone(&config_state);
    let cfg_path_bg = config_path.clone();
    let local_bg = Arc::clone(&local_node);
    let rects_bg = Arc::clone(&local_rects);
    let overshoot_bg = Arc::clone(&overshoot_limit);
    let allow_outgoing_bg = Arc::clone(&allow_outgoing);
    let hook_bg = Arc::clone(&hook_ctrl);
    let hostname_bg = hostname.clone();

    rt.spawn(async move {
        let (_mdns, mut rx_peers) =
            MdnsDiscovery::start(peer_id, &hostname, platform_os(), port)
                .expect("Failed to start mDNS discovery");

        for raw in &cfg.manual_peers {
            if let Ok(addr) = raw.parse::<SocketAddr>() {
                node_bg.register_manual_addr(addr).await;
                let nm = Arc::clone(&node_bg);
                let dm = Arc::clone(&desktop_bg);
                let cm = Arc::clone(&cfg_bg);
                let lm = Arc::clone(&local_bg);
                tokio::spawn(async move {
                    if let Ok(_remote_id) = nm.connect_peer(addr).await {
                        let cr = cm.read().await;
                        let local_r = lm.read().await.clone();
                        let mut vd = dm.write().await;
                        sync_desktop_from_peers(&cr, &local_r, &nm, &mut vd).await;
                    }
                });
            }
        }

        let nc = Arc::clone(&node_bg);
        let dc = Arc::clone(&desktop_bg);
        let cc = Arc::clone(&cfg_bg);
        let lc = Arc::clone(&local_bg);
        tokio::spawn(async move {
            while let Some(peer) = rx_peers.recv().await {
                nc.register_peer_addr(peer.peer_id, peer.addr).await;
                if nc.is_peer_connected_at(&peer.peer_id, peer.addr).await {
                    continue;
                }
                if nc.connect_peer(peer.addr).await.is_err() {
                    continue;
                }
                let cr = cc.read().await;
                let local_r = lc.read().await.clone();
                let mut vd = dc.write().await;
                sync_desktop_from_peers(&cr, &local_r, &nc, &mut vd).await;
            }
        });

        // Clipboard listener (Text + Files/Folders)
        let (clip_tx, mut clip_rx) = mpsc::channel::<ClipboardContent>(32);
        std::thread::Builder::new()
            .name("p2pkm-clipboard".into())
            .spawn(move || {
                #[cfg(target_os = "windows")]
                if let Err(e) = p2pkm_hal::windows::WinClipboardProvider::run_listener(move |item| {
                    let _ = clip_tx.blocking_send(item);
                }) {
                    error!(?e, "WinClipboardProvider listener failed");
                }
                #[cfg(target_os = "macos")]
                p2pkm_hal::macos::MacClipboardProvider::run_listener(move |item| {
                    let _ = clip_tx.blocking_send(item);
                });
            })
            .ok();
        let nclip = Arc::clone(&node_bg);
        tokio::spawn(async move {
            while let Some(item) = clip_rx.recv().await {
                match item {
                    ClipboardContent::Text(txt) => nclip.broadcast_clipboard_text(&txt).await,
                    ClipboardContent::Files(paths) => nclip.broadcast_copied_paths(&paths).await,
                }
            }
        });

        // OS hook loop
        let input_notify = Arc::new(tokio::sync::Notify::new());
        {
            let n = Arc::clone(&input_notify);
            hook_bg.set_waker(move || n.notify_one());
        }
        let (prod, mut cons) = RingBuffer::<RawInputEvent>::new(4096);
        let h_thread = Arc::clone(&hook_bg);
        std::thread::Builder::new()
            .name("p2pkm-os-hook".into())
            .spawn(move || {
                #[cfg(target_os = "windows")]
                if let Err(e) = p2pkm_hal::windows::run_hook_loop(h_thread, prod) {
                    error!(?e, "Win32 hook loop failed");
                }
                #[cfg(target_os = "macos")]
                if let Err(e) = p2pkm_hal::macos::run_hook_loop(h_thread, prod) {
                    error!(?e, "macOS CGEventTap failed");
                }
            })
            .expect("Failed to spawn OS hook thread");

        // Sub-millisecond burst guard (750us ≈ 1333Hz cap): 125Hz BLE, 240Hz Trackpad, 500Hz & 1000Hz
        // mice transmit with 0.00ms artificial delay, while 4kHz/8kHz esports bursts coalesce cleanly.
        const MIN_MOVE_SEND_GAP: Duration = Duration::from_micros(750);
        let mut was_suppressed = false;
        let mut last_focus_req = std::time::Instant::now() - Duration::from_secs(1);
        let mut last_display_poll = std::time::Instant::now();
        let mut last_desync_check = std::time::Instant::now();
        let mut last_move_sent = std::time::Instant::now() - MIN_MOVE_SEND_GAP;
        let mut outgoing_overshoot: i32 = 0;
        let mut pending_move: Option<(i32, i32)> = None;
        let mut pending_scroll: Option<(i32, i32)> = None;
        loop {
            let wait_dur = if pending_move.is_some() {
                MIN_MOVE_SEND_GAP.saturating_sub(last_move_sent.elapsed())
            } else {
                Duration::from_millis(16)
            };
            if !wait_dur.is_zero() {
                let _ = tokio::time::timeout(wait_dur, input_notify.notified()).await;
            }
            if last_desync_check.elapsed() >= Duration::from_millis(250) {
                last_desync_check = std::time::Instant::now();
                if hook_bg.is_suppressed()
                    && !matches!(node_bg.focus_state().await, FocusState::Controlling { .. })
                {
                    tracing::warn!("Suppression/FSM desync detected -> forcing unpark & local recovery");
                    hook_bg.set_suppressed(false);
                    unpark_cursor();
                }
            }
            if !was_suppressed && last_display_poll.elapsed() >= Duration::from_secs(1) {
                last_display_poll = std::time::Instant::now();
                let (fresh_node, fresh_rects, new_min_x, new_min_y, new_cx, new_cy) =
                    compute_local_display_snapshot(peer_id, &hostname_bg);
                min_x = new_min_x;
                min_y = new_min_y;
                center_x = new_cx;
                center_y = new_cy;
                let changed = {
                    let cur = local_bg.read().await;
                    let cur_r = rects_bg.read().await;
                    *cur != fresh_node || *cur_r != fresh_rects
                };
                if changed {
                    *local_bg.write().await = fresh_node.clone();
                    *rects_bg.write().await = fresh_rects.clone();
                    node_bg
                        .update_local_display(fresh_node.clone(), fresh_rects)
                        .await;
                    let cr = cfg_bg.read().await;
                    let mut vd = desktop_bg.write().await;
                    sync_desktop_from_peers(&cr, &fresh_node, &node_bg, &mut vd).await;
                }
            }
            let is_suppressed = hook_bg.is_suppressed();
            if is_suppressed && !was_suppressed {
                outgoing_overshoot = 0;
                pending_move = None;
                pending_scroll = None;
                park_cursor(center_x, center_y);
            } else if !is_suppressed && was_suppressed {
                outgoing_overshoot = 0;
                pending_move = None;
                pending_scroll = None;
                unpark_cursor();
            }
            was_suppressed = is_suppressed;

            while let Ok(ev) = cons.pop() {
                match ev {
                    RawInputEvent::MouseMove { dx, dy, .. } if is_suppressed => {
                        let (px, py) = pending_move.unwrap_or((0, 0));
                        pending_move = Some((px.saturating_add(dx), py.saturating_add(dy)));
                    }
                    RawInputEvent::MouseScroll { dx, dy } if is_suppressed => {
                        let (px, py) = pending_scroll.unwrap_or((0, 0));
                        pending_scroll = Some((px.saturating_add(dx), py.saturating_add(dy)));
                    }
                    RawInputEvent::PanicHotkey => {
                        pending_move = None;
                        pending_scroll = None;
                        outgoing_overshoot = 0;
                        unpark_cursor();
                        node_bg.revoke_focus(1).await;
                    }
                    RawInputEvent::PauseHotkey => {
                        let next = !node_bg.is_paused();
                        node_bg.set_paused(next);
                        if next {
                            pending_move = None;
                            pending_scroll = None;
                            outgoing_overshoot = 0;
                            unpark_cursor();
                            node_bg.revoke_focus(1).await;
                        }
                        let is_vi = {
                            let mut cfg_w = cfg_bg.write().await;
                            if cfg_w.paused != next {
                                cfg_w.paused = next;
                                let _ = cfg_w.save_to(&cfg_path_bg);
                            }
                            cfg_w.language == Language::Vi
                        };
                        let menu_opt = pause_menu_bg.lock().ok().and_then(|g| g.clone());
                        let tray_opt = tray_icon_bg.lock().ok().and_then(|g| g.clone());
                        update_tray_visuals(tray_opt.as_ref(), menu_opt.as_ref(), next, false);
                        if let Some(app_h) = app_handle_bg.lock().ok().and_then(|g| g.clone()) {
                            show_status_osd(&app_h, next, is_vi);
                        }
                        std::thread::spawn(move || {
                            let _ = post_local_service_pause(Some(next));
                        });
                        info!(paused = next, "Toggled Remote P2P pause state via hotkey");
                    }
                    RawInputEvent::MouseButton { pressed: true, .. } if !is_suppressed => {
                        node_bg.preempt_if_controlled().await;
                    }
                    RawInputEvent::Key { pressed: true, .. } if !is_suppressed => {
                        node_bg.preempt_if_controlled().await;
                    }
                    RawInputEvent::MouseMove { dx, dy, abs_x, abs_y } if !is_suppressed => {
                        if dx.abs() + dy.abs() >= 20 {
                            node_bg.preempt_if_controlled().await;
                        }
                        if node_bg.is_paused() {
                            outgoing_overshoot = 0;
                        } else if allow_outgoing_bg.load(Ordering::Relaxed)
                            && can_suppress_outgoing()
                            && last_focus_req.elapsed() >= Duration::from_millis(200)
                        {
                            let crossing = desktop_bg.read().await.detect_edge_crossing(
                                peer_id,
                                abs_x - min_x,
                                abs_y - min_y,
                                2.0,
                            );
                            if let Some(c) = crossing {
                                let push = match c.entry_edge {
                                    ScreenEdge::Left => dx.max(0),
                                    ScreenEdge::Right => (-dx).max(0),
                                    ScreenEdge::Top => dy.max(0),
                                    ScreenEdge::Bottom => (-dy).max(0),
                                };
                                outgoing_overshoot += push.max(8);
                                if outgoing_overshoot >= overshoot_bg.load(Ordering::Relaxed) {
                                    outgoing_overshoot = 0;
                                    last_focus_req = std::time::Instant::now();
                                    let _ = node_bg
                                        .request_focus(c.target_peer, c.entry_edge, c.edge_ratio)
                                        .await;
                                }
                            } else {
                                outgoing_overshoot = 0;
                            }
                        }
                    }
                    other => {
                        if let Some((dx, dy)) = pending_move.take() {
                            if dx != 0 || dy != 0 {
                                if !node_bg.send_mouse_move_fast(dx, dy) {
                                    node_bg
                                        .send_input_event(RawInputEvent::MouseMove {
                                            dx,
                                            dy,
                                            abs_x: 0,
                                            abs_y: 0,
                                        })
                                        .await;
                                }
                                last_move_sent = std::time::Instant::now();
                            }
                        }
                        if let Some((dx, dy)) = pending_scroll.take() {
                            if (dx != 0 || dy != 0) && !node_bg.send_mouse_scroll_fast(dx, dy) {
                                node_bg
                                    .send_input_event(RawInputEvent::MouseScroll { dx, dy })
                                    .await;
                            }
                        }
                        node_bg.send_input_event(other).await;
                    }
                }
            }
            if let Some((dx, dy)) = pending_scroll.take() {
                if (dx != 0 || dy != 0) && !node_bg.send_mouse_scroll_fast(dx, dy) {
                    node_bg
                        .send_input_event(RawInputEvent::MouseScroll { dx, dy })
                        .await;
                }
            }
            if last_move_sent.elapsed() >= MIN_MOVE_SEND_GAP {
                if let Some((dx, dy)) = pending_move.take() {
                    if dx != 0 || dy != 0 {
                        if !node_bg.send_mouse_move_fast(dx, dy) {
                            node_bg
                                .send_input_event(RawInputEvent::MouseMove {
                                    dx,
                                    dy,
                                    abs_x: 0,
                                    abs_y: 0,
                                })
                                .await;
                        }
                        last_move_sent = std::time::Instant::now();
                    }
                }
            }
        }
    });

    let cfg_tray = Arc::clone(&config_state);
    let cfg_path_tray = config_path.clone();

    let app_state = AppState {
        node: Arc::clone(&node),
        hook_ctrl: Arc::clone(&hook_ctrl),
        desktop,
        local_node,
        local_rects,
        config: config_state,
        config_path,
        overshoot_limit,
        allow_outgoing,
        pause_menu,
        tray_icon,
    };

    let node_panic = Arc::clone(&node);
    let hook_panic = Arc::clone(&hook_ctrl);
    std::panic::set_hook(Box::new(move |info| {
        error!(%info, "Unhandled panic in p2pkm-ui -> emergency unpark");
        hook_panic.trigger_panic();
        unpark_cursor();
    }));
    info!("Starting P2P Remote");
    tauri::Builder::default()
        .manage(app_state)
        .setup(move |app| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.show();
                let _ = win.set_focus();
            }

            init_osd_window(app.handle());
            if let Ok(mut g) = app_handle_setup.lock() {
                *g = Some(app.handle().clone());
            }

            // Single-instance listener on 127.0.0.1:51997
            let app_handle = app.handle().clone();
            std::thread::Builder::new()
                .name("p2pkm-single-instance".into())
                .spawn(move || {
                    if let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:51997") {
                        for stream in listener.incoming().flatten() {
                            drop(stream);
                            if let Some(win) = app_handle.get_webview_window("main") {
                                let _ = win.show();
                                let _ = win.unminimize();
                                let _ = win.set_focus();
                            }
                        }
                    }
                })
                .ok();

            let initial_paused = node_panic.is_paused();
            let show = MenuItem::with_id(app, "show", "Show Control Center", true, None::<&str>)?;
            let pause_item = MenuItem::with_id(
                app,
                "pause",
                tray_pause_menu_label(initial_paused),
                true,
                None::<&str>,
            )?;
            let panic = MenuItem::with_id(app, "panic", "Panic Reset (Local)", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &pause_item, &panic, &quit])?;
            if let Ok(mut g) = pause_menu_setup.lock() {
                *g = Some(pause_item.clone());
            }

            let np = Arc::clone(&node_panic);
            let pause_item_ev = pause_item.clone();
            let tray_ev = Arc::clone(&tray_icon_setup);
            let cfg_ev = Arc::clone(&cfg_tray);
            let cfg_path_ev = cfg_path_tray.clone();
            let tray = TrayIconBuilder::new()
                .icon(build_tray_icon(initial_paused))
                .tooltip(tray_tooltip_text(initial_paused, false))
                .menu(&menu)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                        }
                    }
                    "pause" => {
                        let next = !np.is_paused();
                        np.set_paused(next);
                        let t = tray_ev.lock().ok().and_then(|g| g.clone());
                        update_tray_visuals(t.as_ref(), Some(&pause_item_ev), next, false);
                        if next {
                            unpark_cursor();
                        }
                        let np2 = Arc::clone(&np);
                        let cfg2 = Arc::clone(&cfg_ev);
                        let cfg_path2 = cfg_path_ev.clone();
                        let app_osd = app.clone();
                        tauri::async_runtime::spawn(async move {
                            if next {
                                np2.revoke_focus(1).await;
                            }
                            let is_vi = {
                                let mut cfg_w = cfg2.write().await;
                                if cfg_w.paused != next {
                                    cfg_w.paused = next;
                                    let _ = cfg_w.save_to(&cfg_path2);
                                }
                                cfg_w.language == Language::Vi
                            };
                            show_status_osd(&app_osd, next, is_vi);
                        });
                        std::thread::spawn(move || {
                            let _ = post_local_service_pause(Some(next));
                        });
                        info!(paused = next, "Toggled Remote P2P pause state from tray");
                    }
                    "panic" => {
                        unpark_cursor();
                        let np2 = Arc::clone(&np);
                        tauri::async_runtime::spawn(async move {
                            np2.revoke_focus(1).await;
                        });
                    }
                    "quit" => {
                        let _ = std::fs::remove_file(pid_file_path());
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;
            if let Ok(mut g) = tray_icon_setup.lock() {
                *g = Some(tray);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            save_config,
            set_placement,
            add_manual_peer,
            trigger_panic,
            toggle_pause,
            request_accessibility,
            install_service,
            uninstall_service,
            refresh_peers,
            set_language,
            exit_app
        ])
        .run(tauri_context)
        .expect("error while running tauri application");
}

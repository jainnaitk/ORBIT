// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{
    AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder,
};

static SIDECAR_CHILD: Mutex<Option<std::process::Child>> = Mutex::new(None);
static SIDECAR_STARTED_AT: Mutex<Option<Instant>> = Mutex::new(None);
static SIDECAR_LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

const ISLAND_PILL_W: f64 = 404.0;
const ISLAND_PILL_H: f64 = 142.0;
const ISLAND_CIRCLE_SIZE: f64 = 78.0;
const ISLAND_CARD_SIZE: f64 = 236.0;
const ISLAND_TOP_MARGIN: f64 = 20.0;
const TRAY_POPUP_W: f64 = 248.0;
const TRAY_POPUP_H: f64 = 248.0;

static LAST_TRIM_MS: AtomicU64 = AtomicU64::new(0);
static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);
static TRAY_MOVE_REQUESTED: AtomicBool = AtomicBool::new(false);
static PENDING_ENTER_ISLAND: AtomicBool = AtomicBool::new(false);
static ISLAND_ACTIVE: AtomicBool = AtomicBool::new(false);
static ISLAND_PINNED: AtomicBool = AtomicBool::new(true);
static LAST_TRAY_HIDE_MS: AtomicU64 = AtomicU64::new(0);
static LAST_TRAY_SHOW_MS: AtomicU64 = AtomicU64::new(0);
static TRAY_POPUP_GEN: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeConfig {
    pub host: String,
    pub port: u16,
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedWindowBounds {
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    #[serde(rename = "wasMaximized")]
    pub was_maximized: bool,
}

fn get_bridge_path() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        PathBuf::from(local_app_data).join("metrolite").join("bridge.json")
    } else if let Ok(home) = std::env::var("USERPROFILE") {
        PathBuf::from(home)
            .join("AppData")
            .join("Local")
            .join("metrolite")
            .join("bridge.json")
    } else {
        PathBuf::from(".localdata").join("metrolite").join("bridge.json")
    }
}

fn get_backend_log_path() -> PathBuf {
    get_bridge_path()
        .parent()
        .map(|p| p.join("backend.log"))
        .unwrap_or_else(|| PathBuf::from("backend.log"))
}

fn set_sidecar_error(msg: Option<String>) {
    if let Ok(mut lock) = SIDECAR_LAST_ERROR.lock() {
        *lock = msg;
    }
}

fn read_backend_log_tail(max_lines: usize) -> String {
    let path = get_backend_log_path();
    let Ok(content) = fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join(" | ")
}

#[cfg(windows)]
mod win_mem {
    use std::ffi::c_void;
    use std::mem::size_of;

    pub const SWP_NOSIZE: u32 = 0x0001;
    pub const SWP_NOMOVE: u32 = 0x0002;
    pub const SWP_NOZORDER: u32 = 0x0004;
    pub const SWP_NOACTIVATE: u32 = 0x0010;
    pub const SWP_FRAMECHANGED: u32 = 0x0020;
    pub const SWP_SHOWWINDOW: u32 = 0x0040;
    pub const SWP_NOCOPYBITS: u32 = 0x0100;
    pub const SW_SHOWNOACTIVATE: i32 = 4;
    const HWND_TOPMOST: *mut c_void = -1isize as *mut c_void;
    const HWND_NOTOPMOST: *mut c_void = -2isize as *mut c_void;
    const DWMWA_TRANSITIONS_FORCEDISABLED: u32 = 3;

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            dw_attribute: u32,
            pv_attribute: *const c_void,
            cb_attribute: u32,
        ) -> i32;
    }

    pub fn disable_dwm_transitions(hwnd: *mut c_void) {
        if hwnd.is_null() {
            return;
        }
        let disable: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TRANSITIONS_FORCEDISABLED,
                &disable as *const i32 as *const c_void,
                size_of::<i32>() as u32,
            );
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn SetProcessWorkingSetSize(
            h_process: *mut c_void,
            dw_min: usize,
            dw_max: usize,
        ) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn SetWindowPos(
            hwnd: *mut c_void,
            hwnd_insert_after: *mut c_void,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn ShowWindow(hwnd: *mut c_void, n_cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    }

    pub fn bring_to_foreground(hwnd: *mut c_void) {
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
    }

    pub fn set_window_bounds_atomic(hwnd: *mut c_void, x: i32, y: i32, w: i32, h: i32) {
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn set_window_bounds_smooth(hwnd: *mut c_void, x: i32, y: i32, w: i32, h: i32) {
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                w,
                h,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub fn set_window_topmost(hwnd: *mut c_void, topmost: bool) {
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }

    pub fn set_window_bounds_restore(hwnd: *mut c_void, x: i32, y: i32, w: i32, h: i32) {
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                x,
                y,
                w,
                h,
                SWP_SHOWWINDOW,
            );
        }
    }

    pub fn show_window_no_activate(hwnd: *mut c_void) {
        if hwnd.is_null() {
            return;
        }
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }

    /// Trims working-set pages for the host process only.
    /// Avoids flushing msedgewebview2.exe GPU/renderer working sets, which can drop
    /// transparent WebView2 DWM swap-chain surfaces on Windows 11.
    pub fn trim_process_tree() {
        unsafe {
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn spawn_memory_trim() {
    #[cfg(windows)]
    {
        let now_ms = now_epoch_ms();
        let prev = LAST_TRIM_MS.load(Ordering::Relaxed);
        if now_ms.saturating_sub(prev) < 2000 {
            return;
        }
        LAST_TRIM_MS.store(now_ms, Ordering::Relaxed);
        std::thread::spawn(|| {
            win_mem::trim_process_tree();
        });
    }
}

fn focus_window_foreground(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            win_mem::bring_to_foreground(hwnd.0 as *mut std::ffi::c_void);
        }
    }
    let _ = window.set_focus();
}

fn apply_bounds_atomic(window: &WebviewWindow, x: i32, y: i32, w: i32, h: i32) {
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            win_mem::set_window_bounds_atomic(hwnd.0 as *mut std::ffi::c_void, x, y, w, h);
            return;
        }
    }
    let _ = window.set_size(PhysicalSize::new(w.max(1) as u32, h.max(1) as u32));
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

fn apply_bounds_smooth(window: &WebviewWindow, x: i32, y: i32, w: i32, h: i32) {
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            win_mem::set_window_bounds_smooth(hwnd.0 as *mut std::ffi::c_void, x, y, w, h);
            return;
        }
    }
    let _ = window.set_size(PhysicalSize::new(w.max(1) as u32, h.max(1) as u32));
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

fn apply_bounds_restore(window: &WebviewWindow, x: i32, y: i32, w: i32, h: i32) {
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            win_mem::set_window_bounds_restore(hwnd.0 as *mut std::ffi::c_void, x, y, w, h);
            return;
        }
    }
    let _ = window.set_size(PhysicalSize::new(w.max(1) as u32, h.max(1) as u32));
    let _ = window.set_position(PhysicalPosition::new(x, y));
}

fn enforce_topmost(window: &WebviewWindow, topmost: bool) {
    let _ = window.set_always_on_top(topmost);
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            win_mem::set_window_topmost(hwnd.0 as *mut std::ffi::c_void, topmost);
        }
    }
}

#[tauri::command]
fn get_bridge_config() -> Result<BridgeConfig, String> {
    let path = get_bridge_path();
    if !path.exists() {
        return Err(format!("Bridge config not found at {}", path.display()));
    }
    let content = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read bridge config at {}: {}", path.display(), e))?;
    let config: BridgeConfig = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse bridge JSON: {}", e))?;
    Ok(config)
}

#[tauri::command]
fn trim_process_memory() {
    spawn_memory_trim();
}

#[tauri::command]
fn show_main_window(window: WebviewWindow, focus: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        if !focus {
            if let Ok(hwnd) = window.hwnd() {
                win_mem::show_window_no_activate(hwnd.0 as *mut std::ffi::c_void);
                return Ok(());
            }
        }
    }
    window.show().map_err(|e| e.to_string())?;
    if focus {
        let _ = window.set_focus();
    }
    Ok(())
}

fn disable_window_transitions(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            win_mem::disable_dwm_transitions(hwnd.0 as *mut std::ffi::c_void);
        }
    }
}

/// Atomically captures bounds, shrinks & centers below top work-area edge for Dynamic Island.
/// Window stays visible with a 100% transparent WebView2 frame so WebView2 never freezes rAF
/// or flashes stale swap-chain frames on Windows 11 DWM.
#[tauri::command]
fn enter_dynamic_island(window: WebviewWindow) -> Result<SavedWindowBounds, String> {
    disable_window_transitions(&window);
    let was_maximized = window.is_maximized().unwrap_or(false);
    let size = window.inner_size().map_err(|e| e.to_string())?;
    let pos = window.outer_position().map_err(|e| e.to_string())?;

    if was_maximized {
        let _ = window.unmaximize();
    }

    let saved = SavedWindowBounds {
        width: size.width,
        height: size.height,
        x: pos.x,
        y: pos.y,
        was_maximized,
    };

    let scale = window.scale_factor().unwrap_or(1.0);
    let phys_w = (ISLAND_PILL_W * scale).round() as i32;
    let phys_h = (ISLAND_PILL_H * scale).round() as i32;
    let top_margin = (ISLAND_TOP_MARGIN * scale).round() as i32;

    let (target_x, target_y) = if let Ok(Some(mon)) = window.current_monitor() {
        let wa = mon.work_area();
        let x = wa.position.x + ((wa.size.width as i32 - phys_w) / 2);
        let y = wa.position.y + top_margin;
        (x, y)
    } else {
        (pos.x.max(0), top_margin)
    };

    ISLAND_ACTIVE.store(true, Ordering::SeqCst);
    let pinned = ISLAND_PINNED.load(Ordering::SeqCst);
    let _ = window.set_shadow(false);
    let _ = window.set_min_size(Some(LogicalSize::new(64.0, 64.0)));
    let _ = window.set_resizable(false);
    let _ = window.set_skip_taskbar(pinned);
    enforce_topmost(&window, pinned);

    apply_bounds_atomic(&window, target_x, target_y, phys_w, phys_h);
    if pinned {
        enforce_topmost(&window, true);
    }

    spawn_memory_trim();
    Ok(saved)
}

/// Pin or unpin Dynamic Island on top of all windows while keeping it freely movable anywhere.
#[tauri::command]
fn set_island_pinned(window: WebviewWindow, pinned: bool) -> Result<(), String> {
    ISLAND_PINNED.store(pinned, Ordering::SeqCst);
    if !ISLAND_ACTIVE.load(Ordering::SeqCst) {
        return Ok(());
    }
    let _ = window.set_skip_taskbar(pinned);
    enforce_topmost(&window, pinned);
    Ok(())
}

/// Smoothly resizes and horizontally re-centers Dynamic Island (Pill <-> Circle <-> Art-Card)
/// in place without hiding the window, clamping safely inside the monitor work area.
#[tauri::command]
fn resize_dynamic_island(
    window: WebviewWindow,
    expanded: Option<bool>,
    mode: Option<String>,
) -> Result<(), String> {
    let scale = window.scale_factor().unwrap_or(1.0);
    let cur_pos = window
        .outer_position()
        .unwrap_or(PhysicalPosition::new(0, (ISLAND_TOP_MARGIN * scale).round() as i32));
    let cur_size = window
        .outer_size()
        .unwrap_or(PhysicalSize::new(
            (ISLAND_PILL_W * scale).round() as u32,
            (ISLAND_PILL_H * scale).round() as u32,
        ));

    let resolved_mode = match mode.as_deref() {
        Some("card") => "card",
        Some("circle") => "circle",
        Some("pill") => "pill",
        _ => {
            if expanded.unwrap_or(true) {
                "pill"
            } else {
                "circle"
            }
        }
    };

    let (logical_w, logical_h) = match resolved_mode {
        "card" => (ISLAND_CARD_SIZE, ISLAND_CARD_SIZE),
        "circle" => (ISLAND_CIRCLE_SIZE, ISLAND_CIRCLE_SIZE),
        _ => (ISLAND_PILL_W, ISLAND_PILL_H),
    };

    let next_w = (logical_w * scale).round() as i32;
    let next_h = (logical_h * scale).round() as i32;

    let center_x = cur_pos.x + (cur_size.width as i32) / 2;
    let mut next_x = center_x - next_w / 2;
    let mut next_y = cur_pos.y;

    if let Ok(Some(mon)) = window.current_monitor() {
        let wa = mon.work_area();
        let pad = (12.0 * scale).round() as i32;
        let min_x = wa.position.x + pad;
        let max_x = wa.position.x + wa.size.width as i32 - next_w - pad;
        let min_y = wa.position.y + pad;
        let max_y = wa.position.y + wa.size.height as i32 - next_h - pad;
        if max_x >= min_x {
            next_x = next_x.clamp(min_x, max_x);
        }
        if max_y >= min_y {
            next_y = next_y.clamp(min_y, max_y);
        }
    }

    let _ = window.set_shadow(false);
    apply_bounds_smooth(&window, next_x, next_y, next_w, next_h);
    if ISLAND_PINNED.load(Ordering::SeqCst) {
        enforce_topmost(&window, true);
    }

    if resolved_mode == "circle" {
        spawn_memory_trim();
    }
    Ok(())
}

/// Restores saved main window geometry cleanly in a single non-flashing step and focuses immediately.
#[tauri::command]
fn exit_dynamic_island(
    window: WebviewWindow,
    saved: Option<SavedWindowBounds>,
) -> Result<(), String> {
    ISLAND_ACTIVE.store(false, Ordering::SeqCst);
    disable_window_transitions(&window);
    let _ = window.set_skip_taskbar(false);
    let _ = window.set_always_on_top(false);
    let _ = window.set_resizable(true);
    let _ = window.set_shadow(false);
    let _ = window.set_min_size(Some(LogicalSize::new(380.0, 320.0)));

    if let Some(bounds) = saved {
        if bounds.was_maximized {
            let _ = window.maximize();
            let _ = window.set_focus();
            return Ok(());
        } else {
            let scale = window.scale_factor().unwrap_or(1.0);
            let min_w = (380.0 * scale).round() as u32;
            let min_h = (320.0 * scale).round() as u32;
            let mut w = bounds.width.max(min_w) as i32;
            let mut h = bounds.height.max(min_h) as i32;
            let mut x = bounds.x;
            let mut y = bounds.y;

            if let Ok(Some(mon)) = window.current_monitor() {
                let wa = mon.work_area();
                w = w.min(wa.size.width as i32);
                h = h.min(wa.size.height as i32);
                let max_x = wa.position.x + (wa.size.width as i32 - w).max(0);
                let max_y = wa.position.y + (wa.size.height as i32 - h).max(0);
                x = x.clamp(wa.position.x, max_x);
                y = y.clamp(wa.position.y, max_y);
            }

            apply_bounds_restore(&window, x, y, w, h);
            let _ = window.set_focus();
            return Ok(());
        }
    } else {
        let _ = window.set_size(LogicalSize::new(1120.0, 700.0));
    }

    let _ = window.show();
    let _ = window.set_focus();
    Ok(())
}

/// Closes the main / Dynamic Island window straight to the system tray without quitting ORBIT.
/// Async + off-thread dispatch avoids the Windows WebView2 synchronous IPC destruction deadlock.
#[tauri::command]
async fn close_to_tray(app: AppHandle) -> Result<(), String> {
    ISLAND_ACTIVE.store(false, Ordering::SeqCst);
    TRAY_MOVE_REQUESTED.store(true, Ordering::SeqCst);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        if let Some(popup) = app.get_webview_window("tray_popup") {
            if !popup.is_visible().unwrap_or(false) {
                let _ = popup.destroy();
            }
        }
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.set_always_on_top(false);
            let _ = window.set_skip_taskbar(false);
            let _ = window.destroy();
        }
    });
    Ok(())
}

#[tauri::command]
async fn hide_tray_popup_cmd(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        hide_tray_popup(&app, false);
    });
}

#[tauri::command]
async fn open_main_from_tray(app: AppHandle) {
    PENDING_ENTER_ISLAND.store(false, Ordering::SeqCst);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        hide_tray_popup(&app, false);
        ensure_main_window(&app);
        if ISLAND_ACTIVE.load(Ordering::SeqCst) {
            let _ = app.emit_to("main", "orbit://exit-island", ());
        }
    });
}

#[tauri::command]
async fn minimize_app_to_tray(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        hide_tray_popup(&app, false);
        if let Some(main_win) = app.get_webview_window("main") {
            ISLAND_ACTIVE.store(false, Ordering::SeqCst);
            TRAY_MOVE_REQUESTED.store(true, Ordering::SeqCst);
            let _ = main_win.set_always_on_top(false);
            let _ = main_win.set_skip_taskbar(false);
            let _ = main_win.destroy();
        }
    });
}

#[tauri::command]
async fn open_island_from_tray(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        hide_tray_popup(&app, false);
        if let Some(main_win) = app.get_webview_window("main") {
            let _ = main_win.unminimize();
            let _ = main_win.show();
            focus_window_foreground(&main_win);
            if !ISLAND_ACTIVE.load(Ordering::SeqCst) {
                let _ = app.emit_to("main", "orbit://enter-island", ());
            }
            return;
        }
        PENDING_ENTER_ISLAND.store(true, Ordering::SeqCst);
        ensure_main_window(&app);
    });
}

#[tauri::command]
fn consume_pending_enter_island() -> bool {
    PENDING_ENTER_ISLAND.swap(false, Ordering::SeqCst)
}

#[tauri::command]
async fn quit_from_tray(app: AppHandle) {
    quit_application(&app);
}

fn compute_tray_popup_bounds(app: &AppHandle, click_x: i32, click_y: i32) -> (i32, i32, i32, i32) {
    let mon = app
        .available_monitors()
        .ok()
        .and_then(|mons| {
            mons.into_iter().find(|m| {
                let p = m.position();
                let s = m.size();
                click_x >= p.x
                    && click_x < p.x + s.width as i32
                    && click_y >= p.y
                    && click_y < p.y + s.height as i32
            })
        })
        .or_else(|| app.primary_monitor().ok().flatten());

    let scale = mon.as_ref().map(|m| m.scale_factor()).unwrap_or(1.0);
    let phys_w = (TRAY_POPUP_W * scale).round() as i32;
    let phys_h = (TRAY_POPUP_H * scale).round() as i32;
    let margin = (8.0 * scale).round() as i32;

    if let Some(m) = mon {
        let wa = m.work_area();
        let min_x = wa.position.x + margin;
        let max_x = wa.position.x + wa.size.width as i32 - phys_w - margin;
        let min_y = wa.position.y + margin;
        let max_y = wa.position.y + wa.size.height as i32 - phys_h - margin;

        let mut x = click_x - phys_w / 2;
        if max_x >= min_x {
            x = x.clamp(min_x, max_x);
        } else {
            x = wa.position.x;
        }

        let wa_bottom = wa.position.y + wa.size.height as i32;
        let raw_y = if click_y >= wa_bottom {
            // Standard bottom taskbar: anchor cleanly right above taskbar
            wa_bottom - phys_h - margin
        } else if click_y < wa.position.y {
            // Top taskbar
            wa.position.y + margin
        } else if click_y - phys_h - margin >= min_y {
            // Tray overflow flyout / side taskbar: place above pointer if room
            click_y - phys_h - margin
        } else {
            click_y + margin
        };

        let y = if max_y >= min_y {
            raw_y.clamp(min_y, max_y)
        } else {
            wa.position.y
        };
        return (x, y, phys_w, phys_h);
    }

    (
        (click_x - phys_w / 2).max(0),
        (click_y - phys_h - margin).max(0),
        phys_w,
        phys_h,
    )
}

fn hide_tray_popup(app: &AppHandle, destroy_immediately: bool) {
    LAST_TRAY_HIDE_MS.store(now_epoch_ms(), Ordering::SeqCst);
    let gen = TRAY_POPUP_GEN.fetch_add(1, Ordering::SeqCst) + 1;

    if let Some(popup) = app.get_webview_window("tray_popup") {
        if destroy_immediately {
            let _ = popup.destroy();
            spawn_memory_trim();
            return;
        }
        let _ = popup.hide();

        // Release idle popup WebView2 after 15s (keeps BOTH active <= 185 MB and tray <= 60 MB)
        let app_clone = app.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(15));
            if TRAY_POPUP_GEN.load(Ordering::SeqCst) == gen {
                if let Some(p) = app_clone.get_webview_window("tray_popup") {
                    if !p.is_visible().unwrap_or(false) {
                        if app_clone.get_webview_window("main").is_none() {
                            TRAY_MOVE_REQUESTED.store(true, Ordering::SeqCst);
                        }
                        let _ = p.destroy();
                        spawn_memory_trim();
                    }
                }
            }
        });
    }
}

fn toggle_tray_popup(app: &AppHandle, click_x: i32, click_y: i32) {
    if let Some(popup) = app.get_webview_window("tray_popup") {
        if popup.is_visible().unwrap_or(false) {
            hide_tray_popup(app, false);
            return;
        }
    }

    // Prevent immediate reopen when right-clicking the tray icon dismissed focus right before MouseUp
    if now_epoch_ms().saturating_sub(LAST_TRAY_HIDE_MS.load(Ordering::SeqCst)) < 250 {
        return;
    }

    TRAY_POPUP_GEN.fetch_add(1, Ordering::SeqCst);
    let (x, y, phys_w, phys_h) = compute_tray_popup_bounds(app, click_x, click_y);

    if let Some(popup) = app.get_webview_window("tray_popup") {
        let _ = popup.set_shadow(false);
        apply_bounds_smooth(&popup, x, y, phys_w, phys_h);
        enforce_topmost(&popup, true);
        let _ = popup.show();
        focus_window_foreground(&popup);
        LAST_TRAY_SHOW_MS.store(now_epoch_ms(), Ordering::SeqCst);
        return;
    }

    let builder = WebviewWindowBuilder::new(app, "tray_popup", WebviewUrl::default())
        .title("ORBIT Tray")
        .inner_size(TRAY_POPUP_W, TRAY_POPUP_H)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .visible(false)
        .additional_browser_args(LOW_MEM_BROWSER_ARGS);

    match builder.build() {
        Ok(win) => {
            disable_window_transitions(&win);
            let _ = win.set_shadow(false);
            let app_clone = app.clone();
            win.on_window_event(move |event| {
                if let tauri::WindowEvent::Focused(false) = event {
                    if now_epoch_ms().saturating_sub(LAST_TRAY_SHOW_MS.load(Ordering::SeqCst)) > 350
                    {
                        hide_tray_popup(&app_clone, false);
                    }
                }
            });
            apply_bounds_smooth(&win, x, y, phys_w, phys_h);
            enforce_topmost(&win, true);
            let _ = win.show();
            focus_window_foreground(&win);
            // Stamp AFTER cold WebView2 build + show + focus so overflow-flyout blur never auto-hides it
            LAST_TRAY_SHOW_MS.store(now_epoch_ms(), Ordering::SeqCst);
        }
        Err(e) => {
            eprintln!("Failed to create tray popup window: {e}");
        }
    }
}

const LOW_MEM_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,Translate,SpareRendererForSitePerProcess,msEdgeShopping,msEdgeSidebar,msEdgeCollections,InterestFeedContentSuggestions,AudioServiceOutOfProcess --disable-background-networking --disable-component-update --disable-extensions --disable-sync --disable-3d-apis --disk-cache-size=4194304 --media-cache-size=4194304 --renderer-process-limit=1 --js-flags=--max-old-space-size=192";

fn should_close_to_tray() -> bool {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        paths.push(PathBuf::from(local_app_data).join("metrolite").join("config.yaml"));
    }
    paths.push(PathBuf::from("config.yaml"));

    for path in &paths {
        if !path.is_file() {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let mut current_section: Option<String> = None;
        for line in content.lines() {
            let without_comment = line.split('#').next().unwrap_or("");
            if without_comment.trim().is_empty() {
                continue;
            }
            let indent = without_comment.chars().take_while(|c| *c == ' ' || *c == '\t').count();
            let trimmed = without_comment.trim();
            if indent == 0 {
                if let Some((key, rest)) = trimmed.split_once(':') {
                    let key_clean = key.trim();
                    if rest.trim().is_empty() {
                        current_section = Some(key_clean.to_string());
                        continue;
                    }
                    if key_clean == "close_to_tray" {
                        let val = rest.trim().trim_matches('"').trim_matches('\'').to_ascii_lowercase();
                        if val == "false" {
                            return false;
                        }
                        if val == "true" {
                            return true;
                        }
                    }
                    current_section = None;
                }
            } else if current_section.as_deref() == Some("ui") {
                if let Some((key, rest)) = trimmed.split_once(':') {
                    if key.trim() == "close_to_tray" {
                        let val = rest.trim().trim_matches('"').trim_matches('\'').to_ascii_lowercase();
                        if val == "false" {
                            return false;
                        }
                        if val == "true" {
                            return true;
                        }
                    }
                }
            }
        }
    }
    true
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;
    use std::mem::size_of;

    const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobobjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct JobobjectExtendedLimitInformation {
        basic_limit_information: JobobjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_info_class: i32,
            lp_job_object_info: *const c_void,
            cb_job_object_info_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
    }

    pub struct WindowsJob {
        handle: *mut c_void,
    }

    unsafe impl Send for WindowsJob {}
    unsafe impl Sync for WindowsJob {}

    impl WindowsJob {
        pub fn create() -> Option<Self> {
            unsafe {
                let h_job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if h_job.is_null() {
                    return None;
                }
                let mut info: JobobjectExtendedLimitInformation = std::mem::zeroed();
                info.basic_limit_information.limit_flags =
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
                let res = SetInformationJobObject(
                    h_job,
                    9, // JobObjectExtendedLimitInformation
                    &info as *const _ as *const c_void,
                    size_of::<JobobjectExtendedLimitInformation>() as u32,
                );
                if res == 0 {
                    return None;
                }
                Some(WindowsJob { handle: h_job })
            }
        }

        pub fn assign(&self, handle: *mut c_void) {
            if !self.handle.is_null() && !handle.is_null() {
                unsafe {
                    let _ = AssignProcessToJobObject(self.handle, handle);
                }
            }
        }
    }
}

#[cfg(windows)]
static WINDOWS_JOB: std::sync::OnceLock<Option<win_job::WindowsJob>> = std::sync::OnceLock::new();

fn find_sidecar_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();

    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(exe_dir) = current_exe.parent() {
            candidates.push(exe_dir.join("orbit-backend.exe"));
            candidates.push(exe_dir.join("binaries").join("orbit-backend.exe"));
            candidates.push(exe_dir.join("orbit-backend-x86_64-pc-windows-msvc.exe"));
            candidates.push(exe_dir.join("binaries").join("orbit-backend-x86_64-pc-windows-msvc.exe"));
        }
    }

    candidates.push(PathBuf::from("binaries/orbit-backend-x86_64-pc-windows-msvc.exe"));
    candidates.push(PathBuf::from("ui/src-tauri/binaries/orbit-backend-x86_64-pc-windows-msvc.exe"));
    candidates.push(PathBuf::from("../ui/src-tauri/binaries/orbit-backend-x86_64-pc-windows-msvc.exe"));
    candidates.push(PathBuf::from("orbit-backend.exe"));

    for candidate in candidates {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn is_bridge_healthy() -> bool {
    let bridge_cfg = match get_bridge_config() {
        Ok(cfg) => cfg,
        Err(_) => return false,
    };
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};

    let addr = match format!("{}:{}", bridge_cfg.host, bridge_cfg.port).parse::<SocketAddr>() {
        Ok(a) => a,
        Err(_) => return false,
    };
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    let req = format!(
        "GET /health HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n\r\n",
        bridge_cfg.host, bridge_cfg.port
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    if let Ok(n) = stream.read(&mut buf) {
        if n > 12 {
            let resp = String::from_utf8_lossy(&buf[..n]);
            return resp.starts_with("HTTP/1.1 200") || resp.starts_with("HTTP/1.0 200");
        }
    }
    false
}

fn remove_stale_bridge_file() {
    let path = get_bridge_path();
    if path.exists() {
        let _ = fs::remove_file(path);
    }
}

fn spawn_sidecar_if_needed() {
    if is_bridge_healthy() {
        set_sidecar_error(None);
        eprintln!("Bridge server is already running and healthy.");
        return;
    }

    remove_stale_bridge_file();

    let sidecar_path = match find_sidecar_binary() {
        Some(path) => path,
        None => {
            set_sidecar_error(Some("Backend executable (orbit-backend.exe) not found in install directory.".to_string()));
            eprintln!("Sidecar binary not found. Dev mode or existing bridge expected.");
            return;
        }
    };

    set_sidecar_error(None);
    eprintln!("Spawning sidecar: {}", sidecar_path.display());

    let log_path = get_backend_log_path();
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let open_log_stdio = || -> (std::process::Stdio, std::process::Stdio) {
        if let Ok(out_file) = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
        {
            if let Ok(err_file) = out_file.try_clone() {
                return (
                    std::process::Stdio::from(out_file),
                    std::process::Stdio::from(err_file),
                );
            }
        }
        (std::process::Stdio::null(), std::process::Stdio::null())
    };
    let (stdout_cfg, stderr_cfg) = open_log_stdio();

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut cmd = std::process::Command::new(&sidecar_path);
        cmd.arg("run");
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(stdout_cfg);
        cmd.stderr(stderr_cfg);
        cmd.creation_flags(CREATE_NO_WINDOW);

        match cmd.spawn() {
            Ok(child) => {
                let job = WINDOWS_JOB.get_or_init(|| win_job::WindowsJob::create());
                if let Some(j) = job.as_ref() {
                    j.assign(child.as_raw_handle() as *mut std::ffi::c_void);
                }
                if let Ok(mut lock) = SIDECAR_CHILD.lock() {
                    *lock = Some(child);
                }
                if let Ok(mut started) = SIDECAR_STARTED_AT.lock() {
                    *started = Some(Instant::now());
                }
            }
            Err(e) => {
                set_sidecar_error(Some(format!("Failed to launch backend engine: {e}")));
                eprintln!("Failed to spawn sidecar binary: {e}");
            }
        }
    }

    #[cfg(not(windows))]
    {
        let mut cmd = std::process::Command::new(&sidecar_path);
        cmd.arg("run");
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(stdout_cfg);
        cmd.stderr(stderr_cfg);
        match cmd.spawn() {
            Ok(child) => {
                if let Ok(mut lock) = SIDECAR_CHILD.lock() {
                    *lock = Some(child);
                }
                if let Ok(mut started) = SIDECAR_STARTED_AT.lock() {
                    *started = Some(Instant::now());
                }
            }
            Err(e) => {
                set_sidecar_error(Some(format!("Failed to launch backend engine: {e}")));
            }
        }
    }
}

fn wait_for_bridge_ready(timeout_duration: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout_duration {
        if is_bridge_healthy() {
            set_sidecar_error(None);
            return true;
        }
        if let Ok(mut lock) = SIDECAR_CHILD.lock() {
            if let Some(child) = lock.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    let tail = read_backend_log_tail(3);
                    let msg = if tail.is_empty() {
                        format!("Backend exited unexpectedly (status: {status}).")
                    } else {
                        format!("Backend exited ({status}): {tail}")
                    };
                    set_sidecar_error(Some(msg));
                    *lock = None;
                    return false;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    false
}

#[derive(Debug, Clone, Serialize)]
pub struct BackendDiagnostics {
    pub healthy: bool,
    pub sidecar_found: bool,
    pub last_error: Option<String>,
    pub log_tail: String,
}

#[tauri::command]
fn get_backend_diagnostics() -> BackendDiagnostics {
    let healthy = is_bridge_healthy();
    if !healthy {
        if let Ok(mut lock) = SIDECAR_CHILD.lock() {
            if let Some(child) = lock.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    let tail = read_backend_log_tail(3);
                    let msg = if tail.is_empty() {
                        format!("Backend exited unexpectedly (status: {status}).")
                    } else {
                        format!("Backend exited ({status}): {tail}")
                    };
                    set_sidecar_error(Some(msg));
                    *lock = None;
                }
            }
        }
    } else {
        set_sidecar_error(None);
    }
    let last_error = SIDECAR_LAST_ERROR.lock().ok().and_then(|g| g.clone());
    BackendDiagnostics {
        healthy,
        sidecar_found: find_sidecar_binary().is_some(),
        last_error,
        log_tail: read_backend_log_tail(4),
    }
}

#[tauri::command]
async fn restart_sidecar() -> BackendDiagnostics {
    tauri::async_runtime::spawn_blocking(|| {
        if !is_bridge_healthy() {
            let still_booting = SIDECAR_CHILD
                .lock()
                .ok()
                .and_then(|mut slot| {
                    slot.as_mut().map(|c| matches!(c.try_wait(), Ok(None)))
                })
                .unwrap_or(false)
                && SIDECAR_STARTED_AT
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .map(|t| t.elapsed() < Duration::from_secs(30))
                    .unwrap_or(false);
            if !still_booting {
                terminate_sidecar();
                spawn_sidecar_if_needed();
            }
            let _ = wait_for_bridge_ready(Duration::from_secs(15));
        }
        get_backend_diagnostics()
    })
    .await
    .unwrap_or_else(|_| get_backend_diagnostics())
}

fn terminate_sidecar() {
    if let Ok(mut started) = SIDECAR_STARTED_AT.lock() {
        *started = None;
    }

    if let Ok(mut lock) = SIDECAR_CHILD.lock() {
        if let Some(mut child) = lock.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_sidecar_exit() {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        let running = SIDECAR_CHILD.lock().ok().and_then(|mut slot| {
            slot.as_mut().map(|child| matches!(child.try_wait(), Ok(None)))
        }).unwrap_or(false);
        if !running { return; }
        std::thread::sleep(Duration::from_millis(80));
    }
    terminate_sidecar();
}

fn quit_application(app: &AppHandle) {
    EXIT_REQUESTED.store(true, Ordering::SeqCst);
    TRAY_MOVE_REQUESTED.store(false, Ordering::SeqCst);

    let bridge_cfg = get_bridge_config().ok();
    let app_handle = app.clone();

    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        if let Some(popup) = app_handle.get_webview_window("tray_popup") {
            let _ = popup.hide();
        }
        if let Some(win) = app_handle.get_webview_window("main") {
            let _ = win.hide();
        }
        if let Some(cfg) = bridge_cfg {
            let client = reqwest::Client::new();
            let url = format!("http://{}:{}/shutdown", cfg.host, cfg.port);
            tauri::async_runtime::block_on(async {
                let _ = client
                    .post(&url)
                    .header("X-Bridge-Token", cfg.token)
                    .timeout(Duration::from_secs(8))
                    .send()
                    .await;
            });
        }
        wait_for_sidecar_exit();
        app_handle.exit(0);
    });
}

/// Launches a downloaded Windows update installer outside the sidecar Job Object
/// and cleanly shuts down ORBIT + sidecar so NSIS never hits a running-process lock
/// or gets terminated when the Job Object closes.
#[tauri::command]
async fn launch_update_installer(app: AppHandle, installer_path: String) -> Result<(), String> {
    let updates_dir = get_bridge_path()
        .parent()
        .map(|p| p.join("updates"))
        .ok_or_else(|| "Could not resolve ORBIT updates directory".to_string())?;

    let canon_updates = fs::canonicalize(&updates_dir)
        .map_err(|e| format!("Updates directory unavailable: {e}"))?;
    let canon_target = fs::canonicalize(&installer_path)
        .map_err(|e| format!("Installer file not found: {e}"))?;

    if !canon_target.is_file() || !canon_target.starts_with(&canon_updates) {
        return Err("Installer path is outside ORBIT updates directory".to_string());
    }

    let ext = canon_target
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext != "exe" && ext != "msi" {
        return Err(format!("Unsupported installer format: .{ext}"));
    }

    let cfg = get_bridge_config()?;
    let verified_path = reqwest::Client::new()
        .get(format!("http://{}:{}/updates/verified-path", cfg.host, cfg.port))
        .header("X-Bridge-Token", &cfg.token)
        .timeout(Duration::from_secs(15))
        .send().await.map_err(|e| e.to_string())?
        .error_for_status().map_err(|_| "Installer verification failed".to_string())?
        .json::<String>().await.map_err(|e| e.to_string())?;
    if fs::canonicalize(verified_path).map_err(|e| e.to_string())? != canon_target {
        return Err("The selected installer no longer matches the current release".to_string());
    }

    // Strip Win32 extended-length prefix (\\?\) so NSIS / msiexec accept the path cleanly
    let launch_path = canon_target
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .map(PathBuf::from)
        .unwrap_or(canon_target);

    EXIT_REQUESTED.store(true, Ordering::SeqCst);

    let app_handle = app.clone();

    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        if let Some(popup) = app_handle.get_webview_window("tray_popup") {
            let _ = popup.hide();
        }
        if let Some(win) = app_handle.get_webview_window("main") {
            let _ = win.hide();
        }
        // 1. Gracefully stop backend & sidecar BEFORE launching NSIS so zero files are locked
        let client = reqwest::Client::new();
        let url = format!("http://{}:{}/shutdown", cfg.host, cfg.port);
        tauri::async_runtime::block_on(async {
            let _ = client.post(&url)
                .header("X-Bridge-Token", cfg.token)
                .timeout(Duration::from_secs(8))
                .send().await;
        });
        for _ in 0..15 {
            if !is_bridge_healthy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        wait_for_sidecar_exit();

        // 2. Spawn installer completely detached from orbit.exe (outside WINDOWS_JOB)
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

            let spawned = if ext == "msi" {
                std::process::Command::new("msiexec")
                    .arg("/i")
                    .arg(&launch_path)
                    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                    .spawn()
            } else {
                // /P = passive progress UI, /UPDATE = overwrite in-place without uninstalling, /R = relaunch ORBIT
                std::process::Command::new(&launch_path)
                    .args(["/P", "/UPDATE", "/R"])
                    .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
                    .spawn()
            };

            if spawned.is_err() {
                // Fallback via Win32 ShellExecuteW (no cmd.exe shell parsing of &, %, ^)
                use std::ffi::OsStr;
                use std::os::windows::ffi::OsStrExt;

                #[link(name = "shell32")]
                extern "system" {
                    fn ShellExecuteW(
                        hwnd: *mut std::ffi::c_void,
                        lp_operation: *const u16,
                        lp_file: *const u16,
                        lp_parameters: *const u16,
                        lp_directory: *const u16,
                        n_show_cmd: i32,
                    ) -> isize;
                }

                fn to_wide_null(s: &OsStr) -> Vec<u16> {
                    s.encode_wide().chain(std::iter::once(0)).collect()
                }

                const SW_SHOWNORMAL: i32 = 1;
                if ext == "msi" {
                    let op = to_wide_null(OsStr::new("open"));
                    let file = to_wide_null(OsStr::new("msiexec.exe"));
                    let params_str = format!("/i \"{}\"", launch_path.display());
                    let params = to_wide_null(OsStr::new(&params_str));
                    unsafe {
                        let _ = ShellExecuteW(
                            std::ptr::null_mut(),
                            op.as_ptr(),
                            file.as_ptr(),
                            params.as_ptr(),
                            std::ptr::null(),
                            SW_SHOWNORMAL,
                        );
                    }
                } else {
                    let op_runas = to_wide_null(OsStr::new("runas"));
                    let op_open = to_wide_null(OsStr::new("open"));
                    let file = to_wide_null(launch_path.as_os_str());
                    let params = to_wide_null(OsStr::new("/P /UPDATE /R"));
                    unsafe {
                        let res = ShellExecuteW(
                            std::ptr::null_mut(),
                            op_runas.as_ptr(),
                            file.as_ptr(),
                            params.as_ptr(),
                            std::ptr::null(),
                            SW_SHOWNORMAL,
                        );
                        if res <= 32 {
                            let _ = ShellExecuteW(
                                std::ptr::null_mut(),
                                op_open.as_ptr(),
                                file.as_ptr(),
                                params.as_ptr(),
                                std::ptr::null(),
                                SW_SHOWNORMAL,
                            );
                        }
                    }
                }
            }
        }

        // 3. Exit orbit.exe immediately so NSIS finds zero running ORBIT processes
        app_handle.exit(0);
    });

    Ok(())
}

fn attach_window_close_handler(window: &WebviewWindow) {
    let app = window.app_handle().clone();
    let win_clone = window.clone();
    window.on_window_event(move |event| {
        match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                if !should_close_to_tray() {
                    api.prevent_close();
                    quit_application(&app);
                }
            }
            tauri::WindowEvent::Focused(false) => {
                // Keep pinned Dynamic Island fixed at top across Alt+Tab / app switching
                if ISLAND_ACTIVE.load(Ordering::SeqCst) && ISLAND_PINNED.load(Ordering::SeqCst) {
                    if win_clone.is_minimized().unwrap_or(false) {
                        let _ = win_clone.unminimize();
                    }
                    enforce_topmost(&win_clone, true);
                }
            }
            _ => {}
        }
    });
}

pub fn ensure_main_window(app: &AppHandle) {
    hide_tray_popup(app, false);
    if let Some(main_win) = app.get_webview_window("main") {
        let _ = main_win.unminimize();
        let _ = main_win.show();
        focus_window_foreground(&main_win);
        return;
    }

    ISLAND_ACTIVE.store(false, Ordering::SeqCst);

    let builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
        .title("ORBIT")
        .inner_size(1120.0, 700.0)
        .min_inner_size(380.0, 320.0)
        .resizable(true)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .additional_browser_args(LOW_MEM_BROWSER_ARGS);

    match builder.build() {
        Ok(win) => {
            disable_window_transitions(&win);
            attach_window_close_handler(&win);
            let _ = win.show();
            focus_window_foreground(&win);
        }
        Err(e) => {
            eprintln!("Failed to recreate main window: {e}");
        }
    }
}

fn start_tray_tooltip_sync(app: AppHandle) {
    std::thread::spawn(move || {
        let client = reqwest::Client::new();
        let mut cached_cfg: Option<BridgeConfig> = None;
        let mut last_tooltip = String::from("ORBIT");
        let mut poll_interval = Duration::from_millis(2500);

        while !EXIT_REQUESTED.load(Ordering::Relaxed) {
            std::thread::sleep(poll_interval);
            if EXIT_REQUESTED.load(Ordering::Relaxed) {
                break;
            }
            if cached_cfg.is_none() {
                cached_cfg = get_bridge_config().ok();
            }
            let Some(cfg) = cached_cfg.clone() else {
                poll_interval = Duration::from_secs(5);
                continue;
            };

            let url = format!("http://{}:{}/player/state", cfg.host, cfg.port);
            let client_ref = &client;
            let result = tauri::async_runtime::block_on(async move {
                let res = client_ref
                    .get(&url)
                    .header("X-Bridge-Token", &cfg.token)
                    .timeout(Duration::from_millis(800))
                    .send()
                    .await
                    .ok()?;
                if !res.status().is_success() {
                    return None;
                }
                res.json::<serde_json::Value>().await.ok()
            });

            let Some(json) = result else {
                // Invalidate cached bridge.json on connection/auth error so next cycle reloads
                cached_cfg = None;
                poll_interval = Duration::from_secs(5);
                continue;
            };

            let state = json.get("state").and_then(|s| s.as_str()).unwrap_or("stopped");
            poll_interval = if state == "playing" || state == "buffering" {
                Duration::from_millis(2500)
            } else {
                Duration::from_secs(12)
            };

            let tooltip = if let Some(track) = json.get("current_track").and_then(|t| t.as_object()) {
                let title = track.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                let artist = track.get("artist").and_then(|v| v.as_str()).unwrap_or("").trim();
                match (title.is_empty(), artist.is_empty()) {
                    (false, false) => format!("ORBIT • {title} • {artist}"),
                    (false, true) => format!("ORBIT • {title}"),
                    _ => "ORBIT".to_string(),
                }
            } else {
                "ORBIT".to_string()
            };

            if tooltip != last_tooltip {
                if let Some(tray) = app.tray_by_id("orbit_tray") {
                    let _ = tray.set_tooltip(Some(tooltip.clone()));
                }
                last_tooltip = tooltip;
            }
        }
    });
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            ensure_main_window(app);
        }))
        .setup(|app| {
            // Spawn sidecar silently if not already running
            spawn_sidecar_if_needed();

            // Surface main window immediately without blocking UI thread on sidecar startup
            if let Some(main_win) = app.get_webview_window("main") {
                disable_window_transitions(&main_win);
                attach_window_close_handler(&main_win);
                let _ = main_win.show();
                let _ = main_win.set_focus();
            }

            // Monitor bridge readiness off the main thread and notify the frontend when ready
            let ready_handle = app.handle().clone();
            std::thread::spawn(move || {
                let ready = wait_for_bridge_ready(Duration::from_secs(12));
                let _ = ready_handle.emit("orbit://bridge-ready", ready);
            });

            // Create Windows System Tray (Left-click opens ORBIT; Right-click opens custom Art-Card popup)
            let tray_icon = app
                .default_window_icon()
                .cloned()
                .or_else(|| tauri::image::Image::from_bytes(include_bytes!("../icons/icon.ico")).ok())
                .expect("failed to load app icon for tray");

            let _tray = TrayIconBuilder::with_id("orbit_tray")
                .icon(tray_icon)
                .tooltip("ORBIT")
                .on_tray_icon_event(|tray, event| {
                    match event {
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                        | TrayIconEvent::DoubleClick {
                            button: MouseButton::Left,
                            ..
                        } => {
                            let app = tray.app_handle();
                            ensure_main_window(app);
                        }
                        TrayIconEvent::Click {
                            button: MouseButton::Right,
                            button_state: MouseButtonState::Up,
                            position,
                            ..
                        } => {
                            let app = tray.app_handle();
                            toggle_tray_popup(
                                app,
                                position.x.round() as i32,
                                position.y.round() as i32,
                            );
                        }
                        _ => {}
                    }
                })
                .build(app)?;

            // Start live tray tooltip sync
            start_tray_tooltip_sync(app.handle().clone());

            // Trim initial cold startup pages once WebView2 settles (~6s after launch)
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(6));
                spawn_memory_trim();
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_bridge_config,
            trim_process_memory,
            show_main_window,
            enter_dynamic_island,
            resize_dynamic_island,
            set_island_pinned,
            exit_dynamic_island,
            close_to_tray,
            hide_tray_popup_cmd,
            open_main_from_tray,
            minimize_app_to_tray,
            open_island_from_tray,
            consume_pending_enter_island,
            quit_from_tray,
            launch_update_installer,
            get_backend_diagnostics,
            restart_sidecar
        ])
        .build(tauri::generate_context!())
        .expect("error while building metrolite application")
        .run(|app_handle, event| {
            match event {
                tauri::RunEvent::WindowEvent {
                    label,
                    event: tauri::WindowEvent::Destroyed,
                    ..
                } => {
                    if label == "main" {
                        ISLAND_ACTIVE.store(false, Ordering::SeqCst);
                        if let Some(popup) = app_handle.get_webview_window("tray_popup") {
                            if !popup.is_visible().unwrap_or(false) {
                                let _ = popup.destroy();
                            }
                        }
                        spawn_memory_trim();
                    } else if label == "tray_popup" {
                        spawn_memory_trim();
                    }
                }
                tauri::RunEvent::ExitRequested { api, .. } => {
                    let tray_move = TRAY_MOVE_REQUESTED.swap(false, Ordering::SeqCst);
                    if (should_close_to_tray() || tray_move)
                        && !EXIT_REQUESTED.load(Ordering::SeqCst)
                    {
                        api.prevent_exit();
                        spawn_memory_trim();
                    }
                }
                tauri::RunEvent::Exit => {
                    terminate_sidecar();
                }
                _ => {}
            }
        });
}

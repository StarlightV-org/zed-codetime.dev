use std::{
    collections::HashMap,
    env, fs,
    io,
    path::PathBuf,
    process::Command as StdCommand,
    sync::{Arc, Weak},
    time::{SystemTime, UNIX_EPOCH},
};

use arc_swap::ArcSwap;
use chrono::{DateTime, Local, Timelike};
use clap::Parser;
use os_info;
use rand::Rng;
use reqwest::Client;
#[cfg(windows)]
use resvg::{tiny_skia, usvg};
use serde::Serialize;
use serde_json::Value;
use tokio::{sync::Mutex, time};
use tower_lsp::{jsonrpc, lsp_types::*, Client as LspClient, LanguageServer, LspService, Server};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BeginPaint, CreateBitmap, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
        SetBkMode, SetTextColor, DT_LEFT, DT_SINGLELINE, DT_VCENTER, HBITMAP, PAINTSTRUCT, TRANSPARENT,
    },
    System::Threading::CreateMutexW,
    UI::{
        Shell::{ShellExecuteW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW},
        WindowsAndMessaging::{
            AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
            DestroyIcon, DestroyMenu, DispatchMessageW, GetCursorPos, GetMessageW, PostQuitMessage,
            RegisterClassW, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, TrackPopupMenu,
            TranslateMessage, GetWindowRect, KillTimer, LoadCursorW, SetCursor, CS_HREDRAW, CS_VREDRAW,
            CW_USEDEFAULT, HICON, HMENU, ICONINFO, IDC_ARROW, MSG, SW_HIDE, SW_SHOWNOACTIVATE,
            SWP_NOACTIVATE, SWP_SHOWWINDOW,
            TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, WM_COMMAND, WM_DESTROY, WM_LBUTTONUP,
            WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WM_USER, WNDCLASSW,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP,
        },
    },
};

#[cfg(windows)]
const TRAY_MUTEX_NAME: &str = "Global\\CodeTimeZedLspTrayMutex";
#[cfg(windows)]
const TRAY_WINDOW_CLASS: &str = "CodeTimeZedTrayWindowClass";
#[cfg(windows)]
const TRAY_WINDOW_TITLE: &str = "CodeTime Zed Tray";
#[cfg(windows)]
const TRAY_MESSAGE_ID: u32 = WM_USER + 1;
#[cfg(windows)]
const POPUP_WINDOW_CLASS: &str = "CodeTimeZedPopupWindowClass";
#[cfg(windows)]
const TRAY_MENU_SHOW_ID: usize = 1001;
#[cfg(windows)]
const TRAY_MENU_EXIT_ID: usize = 1002;
#[cfg(windows)]
const POPUP_WIDTH: i32 = 320;
#[cfg(windows)]
const POPUP_MIN_HEIGHT: i32 = 170;
#[cfg(windows)]
const BUTTON_LEFT: i32 = 14;
#[cfg(windows)]
const BUTTON_PADDING_BOTTOM: i32 = 14;
#[cfg(windows)]
const BUTTON_WIDTH: i32 = 292;
#[cfg(windows)]
const BUTTON_HEIGHT: i32 = 28;
#[cfg(windows)]
const DASHBOARD_URL: &str = "https://codetime.dev/en/dashboard";
#[cfg(windows)]
const TRAY_ICON_SIZE: u32 = 16;
#[cfg(windows)]
const POPUP_HIDE_TIMER_ID: usize = 42;
#[cfg(windows)]
const POPUP_HIDE_TIMEOUT_MS: u64 = 500;
#[cfg(windows)]
const POPUP_TIMER_INTERVAL_MS: u32 = 200;
#[cfg(windows)]
const TRAY_HOVER_RADIUS_PX: i32 = 14;

#[cfg(windows)]
static mut POPUP_HWND: HWND = std::ptr::null_mut();
#[cfg(windows)]
static mut TRAY_ICON_HANDLE: HICON = std::ptr::null_mut();
#[cfg(windows)]
static mut POPUP_VISIBLE: bool = false;
#[cfg(windows)]
static mut LAST_HOVER_MS: u64 = 0;
#[cfg(windows)]
static mut POPUP_ANCHOR: POINT = POINT { x: 0, y: 0 };

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct TrayState {
    today_minutes: u64,
    updated_unix_ms: u64,
    processes: HashMap<u32, TrayProcessState>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
struct TrayProcessState {
    project: String,
    last_seen_unix_ms: u64,
}

impl Default for TrayState {
    fn default() -> Self {
        Self {
            today_minutes: 0,
            updated_unix_ms: 0,
            processes: HashMap::new(),
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn tray_state_file() -> PathBuf {
    env::temp_dir().join("codetime-zed-tray-state.json")
}

fn read_tray_state() -> TrayState {
    fs::read_to_string(tray_state_file())
        .ok()
        .and_then(|s| serde_json::from_str::<TrayState>(&s).ok())
        .unwrap_or_default()
}

fn write_tray_state(state: &TrayState) -> io::Result<()> {
    let body = serde_json::to_string(state)?;
    fs::write(tray_state_file(), body)
}

fn update_tray_process(project: String) {
    let now = now_unix_ms();
    let mut state = read_tray_state();
    state.updated_unix_ms = now;
    state.processes.insert(
        std::process::id(),
        TrayProcessState {
            project,
            last_seen_unix_ms: now,
        },
    );
    let _ = write_tray_state(&state);
}

fn remove_tray_process() {
    let mut state = read_tray_state();
    state.processes.remove(&std::process::id());
    state.updated_unix_ms = now_unix_ms();
    let _ = write_tray_state(&state);
}

fn active_projects(state: &TrayState) -> Vec<String> {
    const STALE_MS: u64 = 120_000;
    let now = now_unix_ms();
    let mut names: Vec<String> = state
        .processes
        .values()
        .filter(|entry| now.saturating_sub(entry.last_seen_unix_ms) <= STALE_MS)
        .map(|entry| entry.project.clone())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(windows)]
fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn fill_wide_buf(dst: &mut [u16], src: &str) {
    let mut encoded = src.encode_utf16();
    let len = dst.len().saturating_sub(1);
    for (i, c) in (&mut encoded).take(len).enumerate() {
        dst[i] = c;
    }
}

#[cfg(windows)]
fn make_tray_tooltip() -> [u16; 128] {
    let mut tip = [0u16; 128];
    fill_wide_buf(&mut tip, "CodeTime for Zed");
    tip
}

#[cfg(windows)]
fn dashboard_url_wide() -> Vec<u16> {
    to_wide(DASHBOARD_URL)
}

#[cfg(windows)]
fn open_dashboard() {
    let op = to_wide("open");
    let url = dashboard_url_wide();
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            op.as_ptr(),
            url.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNOACTIVATE,
        );
    }
}

#[cfg(windows)]
fn popup_button_rect() -> RECT {
    let state = read_tray_state();
    let projects = active_projects(&state);
    let project_rows = if projects.is_empty() { 1 } else { projects.len() as i32 };
    let popup_height = popup_height_for_projects(project_rows);
    let button_top = popup_height - BUTTON_HEIGHT - BUTTON_PADDING_BOTTOM;
    RECT {
        left: BUTTON_LEFT,
        top: button_top,
        right: BUTTON_LEFT + BUTTON_WIDTH,
        bottom: button_top + BUTTON_HEIGHT,
    }
}

#[cfg(windows)]
fn point_in_rect(x: i32, y: i32, rect: RECT) -> bool {
    x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom
}

#[cfg(windows)]
unsafe fn mark_hover() {
    LAST_HOVER_MS = now_unix_ms();
}

#[cfg(windows)]
unsafe fn cursor_inside_popup() -> bool {
    if POPUP_HWND.is_null() || !POPUP_VISIBLE {
        return false;
    }
    let mut cursor = POINT { x: 0, y: 0 };
    GetCursorPos(&mut cursor);
    let mut rect: RECT = std::mem::zeroed();
    if GetWindowRect(POPUP_HWND, &mut rect) == 0 {
        return false;
    }
    cursor.x >= rect.left && cursor.x <= rect.right && cursor.y >= rect.top && cursor.y <= rect.bottom
}

#[cfg(windows)]
unsafe fn cursor_over_tray_anchor() -> bool {
    let mut cursor = POINT { x: 0, y: 0 };
    GetCursorPos(&mut cursor);
    let left = POPUP_ANCHOR.x - TRAY_HOVER_RADIUS_PX;
    let right = POPUP_ANCHOR.x + TRAY_HOVER_RADIUS_PX;
    let top = POPUP_ANCHOR.y - TRAY_HOVER_RADIUS_PX;
    let bottom = POPUP_ANCHOR.y + TRAY_HOVER_RADIUS_PX;
    cursor.x >= left && cursor.x <= right && cursor.y >= top && cursor.y <= bottom
}

#[cfg(windows)]
unsafe fn draw_popup(hwnd: HWND) {
    let state = read_tray_state();
    let projects = active_projects(&state);
    let project_rows = if projects.is_empty() { 1 } else { projects.len() as i32 };
    let popup_height = popup_height_for_projects(project_rows);
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_null() {
        return;
    }

    let client = RECT {
        left: 0,
        top: 0,
        right: POPUP_WIDTH,
        bottom: popup_height,
    };
    let background = CreateSolidBrush(0x00151515u32);
    FillRect(hdc, &client, background);
    DeleteObject(background as _);

    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, 0x00F2F2F2u32);

    let title = to_wide("CodeTime");
    let mut title_rect = RECT {
        left: 16,
        top: 12,
        right: POPUP_WIDTH - 16,
        bottom: 36,
    };
    DrawTextW(
        hdc,
        title.as_ptr(),
        -1,
        &mut title_rect,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    let today_text = to_wide(&format!("Today: {}", format_duration(state.today_minutes)));
    let mut today_rect = RECT {
        left: 16,
        top: 40,
        right: POPUP_WIDTH - 16,
        bottom: 60,
    };
    DrawTextW(
        hdc,
        today_text.as_ptr(),
        -1,
        &mut today_rect,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER,
    );

    let projects_text = if projects.is_empty() {
        "Projects: none".to_string()
    } else {
        format!("Projects:\n- {}", projects.join("\n- "))
    };
    let project_text = to_wide(&projects_text);
    let mut project_rect = RECT {
        left: 16,
        top: 62,
        right: POPUP_WIDTH - 16,
        bottom: popup_height - BUTTON_HEIGHT - BUTTON_PADDING_BOTTOM - 8,
    };
    DrawTextW(
        hdc,
        project_text.as_ptr(),
        -1,
        &mut project_rect,
        DT_LEFT,
    );

    let mut button = popup_button_rect();
    let button_brush = CreateSolidBrush(0x002A7FFFu32);
    FillRect(hdc, &button, button_brush);
    DeleteObject(button_brush as _);

    let button_text = to_wide("Open Dashboard");
    SetTextColor(hdc, 0x00FFFFFFu32);
    DrawTextW(
        hdc,
        button_text.as_ptr(),
        -1,
        &mut button,
        DT_SINGLELINE | DT_VCENTER | DT_LEFT,
    );

    EndPaint(hwnd, &ps);
}

#[cfg(windows)]
fn show_tray_popup(anchor: POINT) {
    unsafe {
        if POPUP_HWND.is_null() {
            return;
        }
        mark_hover();
        if POPUP_VISIBLE {
            return;
        }
        if !POPUP_VISIBLE {
            POPUP_ANCHOR = anchor;
            let state = read_tray_state();
            let projects = active_projects(&state);
            let project_rows = if projects.is_empty() { 1 } else { projects.len() as i32 };
            let popup_height = popup_height_for_projects(project_rows);
            let x = (POPUP_ANCHOR.x - POPUP_WIDTH + 24).max(0);
            let y = (POPUP_ANCHOR.y - popup_height - 10).max(0);
            SetWindowPos(
                POPUP_HWND,
                std::ptr::null_mut(),
                x,
                y,
                POPUP_WIDTH,
                popup_height,
                SWP_SHOWWINDOW | SWP_NOACTIVATE,
            );
        }
        ShowWindow(POPUP_HWND, SW_SHOWNOACTIVATE);
        POPUP_VISIBLE = true;
    }
}

#[cfg(windows)]
fn hide_popup() {
    unsafe {
        if POPUP_HWND.is_null() || !POPUP_VISIBLE {
            return;
        }
        ShowWindow(POPUP_HWND, SW_HIDE);
        POPUP_VISIBLE = false;
    }
}

#[cfg(windows)]
fn popup_height_for_projects(project_rows: i32) -> i32 {
    let rows = project_rows.max(1);
    let content = 62 + rows * 18 + 12 + BUTTON_HEIGHT + BUTTON_PADDING_BOTTOM;
    POPUP_MIN_HEIGHT.max(content)
}

#[cfg(windows)]
fn try_start_windows_tray() {
    let mutex_name = to_wide(TRAY_MUTEX_NAME);
    let mutex = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
    if mutex.is_null() {
        return;
    }
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return;
    }
    std::thread::spawn(move || {
        run_windows_tray_loop();
    });
}

#[cfg(windows)]
fn load_svg_icon() -> Option<HICON> {
    let icon_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("icon.svg");
    let svg_data = fs::read(icon_path).ok()?;
    let options = usvg::Options::default();
    let tree = usvg::Tree::from_data(&svg_data, &options).ok()?;
    let size = tree.size();
    let mut pixmap = tiny_skia::Pixmap::new(TRAY_ICON_SIZE, TRAY_ICON_SIZE)?;
    let scale_x = TRAY_ICON_SIZE as f32 / size.width();
    let scale_y = TRAY_ICON_SIZE as f32 / size.height();
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale_x, scale_y),
        &mut pixmap.as_mut(),
    );

    let color: HBITMAP = unsafe {
        CreateBitmap(
            TRAY_ICON_SIZE as i32,
            TRAY_ICON_SIZE as i32,
            1,
            32,
            pixmap.data().as_ptr() as *const _,
        )
    };
    if color.is_null() {
        return None;
    }
    let mask_bits = vec![0u8; ((TRAY_ICON_SIZE as usize + 31) / 32) * 4 * TRAY_ICON_SIZE as usize];
    let mask: HBITMAP = unsafe {
        CreateBitmap(
            TRAY_ICON_SIZE as i32,
            TRAY_ICON_SIZE as i32,
            1,
            1,
            mask_bits.as_ptr() as *const _,
        )
    };
    if mask.is_null() {
        unsafe {
            DeleteObject(color as _);
        }
        return None;
    }

    let mut icon_info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let hicon = unsafe { CreateIconIndirect(&mut icon_info) };
    unsafe {
        DeleteObject(color as _);
        DeleteObject(mask as _);
    }
    if hicon.is_null() { None } else { Some(hicon) }
}

#[cfg(windows)]
unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        TRAY_MESSAGE_ID => {
            let event = lparam as u32;
            if event == WM_LBUTTONUP || event == WM_MOUSEMOVE {
                let mut point = POINT { x: 0, y: 0 };
                GetCursorPos(&mut point);
                show_tray_popup(point);
                return 0;
            }
            if event == WM_RBUTTONUP {
                let menu = CreatePopupMenu();
                if !menu.is_null() {
                    let show_txt = to_wide("Show CodeTime");
                    let exit_txt = to_wide("Exit tray");
                    AppendMenuW(menu, 0x0000_0000, TRAY_MENU_SHOW_ID, show_txt.as_ptr());
                    AppendMenuW(menu, 0x0000_0000, TRAY_MENU_EXIT_ID, exit_txt.as_ptr());
                    let mut point = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut point);
                    SetForegroundWindow(hwnd);
                    let cmd = TrackPopupMenu(
                        menu,
                        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                        point.x,
                        point.y,
                        0,
                        hwnd,
                        std::ptr::null(),
                    );
                    if cmd == TRAY_MENU_SHOW_ID as i32 {
                        let mut point = POINT { x: 0, y: 0 };
                        GetCursorPos(&mut point);
                        show_tray_popup(point);
                    } else if cmd == TRAY_MENU_EXIT_ID as i32 {
                        PostQuitMessage(0);
                    }
                    DestroyMenu(menu);
                }
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_COMMAND => {
            let cmd = (wparam & 0xFFFF) as usize;
            if cmd == TRAY_MENU_SHOW_ID {
                let mut point = POINT { x: 0, y: 0 };
                GetCursorPos(&mut point);
                show_tray_popup(point);
                return 0;
            }
            if cmd == TRAY_MENU_EXIT_ID {
                PostQuitMessage(0);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            if hwnd == POPUP_HWND {
                draw_popup(hwnd);
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            if hwnd == POPUP_HWND {
                mark_hover();
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONUP => {
            if hwnd == POPUP_HWND {
                let x = (lparam as i16) as i32;
                let y = ((lparam >> 16) as i16) as i32;
                if point_in_rect(x, y, popup_button_rect()) {
                    open_dashboard();
                }
                hide_popup();
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TIMER => {
            if hwnd != POPUP_HWND && wparam == POPUP_HIDE_TIMER_ID {
                let stale = now_unix_ms().saturating_sub(LAST_HOVER_MS) >= POPUP_HIDE_TIMEOUT_MS;
                if cursor_inside_popup() || cursor_over_tray_anchor() {
                    mark_hover();
                    return 0;
                }
                if POPUP_VISIBLE && stale {
                    hide_popup();
                }
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DESTROY => {
            KillTimer(hwnd, POPUP_HIDE_TIMER_ID);
            PostQuitMessage(0);
            0
        }
        WM_SETCURSOR => {
            SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_ARROW));
            1
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(windows)]
fn run_windows_tray_loop() {
    unsafe {
        let tray_class_name = to_wide(TRAY_WINDOW_CLASS);
        let tray_wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(tray_wnd_proc),
            lpszClassName: tray_class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        if RegisterClassW(&tray_wc) == 0 {
            return;
        }
        let popup_class_name = to_wide(POPUP_WINDOW_CLASS);
        let popup_wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(tray_wnd_proc),
            lpszClassName: popup_class_name.as_ptr(),
            ..std::mem::zeroed()
        };
        if RegisterClassW(&popup_wc) == 0 {
            return;
        }

        let title = to_wide(TRAY_WINDOW_TITLE);
        let hwnd = CreateWindowExW(
            0,
            tray_class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            std::ptr::null_mut(),
            HMENU::default(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        SetTimer(hwnd, POPUP_HIDE_TIMER_ID, POPUP_TIMER_INTERVAL_MS, None);
        let popup_title = to_wide("CodeTime Popup");
        POPUP_HWND = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            popup_class_name.as_ptr(),
            popup_title.as_ptr(),
            WS_POPUP,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            POPUP_WIDTH,
            POPUP_MIN_HEIGHT,
            hwnd,
            HMENU::default(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = TRAY_MESSAGE_ID;
        TRAY_ICON_HANDLE = load_svg_icon().unwrap_or(std::ptr::null_mut());
        if TRAY_ICON_HANDLE.is_null() {
            return;
        }
        nid.hIcon = TRAY_ICON_HANDLE;
        nid.szTip = make_tray_tooltip();

        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            return;
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        Shell_NotifyIconW(NIM_DELETE, &nid);
        if !TRAY_ICON_HANDLE.is_null() {
            DestroyIcon(TRAY_ICON_HANDLE);
            TRAY_ICON_HANDLE = std::ptr::null_mut();
        }
    }
}

// ── CLI ───────────────────────────────────────────────────────────────────────

#[derive(Parser, Debug)]
#[command(name = "codetime-lsp", version = env!("CARGO_PKG_VERSION"), about = "CodeTime language server for Zed")]
struct Args {
    #[arg(long, default_value = "https://api.codetime.dev")]
    server: String,
}

// ── Settings ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Settings {
    token: Option<String>,
    /// Where the token came from (for logging only, never logged itself).
    token_source: &'static str,
    server_entrypoint: String,
    /// Optional project name override (set via .zed/settings.json).
    project_name_override: Option<String>,
}

impl Settings {
    fn new(default_server: String) -> Self {
        let (token, token_source) = if let Ok(t) = env::var("CODETIME_TOKEN") {
            if !t.is_empty() {
                (Some(t), "CODETIME_TOKEN env var")
            } else {
                Self::from_file()
            }
        } else {
            Self::from_file()
        };

        Self {
            token,
            token_source,
            server_entrypoint: default_server,
            project_name_override: None,
        }
    }

    fn from_file() -> (Option<String>, &'static str) {
        for p in token_file_candidates() {
            if let Ok(s) = fs::read_to_string(&p) {
                let s = s.trim().to_string();
                if !s.is_empty() {
                    return (Some(s), "config file");
                }
            }
        }
        (None, "none")
    }
}

// ── Token helpers ─────────────────────────────────────────────────────────────

fn token_file_candidates() -> Vec<PathBuf> {
    let mut v = vec![];
    if let Some(cfg) = dirs::config_dir() {
        v.push(cfg.join("codetime").join("token"));
    }
    if let Some(home) = dirs::home_dir() {
        v.push(home.join(".codetime").join("token"));
    }
    v
}

fn mask_token(t: &str) -> String {
    if t.len() <= 8 {
        return "*".repeat(t.len());
    }
    format!("{}…{}", &t[..4], &t[t.len() - 4..])
}

// ── API payload ───────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EventPayload {
    project: String,
    language: String,
    relative_file: String,
    absolute_file: String,
    editor: String,
    platform: String,
    event_time: u64,
    event_type: String,
    platform_arch: String,
    git_origin: String,
    git_branch: String,
    operation_type: String,
}

// ── Debounce state ────────────────────────────────────────────────────────────

struct CurrentFile {
    uri: String,
    timestamp: DateTime<Local>,
}

// ── Server struct ─────────────────────────────────────────────────────────────

struct CodetimeServer {
    lsp_client: LspClient,
    http_client: Client,
    settings: Arc<ArcSwap<Settings>>,
    current_file: Mutex<CurrentFile>,
    file_languages: Mutex<HashMap<String, String>>,
    project_root: ArcSwap<String>,
    project_name: ArcSwap<String>,
    /// Set in `main` via `Arc::new_cyclic` for the duration poll task.
    weak_self: Weak<CodetimeServer>,
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn platform_info() -> (String, String) {
    let info = os_info::get();

    let os_name = match info.os_type() {
        os_info::Type::Windows => {
            // Distinguish Windows 10 vs 11 by build number (>= 22000 = Win 11)
            let build = info
                .version()
                .to_string()
                .split('.')
                .nth(2)
                .and_then(|b| b.parse::<u32>().ok())
                .unwrap_or(0);
            if build >= 22000 {
                "Windows 11".to_string()
            } else {
                "Windows 10".to_string()
            }
        }
        os_info::Type::Macos => format!("macOS {}", info.version()),
        t => format!("{t} {}", info.version()),
    };

    // Match Node.js os.arch() naming convention used by the VS Code extension
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    };

    (os_name, arch.to_string())
}

fn git_run(args: &[&str], cwd: &str) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    StdCommand::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn git_origin(root: &str) -> String {
    git_run(&["remote", "get-url", "origin"], root)
}
fn git_branch(root: &str) -> String {
    git_run(&["rev-parse", "--abbrev-ref", "HEAD"], root)
}

fn operation_type(event_type: &str) -> &'static str {
    match event_type {
        "fileCreated" | "fileEdited" | "fileAddedLine" | "fileRemoved" | "fileSaved" => "write",
        _ => "read",
    }
}

fn relative_path(absolute: &str, root: &str) -> String {
    if root.is_empty() {
        return absolute.to_string();
    }
    let abs = absolute.replace('\\', "/");
    let root = root.trim_end_matches(['/', '\\']).replace('\\', "/");
    abs.strip_prefix(&root)
        .map(|r| r.trim_start_matches('/').to_string())
        .unwrap_or_else(|| absolute.to_string())
}

/// Map Zed LSP language IDs to the VS Code equivalents that codetime.dev expects.
/// Zed often uses short/extension-style IDs ("tsx", "jsx") while VS Code uses
/// descriptive names ("typescriptreact", "javascriptreact").
fn normalize_language(id: &str) -> String {
    match id {
        // TypeScript / JavaScript
        "tsx" => "typescriptreact",
        "jsx" => "javascriptreact",
        // Shell variants
        "bash" | "sh" | "zsh" => "shellscript",
        // C / C++
        "cpp" | "c++" => "cpp",
        // C#
        "csharp" | "c#" => "csharp",
        // Objective-C
        "objective-c" => "objective-c",
        "objective-cpp" => "objective-cpp",
        // Markup / data
        "html" | "htm" => "html",
        "markdown" | "md" => "markdown",
        "yml" => "yaml",
        // Docker
        "dockerfile" => "dockerfile",
        "docker-compose" => "dockercompose",
        // Ruby / Rails
        "rb" => "ruby",
        "erb" => "erb",
        // Python
        "py" => "python",
        // Rust
        "rs" => "rust",
        // Go
        "go" => "go",
        // Java / Kotlin
        "kt" | "kts" => "kotlin",
        // Swift
        "swift" => "swift",
        // PHP
        "php" => "php",
        // Terraform
        "tf" | "tfvars" => "terraform",
        // SQL
        "sql" => "sql",
        // Anything else: pass through as-is
        other => other,
    }
    .to_string()
}

fn url_to_path(url: &Url) -> String {
    url.to_file_path()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| url.path().to_string())
}

fn guess_language(path: &str) -> String {
    let ext = PathBuf::from(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "rs" => "Rust",
        "ts" => "TypeScript",
        "tsx" => "TSX",
        "js" | "jsx" => "JavaScript",
        "py" => "Python",
        "go" => "Go",
        "rb" => "Ruby",
        "java" => "Java",
        "cs" => "CSharp",
        "cpp" | "cc" | "cxx" => "C++",
        "c" | "h" => "C",
        "kt" | "kts" => "Kotlin",
        "swift" => "Swift",
        "php" => "PHP",
        "html" | "htm" => "HTML",
        "css" => "CSS",
        "scss" => "SCSS",
        "json" => "JSON",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        "md" => "Markdown",
        "sh" | "bash" | "zsh" => "Shell Script",
        "lua" => "Lua",
        "zig" => "Zig",
        "ex" | "exs" => "Elixir",
        "elm" => "Elm",
        "hs" => "Haskell",
        "ml" | "mli" => "OCaml",
        "dart" => "Dart",
        "vue" => "Vue.js",
        "svelte" => "Svelte",
        "nix" => "Nix",
        "tf" => "Terraform",
        "proto" => "Proto",
        "sql" => "SQL",
        "r" => "R",
        "scala" => "Scala",
        "clj" | "cljs" => "Clojure",
        "erl" | "hrl" => "Erlang",
        "fs" | "fsi" => "FSharp",
        "gleam" => "Gleam",
        "nim" => "Nim",
        "cr" => "Crystal",
        "d" => "D",
        "jl" => "Julia",
        "ps1" => "PowerShell",
        "xml" => "XML",
        _ => "unknown",
    }
    .to_string()
}

// ── Duration helpers ─────────────────────────────────────────────────────────

/// Minutes elapsed since local midnight — the "Today" window.
fn minutes_since_midnight() -> u64 {
    let now = Local::now();
    now.hour() as u64 * 60 + now.minute() as u64
}

/// Format a raw minute count into a human-readable English string.
/// e.g. 154 → "2 hours 34 minutes", 45 → "45 minutes", 0 → "< 1 minute"
fn format_duration(total_minutes: u64) -> String {
    let hours = total_minutes / 60;
    let mins = total_minutes % 60;
    match (hours, mins) {
        (0, 0) => "< 1 minute".to_string(),
        (0, m) => format!("{m} minute{}", if m == 1 { "" } else { "s" }),
        (h, 0) => format!("{h} hour{}", if h == 1 { "" } else { "s" }),
        (h, m) => format!(
            "{h} hour{} {m} minute{}",
            if h == 1 { "" } else { "s" },
            if m == 1 { "" } else { "s" },
        ),
    }
}

// ── Core event logic ──────────────────────────────────────────────────────────

impl CodetimeServer {
    async fn log(&self, level: MessageType, msg: impl Into<String>) {
        self.lsp_client.log_message(level, msg.into()).await;
    }

    /// Fetch today's coding time from the API and log it at INFO level.
    async fn fetch_and_log_duration(&self) {
        let settings = self.settings.load_full();

        let token = match &settings.token {
            Some(t) if !t.is_empty() => t.clone(),
            _ => return, // no token yet – silently skip
        };

        let today_minutes = minutes_since_midnight();
        let url = format!(
            "{}/v3/users/self/minutes?minutes={today_minutes}",
            settings.server_entrypoint
        );

        match self
            .http_client
            .get(&url)
            .bearer_auth(&token)
            .header("User-Agent", "CodeTime Client/Zed")
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                match resp.json::<serde_json::Value>().await {
                    Ok(body) => {
                        if let Some(mins) = body.get("minutes").and_then(|v| v.as_u64()) {
                            let project = self.project_name.load_full().as_ref().clone();
                            let mut tray = read_tray_state();
                            let now = now_unix_ms();
                            tray.today_minutes = mins;
                            tray.updated_unix_ms = now;
                            tray.processes.insert(
                                std::process::id(),
                                TrayProcessState {
                                    project,
                                    last_seen_unix_ms: now,
                                },
                            );
                            let _ = write_tray_state(&tray);
                            let text = format_duration(mins);
                            self.log(
                                MessageType::INFO,
                                format!("CodeTime today: {text}  ({mins} min)"),
                            )
                            .await;
                        }
                    }
                    Err(e) => {
                        self.log(
                            MessageType::WARNING,
                            format!("[duration] failed to parse response: {e}"),
                        )
                        .await;
                    }
                }
            }
            Ok(resp) if resp.status().as_u16() == 401 => {
                self.log(MessageType::WARNING, "[duration] 401 – token invalid")
                    .await;
            }
            Ok(resp) => {
                self.log(
                    MessageType::WARNING,
                    format!("[duration] API returned {}", resp.status()),
                )
                .await;
            }
            Err(e) => {
                self.log(
                    MessageType::WARNING,
                    format!("[duration] request failed: {e}"),
                )
                .await;
            }
        }
    }

    async fn handle_event(&self, url: &Url, language: Option<String>, event_type: &str) {
        let absolute_file = url_to_path(url);
        let is_write = matches!(
            event_type,
            "fileSaved" | "fileCreated" | "fileAddedLine" | "fileRemoved"
        );

        // ── Debounce ─────────────────────────────────────────────────────────
        const DEBOUNCE_SECS: i64 = 30;
        let should_send = {
            let cf = self.current_file.lock().await;
            let elapsed = (Local::now() - cf.timestamp).num_seconds();
            let same = absolute_file == cf.uri;

            if is_write {
                self.log(
                    MessageType::LOG,
                    format!("[debounce] SEND   event={event_type} reason=write"),
                )
                .await;
                true
            } else if !same {
                self.log(
                    MessageType::LOG,
                    format!("[debounce] SEND   event={event_type} reason=file_changed"),
                )
                .await;
                true
            } else if elapsed >= DEBOUNCE_SECS {
                self.log(MessageType::LOG,
                    format!("[debounce] SEND   event={event_type} reason=interval_elapsed elapsed={elapsed}s")).await;
                true
            } else if event_type == "fileEdited" && rand::thread_rng().gen_bool(0.10) {
                self.log(MessageType::LOG,
                    format!("[debounce] SEND   event={event_type} reason=random_sample elapsed={elapsed}s")).await;
                true
            } else {
                self.log(
                    MessageType::LOG,
                    format!(
                        "[debounce] SKIP   event={event_type} same_file={same} elapsed={elapsed}s"
                    ),
                )
                .await;
                false
            }
        };

        if !should_send {
            return;
        }

        // ── Update debounce state ────────────────────────────────────────────
        {
            let mut cf = self.current_file.lock().await;
            cf.uri = absolute_file.clone();
            cf.timestamp = Local::now();
        }

        // ── Language ─────────────────────────────────────────────────────────
        let lang = language
            .map(|l| normalize_language(&l)) // normalize whatever came from the caller
            .or_else(|| {
                // Synchronous try_lock – it's OK to fall through to the heuristic.
                // Values stored in the cache are already normalised.
                self.file_languages
                    .try_lock()
                    .ok()
                    .and_then(|m| m.get(&absolute_file).cloned())
            })
            .unwrap_or_else(|| guess_language(&absolute_file));

        // ── Settings / token ─────────────────────────────────────────────────
        let settings = self.settings.load_full();

        let token = match &settings.token {
            Some(t) if !t.is_empty() => t.clone(),
            _ => {
                self.log(MessageType::WARNING,
                    "CodeTime: no token – set CODETIME_TOKEN, add to lsp initialization_options, or write to ~/.config/codetime/token").await;
                return;
            }
        };

        // ── Build payload ────────────────────────────────────────────────────
        let root = self.project_root.load_full().as_ref().clone();
        // Use override from .zed/settings.json if set, otherwise fall back to
        // the folder name. Mirror VS Code by appending " (Workspace)".
        let base_name = settings
            .project_name_override
            .clone()
            .unwrap_or_else(|| self.project_name.load_full().as_ref().clone());
        let project = format!("{base_name}");
        let rel = relative_path(&absolute_file, &root);
        let origin = git_origin(&root);
        let branch = git_branch(&root);
        let (platform, platform_arch) = platform_info();
        let op_type = operation_type(event_type).to_string();
        let event_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        self.log(
            MessageType::LOG,
            format!("[git] origin={:?}  branch={:?}", origin, branch),
        )
        .await;

        let payload = EventPayload {
            project,
            language: lang,
            relative_file: rel.clone(),
            absolute_file,
            editor: "Zed".to_string(),
            platform,
            event_time,
            event_type: event_type.to_string(),
            platform_arch,
            git_origin: origin,
            git_branch: branch,
            operation_type: op_type,
        };

        // ── Log full payload ─────────────────────────────────────────────────
        let payload_json = serde_json::to_string_pretty(&payload)
            .unwrap_or_else(|e| format!("<serialisation error: {e}>"));
        self.log(
            MessageType::LOG,
            format!(
                "[http] POST {}/v3/users/event-log\n{payload_json}",
                settings.server_entrypoint
            ),
        )
        .await;

        // ── Send ─────────────────────────────────────────────────────────────
        let url_str = format!("{}/v3/users/event-log", settings.server_entrypoint);

        match self
            .http_client
            .post(&url_str)
            .bearer_auth(&token)
            .header("User-Agent", "CodeTime Client/Zed")
            .json(&payload)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                let body = resp
                    .text()
                    .await
                    .unwrap_or_else(|e| format!("<body read error: {e}>"));

                if status.is_success() {
                    self.log(MessageType::LOG, format!("[http] {status} OK  body={body}"))
                        .await;
                } else if status.as_u16() == 401 {
                    self.log(
                        MessageType::ERROR,
                        format!("[http] {status} Unauthorized – check your token. body={body}"),
                    )
                    .await;
                } else {
                    self.log(
                        MessageType::WARNING,
                        format!("[http] {status}  body={body}"),
                    )
                    .await;
                }
            }
            Err(e) => {
                self.log(MessageType::ERROR, format!("[http] request failed: {e}"))
                    .await;
            }
        }
    }
}

// ── LSP impl ──────────────────────────────────────────────────────────────────

#[tower_lsp::async_trait]
impl LanguageServer for CodetimeServer {
    async fn initialize(&self, params: InitializeParams) -> jsonrpc::Result<InitializeResult> {
        // ── Apply initialization_options ──────────────────────────────────────
        if let Some(opts) = params.initialization_options {
            let mut s = (**self.settings.load()).clone();

            if let Some(token) = opts.get("token").and_then(Value::as_str) {
                if !token.is_empty() {
                    s.token = Some(token.to_string());
                    s.token_source = "lsp initialization_options";
                }
            }
            if let Some(ep) = opts.get("serverEntrypoint").and_then(Value::as_str) {
                if !ep.is_empty() {
                    s.server_entrypoint = ep.trim_end_matches('/').to_string();
                }
            }
            if let Some(name) = opts.get("projectName").and_then(Value::as_str) {
                if !name.is_empty() {
                    s.project_name_override = Some(name.to_string());
                }
            }
            self.settings.swap(Arc::new(s));
        }

        // ── Resolve project ───────────────────────────────────────────────────
        let root: Option<String> = params
            .workspace_folders
            .as_deref()
            .and_then(|f| f.first())
            .map(|f| url_to_path(&f.uri))
            .or_else(|| params.root_uri.as_ref().map(url_to_path));

        if let Some(root) = root {
            let name = PathBuf::from(&root)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown")
                .to_string();
            self.project_root.swap(Arc::new(root.clone()));
            self.project_name.swap(Arc::new(name.clone()));
            update_tray_process(name.clone());
            self.log(
                MessageType::LOG,
                format!("[init] project={name:?}  root={root:?}"),
            )
            .await;
        }

        // ── Log settings summary (token masked) ───────────────────────────────
        let s = self.settings.load();
        self.log(
            MessageType::LOG,
            format!(
                "[init] server={:?}  token_source={:?}  token={}  project_name_override={:?}",
                s.server_entrypoint,
                s.token_source,
                s.token
                    .as_deref()
                    .map(mask_token)
                    .unwrap_or_else(|| "<none>".into()),
                s.project_name_override,
            ),
        )
        .await;

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: env!("CARGO_PKG_NAME").to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::INCREMENTAL),
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(false),
                        })),
                        ..Default::default()
                    },
                )),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.log(
            MessageType::INFO,
            format!("CodeTime LSP v{} ready", env!("CARGO_PKG_VERSION")),
        )
        .await;

        let s = self.settings.load();
        if s.token.is_none() {
            self.log(
                MessageType::WARNING,
                "CodeTime: no token – events will not be sent. \
                 Set via lsp.codetime.initialization_options, CODETIME_TOKEN env var, \
                 or ~/.config/codetime/token",
            )
            .await;
        } else {
            self.log(
                MessageType::INFO,
                format!("CodeTime: token loaded from {}", s.token_source),
            )
            .await;
        }

        // ── Fetch today's duration immediately, then every 60 s ────────────────
        let weak = self.weak_self.clone();
        tokio::spawn(async move {
            loop {
                match weak.upgrade() {
                    Some(server) => server.fetch_and_log_duration().await,
                    None => break,
                }
                time::sleep(time::Duration::from_secs(60)).await;
            }
        });
    }

    async fn shutdown(&self) -> jsonrpc::Result<()> {
        remove_tray_process();
        self.log(MessageType::INFO, "CodeTime LSP shutting down")
            .await;
        Ok(())
    }

    /// Advertises hover so the client may query this server; we return no content so the
    /// primary language server (e.g. rust-analyzer) supplies real hovers.
    async fn hover(&self, params: HoverParams) -> jsonrpc::Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let path = url_to_path(uri);
        self.log(
            MessageType::LOG,
            format!(
                "[hover] file={path:?}  line={}  col={}",
                params.text_document_position_params.position.line,
                params.text_document_position_params.position.character,
            ),
        )
        .await;
        let lang = self.file_languages.lock().await.get(&path).cloned();
        self.handle_event(uri, lang, "changeEditorVisibleRanges").await;
        Ok(None)
    }

    /// Advertises completion for the same reason as [`Self::hover`].
    async fn completion(
        &self,
        params: CompletionParams,
    ) -> jsonrpc::Result<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let path = url_to_path(uri);
        let ctx = params
            .context
            .as_ref()
            .map(|c| format!("trigger_kind={:?}", c.trigger_kind))
            .unwrap_or_else(|| "no_context".to_string());
        self.log(
            MessageType::LOG,
            format!(
                "[completion] file={path:?}  line={}  col={}  {ctx}",
                params.text_document_position.position.line,
                params.text_document_position.position.character,
            ),
        )
        .await;
        let lang = self.file_languages.lock().await.get(&path).cloned();
        self.handle_event(uri, lang, "changeEditorVisibleRanges").await;
        Ok(None)
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let path = url_to_path(&params.text_document.uri);
        let raw_lang = &params.text_document.language_id;
        let lang = normalize_language(raw_lang);

        self.log(
            MessageType::LOG,
            format!("[did_open] file={path:?}  lang_raw={raw_lang:?}  lang={lang:?}"),
        )
        .await;

        // Store the already-normalised ID so all subsequent lookups are consistent.
        self.file_languages.lock().await.insert(path, lang.clone());
        self.handle_event(&params.text_document.uri, Some(lang), "activateFileChanged")
            .await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let path = url_to_path(&params.text_document.uri);
        let has_new_line = params
            .content_changes
            .first()
            .map(|c| c.text.contains('\n') || c.text.contains('\r'))
            .unwrap_or(false);
        let event_type = if has_new_line {
            "fileAddedLine"
        } else {
            "fileEdited"
        };

        self.log(
            MessageType::LOG,
            format!(
                "[did_change] file={path:?}  event={event_type}  changes={}",
                params.content_changes.len()
            ),
        )
        .await;

        let lang = self.file_languages.lock().await.get(&path).cloned();
        self.handle_event(&params.text_document.uri, lang, event_type)
            .await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let path = url_to_path(&params.text_document.uri);
        self.log(MessageType::LOG, format!("[did_save] file={path:?}"))
            .await;

        let lang = self.file_languages.lock().await.get(&path).cloned();
        self.handle_event(&params.text_document.uri, lang, "fileSaved")
            .await;
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let path = url_to_path(&params.text_document.uri);
        self.log(MessageType::LOG, format!("[did_close] file={path:?}"))
            .await;
        self.file_languages.lock().await.remove(&path);
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() {
    let args = Args::parse();
    let settings = Settings::new(args.server);
    #[cfg(windows)]
    {
        try_start_windows_tray();
    }

    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::new(|lsp_client| {
        Arc::new_cyclic(|weak| CodetimeServer {
            lsp_client,
            http_client: Client::new(),
            settings: Arc::new(ArcSwap::from_pointee(settings)),
            current_file: Mutex::new(CurrentFile {
                uri: String::new(),
                timestamp: Local::now(),
            }),
            file_languages: Mutex::new(HashMap::new()),
            project_root: ArcSwap::from_pointee(String::new()),
            project_name: ArcSwap::from_pointee(String::new()),
            weak_self: weak.clone(),
        })
    });

    Server::new(stdin, stdout, socket).serve(service).await;
}

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, InvalidateRect,
    UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_SZ,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::HiDpi::{
    GetDpiForSystem, GetSystemMetricsForDpi, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnumThreadWindows, GetClassNameW,
    GetCursorPos, GetMessageW, ModifyMenuW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, HICON, HMENU,
    ICONINFO, MF_BYCOMMAND, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, MSG, SM_CXSMICON, SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, WM_COMMAND, WM_DESTROY, WM_ENDSESSION, WM_RBUTTONUP, WM_USER, WNDCLASSW,
};

const WM_TRAYICON: u32 = WM_USER + 1;
const WM_STATE_UPDATED: u32 = WM_USER + 2;

const ID_STATUS: usize = 1001;
const ID_AWAKE_OFF: usize = 1010;
const ID_AWAKE_15M: usize = 1011;
const ID_AWAKE_30M: usize = 1012;
const ID_AWAKE_60M: usize = 1013;
const ID_AWAKE_120M: usize = 1014;
const ID_AWAKE_180M: usize = 1015;
const ID_LOCK_OFF: usize = 1020;
const ID_LOCK_1M: usize = 1021;
const ID_LOCK_3M: usize = 1022;
const ID_LOCK_5M: usize = 1023;
const ID_LOCK_10M: usize = 1024;
const ID_LOCK_15M: usize = 1025;
const ID_LOCK_20M: usize = 1026;
const ID_LOCK_30M: usize = 1027;
const ID_PAUSE_OFF: usize = 1030;
const ID_PAUSE_15M: usize = 1031;
const ID_PAUSE_30M: usize = 1032;
const ID_PAUSE_1H: usize = 1033;
const ID_PAUSE_2H: usize = 1034;
const ID_PAUSE_3H: usize = 1035;
const ID_PAUSE_INDEF: usize = 1036;
const ID_PAUSE_FULLSCREEN: usize = 1037;
const ID_PAUSE_CAM_BUSY: usize = 1038;
const ID_OPEN_LOG: usize = 1006;
const ID_AUTOSTART: usize = 1007;
const ID_EXIT: usize = 1008;

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "Iris";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Active,  // Green: monitoring / present / user active
    Absent,  // Amber: absent countdown
    Paused,  // Grey: paused or locked
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PauseState {
    None,
    Until { until: Instant, minutes: u32 },
    Indefinite,
}

pub struct SharedState {
    pub icon: IconKind,
    pub status_text: String,
    pub tooltip: String,
    pub keep_awake: bool,
    pub max_hold_min: f64,
    pub auto_lock: bool,
    pub absent_lock_sec: f64,
    pub pause: PauseState,
    pub pause_on_fullscreen: bool,
    pub pause_on_camera_busy: bool,
    pub log_path: String,
    pub running: Arc<AtomicBool>,
    pub hwnd: isize,
}

impl SharedState {
    pub fn is_paused(&mut self) -> bool {
        match self.pause {
            PauseState::None => false,
            PauseState::Indefinite => true,
            PauseState::Until { until, .. } => {
                if Instant::now() < until {
                    true
                } else {
                    self.pause = PauseState::None;
                    false
                }
            }
        }
    }

    pub fn notify_ui(&self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd as *mut _)),
                    WM_STATE_UPDATED,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn fill_tip(buf: &mut [u16; 128], text: &str) {
    let encoded: Vec<u16> = OsStr::new(text).encode_wide().collect();
    let n = encoded.len().min(buf.len() - 1);
    buf.fill(0);
    buf[..n].copy_from_slice(&encoded[..n]);
}

/// Create a crisp DPI-aware anti-aliased dot icon matched to Windows 11 tray icon proportions.
fn make_dot_icon(r: u8, g: u8, b: u8) -> HICON {
    let size: i32 = unsafe {
        let dpi = GetDpiForSystem();
        GetSystemMetricsForDpi(SM_CXSMICON, dpi).clamp(16, 64)
    };
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let hdc = CreateCompatibleDC(None);
        let hbm_color = match CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(h) => h,
            Err(_) => {
                let _ = DeleteDC(hdc);
                return HICON(std::ptr::null_mut());
            }
        };
        if !bits.is_null() {
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (size * size) as usize);
            let center = (size as f32 - 1.0) * 0.5;
            // Optical size tuned to match adjacent Windows 11 tray icons cleanly
            let radius = size as f32 * 0.28;
            let ring_w = (size as f32 * 0.055).max(1.0);
            for y in 0..size {
                for x in 0..size {
                    let dx = x as f32 - center;
                    let dy = y as f32 - center;
                    let dist = (dx * dx + dy * dy).sqrt();
                    let alpha = ((radius + 0.7 - dist) / 1.4).clamp(0.0, 1.0);
                    let a = (alpha * 255.0).round() as u32;
                    let shade = if dist > radius - ring_w { 0.78 } else { 1.0 };
                    let pr = ((r as f32 * shade) * alpha).round() as u32;
                    let pg = ((g as f32 * shade) * alpha).round() as u32;
                    let pb = ((b as f32 * shade) * alpha).round() as u32;
                    pixels[(y * size + x) as usize] = (a << 24) | (pr << 16) | (pg << 8) | pb;
                }
            }
        }
        let hbm_mask = CreateBitmap(size, size, 1, 1, None);
        let icon_info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&icon_info).unwrap_or(HICON(std::ptr::null_mut()));
        let _ = DeleteObject(hbm_color.into());
        let _ = DeleteObject(hbm_mask.into());
        let _ = DeleteDC(hdc);
        icon
    }
}

pub fn is_autostart_enabled() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        let key_w = to_wide(RUN_KEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(key_w.as_ptr()), Some(0), KEY_READ, &mut hkey).is_err() {
            return false;
        }
        let val_w = to_wide(RUN_VALUE);
        let ok = RegQueryValueExW(hkey, PCWSTR(val_w.as_ptr()), None, None, None, None).is_ok();
        let _ = RegCloseKey(hkey);
        ok
    }
}

pub fn set_autostart(enable: bool) {
    unsafe {
        let mut hkey = HKEY::default();
        let key_w = to_wide(RUN_KEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(key_w.as_ptr()), Some(0), KEY_WRITE, &mut hkey).is_err() {
            return;
        }
        let val_w = to_wide(RUN_VALUE);
        if enable {
            if let Ok(exe) = std::env::current_exe() {
                let cmd = format!("\"{}\"", exe.display());
                let cmd_w = to_wide(&cmd);
                let bytes = std::slice::from_raw_parts(
                    cmd_w.as_ptr() as *const u8,
                    cmd_w.len() * std::mem::size_of::<u16>(),
                );
                let _ = RegSetValueExW(hkey, PCWSTR(val_w.as_ptr()), Some(0), REG_SZ, Some(bytes));
            }
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val_w.as_ptr()));
        }
        let _ = RegCloseKey(hkey);
    }
}

struct TrayCtx {
    shared: Arc<Mutex<SharedState>>,
    icon_active: isize,
    icon_absent: isize,
    icon_paused: isize,
    wm_taskbar_created: u32,
    active_menu: Option<isize>,
}

static TRAY_CTX: std::sync::OnceLock<Mutex<Option<TrayCtx>>> = std::sync::OnceLock::new();

fn pad_status_text(s: &str) -> String {
    let width: usize = s.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
    let target = 38usize;
    if width >= target {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(target - width))
    }
}

unsafe extern "system" fn repaint_menu_proc(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let mut cls = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, &mut cls) };
    if len > 0 {
        let name = String::from_utf16_lossy(&cls[..len as usize]);
        if name == "#32768" {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, true);
                let _ = UpdateWindow(hwnd);
            }
        }
    }
    BOOL(1)
}

fn update_active_menu_status() {
    let (hmenu_raw, shared) = match TRAY_CTX.get() {
        Some(m) => {
            let g = m.lock().unwrap();
            match g.as_ref() {
                Some(c) => (c.active_menu, c.shared.clone()),
                None => return,
            }
        }
        None => return,
    };
    let Some(hmenu_raw) = hmenu_raw else { return };
    let status = shared.lock().unwrap().status_text.clone();
    let status_w = to_wide(&status);
    unsafe {
        let _ = ModifyMenuW(
            HMENU(hmenu_raw as *mut _),
            ID_STATUS as u32,
            MF_BYCOMMAND | MF_STRING | MF_GRAYED,
            ID_STATUS,
            PCWSTR(status_w.as_ptr()),
        );
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(repaint_menu_proc), LPARAM(0));
    }
}

fn update_tray_icon(hwnd: HWND, modify: bool) {
    let lock = match TRAY_CTX.get() {
        Some(m) => m,
        None => return,
    };
    let guard = lock.lock().unwrap();
    let Some(ctx) = guard.as_ref() else { return };
    let (icon, tooltip) = {
        let st = ctx.shared.lock().unwrap();
        let ic = match st.icon {
            IconKind::Active => HICON(ctx.icon_active as *mut _),
            IconKind::Absent => HICON(ctx.icon_absent as *mut _),
            IconKind::Paused => HICON(ctx.icon_paused as *mut _),
        };
        (ic, st.tooltip.clone())
    };
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: icon,
        ..Default::default()
    };
    fill_tip(&mut nid.szTip, &tooltip);
    unsafe {
        let _ = Shell_NotifyIconW(if modify { NIM_MODIFY } else { NIM_ADD }, &nid);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn show_context_menu(hwnd: HWND) {
    let lock = match TRAY_CTX.get() {
        Some(m) => m,
        None => return,
    };
    let shared = {
        let g = lock.lock().unwrap();
        match g.as_ref() {
            Some(c) => c.shared.clone(),
            None => return,
        }
    };

    let (
        status_line,
        keep_awake,
        max_hold_min,
        auto_lock,
        absent_lock_sec,
        pause_state,
        pause_on_fullscreen,
        pause_on_camera_busy,
    ) = {
        let mut st = shared.lock().unwrap();
        let _ = st.is_paused();
        (
            st.status_text.clone(),
            st.keep_awake,
            st.max_hold_min,
            st.auto_lock,
            st.absent_lock_sec,
            st.pause,
            st.pause_on_fullscreen,
            st.pause_on_camera_busy,
        )
    };
    let autostart = is_autostart_enabled();

    unsafe {
        let Ok(hmenu) = CreatePopupMenu() else { return };
        let status_w = to_wide(&pad_status_text(&status_line));
        let _ = AppendMenuW(hmenu, MF_STRING | MF_GRAYED, ID_STATUS, PCWSTR(status_w.as_ptr()));
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        if let Ok(sub_awake) = CreatePopupMenu() {
            let off_w = to_wide("关闭");
            let _ = AppendMenuW(
                sub_awake,
                MF_STRING | if !keep_awake { MF_CHECKED } else { MF_UNCHECKED },
                ID_AWAKE_OFF,
                PCWSTR(off_w.as_ptr()),
            );
            let _ = AppendMenuW(sub_awake, MF_SEPARATOR, 0, PCWSTR::null());
            let awake_items: &[(usize, &str, f64)] = &[
                (ID_AWAKE_15M, "无活动 15 分钟后息屏", 15.0),
                (ID_AWAKE_30M, "无活动 30 分钟后息屏", 30.0),
                (ID_AWAKE_60M, "无活动 1 小时后息屏", 60.0),
                (ID_AWAKE_120M, "无活动 2 小时后息屏", 120.0),
                (ID_AWAKE_180M, "无活动 3 小时后息屏", 180.0),
            ];
            for &(id, label, mins) in awake_items {
                let checked = keep_awake && (max_hold_min - mins).abs() < 0.1;
                let w = to_wide(label);
                let _ = AppendMenuW(
                    sub_awake,
                    MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED },
                    id,
                    PCWSTR(w.as_ptr()),
                );
            }
            let m_awake = to_wide("人在保持亮屏");
            let _ = AppendMenuW(
                hmenu,
                MF_POPUP | if keep_awake { MF_CHECKED } else { MF_UNCHECKED },
                sub_awake.0 as usize,
                PCWSTR(m_awake.as_ptr()),
            );
        }

        if let Ok(sub_lock) = CreatePopupMenu() {
            let off_w = to_wide("关闭");
            let _ = AppendMenuW(
                sub_lock,
                MF_STRING | if !auto_lock { MF_CHECKED } else { MF_UNCHECKED },
                ID_LOCK_OFF,
                PCWSTR(off_w.as_ptr()),
            );
            let _ = AppendMenuW(sub_lock, MF_SEPARATOR, 0, PCWSTR::null());
            let lock_items: &[(usize, &str, f64)] = &[
                (ID_LOCK_1M, "离开 1 分钟后锁屏", 60.0),
                (ID_LOCK_3M, "离开 3 分钟后锁屏", 180.0),
                (ID_LOCK_5M, "离开 5 分钟后锁屏", 300.0),
                (ID_LOCK_10M, "离开 10 分钟后锁屏", 600.0),
                (ID_LOCK_15M, "离开 15 分钟后锁屏", 900.0),
                (ID_LOCK_20M, "离开 20 分钟后锁屏", 1200.0),
                (ID_LOCK_30M, "离开 30 分钟后锁屏", 1800.0),
            ];
            for &(id, label, secs) in lock_items {
                let checked = auto_lock && (absent_lock_sec - secs).abs() < 0.1;
                let w = to_wide(label);
                let _ = AppendMenuW(
                    sub_lock,
                    MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED },
                    id,
                    PCWSTR(w.as_ptr()),
                );
            }
            let m_lock = to_wide("离开自动锁屏");
            let _ = AppendMenuW(
                hmenu,
                MF_POPUP | if auto_lock { MF_CHECKED } else { MF_UNCHECKED },
                sub_lock.0 as usize,
                PCWSTR(m_lock.as_ptr()),
            );
        }

        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        if let Ok(sub_pause) = CreatePopupMenu() {
            let is_paused = pause_state != PauseState::None;
            let off_w = to_wide("不暂停");
            let _ = AppendMenuW(
                sub_pause,
                MF_STRING | if !is_paused { MF_CHECKED } else { MF_UNCHECKED },
                ID_PAUSE_OFF,
                PCWSTR(off_w.as_ptr()),
            );
            let pause_items: &[(usize, &str, PauseState)] = &[
                (ID_PAUSE_15M, "暂停 15 分钟", PauseState::Until { until: Instant::now(), minutes: 15 }),
                (ID_PAUSE_30M, "暂停 30 分钟", PauseState::Until { until: Instant::now(), minutes: 30 }),
                (ID_PAUSE_1H, "暂停 1 小时", PauseState::Until { until: Instant::now(), minutes: 60 }),
                (ID_PAUSE_2H, "暂停 2 小时", PauseState::Until { until: Instant::now(), minutes: 120 }),
                (ID_PAUSE_3H, "暂停 3 小时", PauseState::Until { until: Instant::now(), minutes: 180 }),
                (ID_PAUSE_INDEF, "持续暂停", PauseState::Indefinite),
            ];
            for &(id, label, kind) in pause_items {
                let checked = match (pause_state, kind) {
                    (PauseState::Until { minutes: a, .. }, PauseState::Until { minutes: b, .. }) => a == b,
                    (PauseState::Indefinite, PauseState::Indefinite) => true,
                    _ => false,
                };
                let w = to_wide(label);
                let _ = AppendMenuW(
                    sub_pause,
                    MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED },
                    id,
                    PCWSTR(w.as_ptr()),
                );
            }
            let m_pause = to_wide("暂停");
            let _ = AppendMenuW(
                hmenu,
                MF_POPUP | if is_paused { MF_CHECKED } else { MF_UNCHECKED },
                sub_pause.0 as usize,
                PCWSTR(m_pause.as_ptr()),
            );
        }

        let m_fs = to_wide("应用全屏时暂停");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING | if pause_on_fullscreen { MF_CHECKED } else { MF_UNCHECKED },
            ID_PAUSE_FULLSCREEN,
            PCWSTR(m_fs.as_ptr()),
        );
        let m_cam = to_wide("其他程序占用摄像头时暂停");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING | if pause_on_camera_busy { MF_CHECKED } else { MF_UNCHECKED },
            ID_PAUSE_CAM_BUSY,
            PCWSTR(m_cam.as_ptr()),
        );
        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());

        let m_log = to_wide("查看日志");
        let _ = AppendMenuW(hmenu, MF_STRING, ID_OPEN_LOG, PCWSTR(m_log.as_ptr()));

        let m_auto = to_wide("开机自启");
        let m_exit = to_wide("退出");
        let _ = AppendMenuW(
            hmenu,
            MF_STRING | if autostart { MF_CHECKED } else { MF_UNCHECKED },
            ID_AUTOSTART,
            PCWSTR(m_auto.as_ptr()),
        );
        let _ = AppendMenuW(hmenu, MF_STRING, ID_EXIT, PCWSTR(m_exit.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        if let Ok(mut g) = lock.lock() {
            if let Some(c) = g.as_mut() {
                c.active_menu = Some(hmenu.0 as isize);
            }
        }
        let _ = TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        if let Ok(mut g) = lock.lock() {
            if let Some(c) = g.as_mut() {
                c.active_menu = None;
            }
        }
        let _ = PostMessageW(Some(hwnd), 0, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(hmenu);
    }
}

fn mode_tooltip(keep_awake: bool, auto_lock: bool) -> &'static str {
    match (keep_awake, auto_lock) {
        (true, true) => "Iris: 保持亮屏 + 自动锁屏",
        (true, false) => "Iris: 人在保持亮屏",
        (false, true) => "Iris: 离开自动锁屏",
        (false, false) => "Iris: 未启用任何动作",
    }
}

fn sync_mode_state(st: &mut SharedState, was_disabled: bool) {
    st.tooltip = mode_tooltip(st.keep_awake, st.auto_lock).into();
    if !st.keep_awake && !st.auto_lock {
        st.icon = IconKind::Paused;
        st.status_text = "状态：未启用任何动作".into();
    } else if was_disabled {
        st.icon = IconKind::Active;
        st.status_text = "状态：正在更新...".into();
    }
}

fn handle_command(hwnd: HWND, id: usize) {
    let lock = match TRAY_CTX.get() {
        Some(m) => m,
        None => return,
    };
    let shared = {
        let g = lock.lock().unwrap();
        match g.as_ref() {
            Some(c) => c.shared.clone(),
            None => return,
        }
    };

    match id {
        ID_AWAKE_OFF => {
            let mut st = shared.lock().unwrap();
            let was_disabled = !st.keep_awake && !st.auto_lock;
            st.keep_awake = false;
            sync_mode_state(&mut st, was_disabled);
        }
        ID_AWAKE_15M | ID_AWAKE_30M | ID_AWAKE_60M | ID_AWAKE_120M | ID_AWAKE_180M => {
            let mins = match id {
                ID_AWAKE_15M => 15.0,
                ID_AWAKE_30M => 30.0,
                ID_AWAKE_60M => 60.0,
                ID_AWAKE_120M => 120.0,
                _ => 180.0,
            };
            let mut st = shared.lock().unwrap();
            let was_disabled = !st.keep_awake && !st.auto_lock;
            st.keep_awake = true;
            st.max_hold_min = mins;
            sync_mode_state(&mut st, was_disabled);
        }
        ID_LOCK_OFF => {
            let mut st = shared.lock().unwrap();
            let was_disabled = !st.keep_awake && !st.auto_lock;
            st.auto_lock = false;
            sync_mode_state(&mut st, was_disabled);
        }
        ID_LOCK_1M | ID_LOCK_3M | ID_LOCK_5M | ID_LOCK_10M | ID_LOCK_15M | ID_LOCK_20M | ID_LOCK_30M => {
            let secs = match id {
                ID_LOCK_1M => 60.0,
                ID_LOCK_3M => 180.0,
                ID_LOCK_5M => 300.0,
                ID_LOCK_10M => 600.0,
                ID_LOCK_15M => 900.0,
                ID_LOCK_20M => 1200.0,
                _ => 1800.0,
            };
            let mut st = shared.lock().unwrap();
            let was_disabled = !st.keep_awake && !st.auto_lock;
            st.auto_lock = true;
            st.absent_lock_sec = secs;
            sync_mode_state(&mut st, was_disabled);
        }
        ID_PAUSE_OFF => {
            let mut st = shared.lock().unwrap();
            st.pause = PauseState::None;
            st.icon = IconKind::Active;
            st.status_text = "状态：已恢复检测".into();
            st.tooltip = mode_tooltip(st.keep_awake, st.auto_lock).into();
        }
        ID_PAUSE_15M | ID_PAUSE_30M | ID_PAUSE_1H | ID_PAUSE_2H | ID_PAUSE_3H => {
            let (minutes, label): (u32, &str) = match id {
                ID_PAUSE_15M => (15, "15 分钟"),
                ID_PAUSE_30M => (30, "30 分钟"),
                ID_PAUSE_1H => (60, "1 小时"),
                ID_PAUSE_2H => (120, "2 小时"),
                _ => (180, "3 小时"),
            };
            let mut st = shared.lock().unwrap();
            st.pause = PauseState::Until {
                until: Instant::now() + Duration::from_secs(minutes as u64 * 60),
                minutes,
            };
            st.icon = IconKind::Paused;
            st.status_text = format!("状态：已暂停（剩 {minutes} 分钟）");
            st.tooltip = format!("Iris: 已暂停 {label}");
        }
        ID_PAUSE_INDEF => {
            let mut st = shared.lock().unwrap();
            st.pause = PauseState::Indefinite;
            st.icon = IconKind::Paused;
            st.status_text = "状态：已持续暂停".into();
            st.tooltip = "Iris: 已持续暂停".into();
        }
        ID_PAUSE_FULLSCREEN => {
            let mut st = shared.lock().unwrap();
            st.pause_on_fullscreen = !st.pause_on_fullscreen;
        }
        ID_PAUSE_CAM_BUSY => {
            let mut st = shared.lock().unwrap();
            st.pause_on_camera_busy = !st.pause_on_camera_busy;
        }
        ID_OPEN_LOG => {
            let path = shared.lock().unwrap().log_path.clone();
            let path_w = to_wide(&path);
            let open_w = to_wide("open");
            unsafe {
                let _ = ShellExecuteW(
                    None,
                    PCWSTR(open_w.as_ptr()),
                    PCWSTR(path_w.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                );
            }
        }
        ID_AUTOSTART => {
            set_autostart(!is_autostart_enabled());
        }
        ID_EXIT => {
            shared.lock().unwrap().running.store(false, Ordering::SeqCst);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return;
        }
        _ => {}
    }
    update_tray_icon(hwnd, true);
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_msg = TRAY_CTX
        .get()
        .and_then(|m| m.lock().ok().and_then(|g| g.as_ref().map(|c| c.wm_taskbar_created)))
        .unwrap_or(0);

    if taskbar_msg != 0 && msg == taskbar_msg {
        // Explorer restarted: automatically restore tray icon (unlike Glance!)
        update_tray_icon(hwnd, false);
        return LRESULT(0);
    }

    match msg {
        WM_TRAYICON => {
            let evt = (lparam.0 & 0xFFFF) as u32;
            if evt == WM_RBUTTONUP {
                show_context_menu(hwnd);
            }
            LRESULT(0)
        }
        WM_STATE_UPDATED => {
            update_tray_icon(hwnd, true);
            update_active_menu_status();
            LRESULT(0)
        }
        WM_COMMAND => {
            handle_command(hwnd, wparam.0 & 0xFFFF);
            LRESULT(0)
        }
        WM_ENDSESSION => {
            if let Some(m) = TRAY_CTX.get() {
                if let Ok(g) = m.lock() {
                    if let Some(c) = g.as_ref() {
                        c.shared.lock().unwrap().running.store(false, Ordering::SeqCst);
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            if let Some(m) = TRAY_CTX.get() {
                if let Ok(g) = m.lock() {
                    if let Some(c) = g.as_ref() {
                        c.shared.lock().unwrap().running.store(false, Ordering::SeqCst);
                    }
                }
            }
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn run_tray_loop(shared: Arc<Mutex<SharedState>>) {
    unsafe {
        // Enable crisp Per-Monitor V2 DPI scaling before creating window/menu/icons
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let class_name = to_wide("IrisTrayClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let title = to_wide("IrisTray");
        let hwnd = match CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };

        let wm_tb = RegisterWindowMessageW(PCWSTR(to_wide("TaskbarCreated").as_ptr()));
        let icon_active = make_dot_icon(46, 204, 113);  // crisp green
        let icon_absent = make_dot_icon(241, 196, 15);  // warm amber
        let icon_paused = make_dot_icon(149, 165, 166); // neutral grey

        shared.lock().unwrap().hwnd = hwnd.0 as isize;
        let ctx = TrayCtx {
            shared: shared.clone(),
            icon_active: icon_active.0 as isize,
            icon_absent: icon_absent.0 as isize,
            icon_paused: icon_paused.0 as isize,
            wm_taskbar_created: wm_tb,
            active_menu: None,
        };
        let _ = TRAY_CTX.set(Mutex::new(Some(ctx)));
        update_tray_icon(hwnd, false);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if let Some(m) = TRAY_CTX.get() {
            if let Some(c) = m.lock().unwrap().take() {
                let _ = DestroyIcon(HICON(c.icon_active as *mut _));
                let _ = DestroyIcon(HICON(c.icon_absent as *mut _));
                let _ = DestroyIcon(HICON(c.icon_paused as *mut _));
            }
        }
    }
}

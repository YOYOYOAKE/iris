#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ir_camera;
mod power;
mod tray;
mod yunet;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use tray::{IconKind, PauseState, SharedState};

struct Config {
    idle_check_sec: f64,
    poll_sec: f64,
    absent_lock_sec: f64,
    score_thresh: f32,
    max_hold_min: f64,
    keep_awake: bool,
    auto_lock: bool,
    pause_on_fullscreen: bool,
    pause_on_camera_busy: bool,
    prefer_shared: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            idle_check_sec: 30.0,
            poll_sec: 3.0,
            absent_lock_sec: 300.0,
            score_thresh: 0.45,
            max_hold_min: 60.0,
            keep_awake: true,
            auto_lock: true,
            pause_on_fullscreen: true,
            pause_on_camera_busy: true,
            prefer_shared: false,
        }
    }
}

fn log_file_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join("iris");
    let _ = fs::create_dir_all(&dir);
    dir.join("status.log")
}

fn append_log(path: &PathBuf, msg: &str) {
    let st = unsafe { GetLocalTime() };
    let line = format!(
        "[{:04}-{:02}-{:02} {:02}:{:02}:{:02}] {msg}\r\n",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );

    // Keep debug log bounded (64 KB)
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > 64 * 1024 {
            let _ = fs::write(path, b"");
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

fn ensure_single_instance() -> bool {
    let name: Vec<u16> = "Local\\IrisSingleInstance\0".encode_utf16().collect();
    unsafe {
        let Ok(_h) = CreateMutexW(None, true, PCWSTR(name.as_ptr())) else {
            return true;
        };
        // Keep handle leaked for process lifetime so mutex stays held
        GetLastError() != ERROR_ALREADY_EXISTS
    }
}

fn set_status(shared: &Arc<Mutex<SharedState>>, icon: IconKind, status: String, tooltip: String) {
    let changed = {
        let mut st = shared.lock().unwrap();
        let ch = st.icon != icon || st.tooltip != tooltip || st.status_text != status;
        st.icon = icon;
        st.status_text = status;
        st.tooltip = tooltip;
        ch
    };
    if changed {
        shared.lock().unwrap().notify_ui();
    }
}

fn worker_loop(cfg: Config, shared: Arc<Mutex<SharedState>>, log_path: PathBuf) {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let t_load = Instant::now();
    let detector = match yunet::YuNet::load() {
        Ok(d) => d,
        Err(e) => {
            append_log(&log_path, &format!("ERROR loading YuNet: {e:?}"));
            shared.lock().unwrap().running.store(false, Ordering::SeqCst);
            return;
        }
    };
    append_log(
        &log_path,
        &format!(
            "Loaded embedded YuNet in {:.1} ms | idle_check={}s poll={}s absent_lock={}s thresh={} max_hold={}m",
            t_load.elapsed().as_secs_f64() * 1000.0,
            cfg.idle_check_sec,
            cfg.poll_sec,
            cfg.absent_lock_sec,
            cfg.score_thresh,
            cfg.max_hold_min
        ),
    );

    let mut guard = match power::DisplayGuard::new("iris: user detected in front of display") {
        Ok(g) => g,
        Err(e) => {
            append_log(&log_path, &format!("ERROR PowerCreateRequest: {e}"));
            return;
        }
    };

    let running = shared.lock().unwrap().running.clone();
    let mut absent_since: Option<Instant> = None;
    let mut last_present: Option<bool> = None;

    while running.load(Ordering::SeqCst) {
        // Check tray pause / feature toggles & live thresholds
        let (
            paused,
            pause_state,
            keep_awake,
            max_hold_min,
            auto_lock,
            absent_lock_sec,
            pause_on_fullscreen,
            pause_on_camera_busy,
        ) = {
            let mut st = shared.lock().unwrap();
            let p = st.is_paused();
            (
                p,
                st.pause,
                st.keep_awake,
                st.max_hold_min,
                st.auto_lock,
                st.absent_lock_sec,
                st.pause_on_fullscreen,
                st.pause_on_camera_busy,
            )
        };

        if !keep_awake && guard.is_active() {
            guard.set_awake(false);
            append_log(&log_path, "Keep-awake disabled -> released DISPLAY.");
        }

        if paused {
            if guard.is_active() {
                guard.set_awake(false);
                append_log(&log_path, "Paused -> released DISPLAY.");
            }
            absent_since = None;
            last_present = None;
            let (status, tip) = match pause_state {
                PauseState::Until { until, .. } => {
                    let mins_left = (until.saturating_duration_since(Instant::now()).as_secs() + 59) / 60;
                    (
                        format!("状态：已暂停（剩 {mins_left} 分钟）"),
                        format!("Iris: 已暂停（剩 {mins_left} 分钟）"),
                    )
                }
                PauseState::Indefinite | PauseState::None => (
                    "状态：已持续暂停".into(),
                    "Iris: 已持续暂停".into(),
                ),
            };
            set_status(&shared, IconKind::Paused, status, tip);
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }

        if !keep_awake && !auto_lock {
            absent_since = None;
            last_present = None;
            set_status(
                &shared,
                IconKind::Paused,
                "状态：未启用任何动作".into(),
                "Iris: 未启用任何动作".into(),
            );
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }

        if power::is_workstation_locked() {
            if guard.is_active() {
                guard.set_awake(false);
                append_log(&log_path, "Workstation locked -> released DISPLAY.");
            }
            absent_since = None;
            last_present = None;
            set_status(
                &shared,
                IconKind::Paused,
                "状态：已锁屏休眠".into(),
                "Iris: 已锁屏（不访问摄像头）".into(),
            );
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        if pause_on_fullscreen && power::is_fullscreen_app_active() {
            if guard.is_active() {
                guard.set_awake(false);
                append_log(&log_path, "Fullscreen app active -> paused (released DISPLAY).");
            }
            absent_since = None;
            last_present = None;
            set_status(
                &shared,
                IconKind::Paused,
                "状态：全屏应用中，已暂停".into(),
                "Iris: 全屏暂停中".into(),
            );
            std::thread::sleep(Duration::from_secs(2));
            continue;
        }

        let idle_s = power::get_idle_seconds();

        if keep_awake && max_hold_min > 0.0 && idle_s >= max_hold_min * 60.0 {
            if guard.is_active() {
                guard.set_awake(false);
                append_log(
                    &log_path,
                    &format!("Safety cap reached (idle {:.1}m >= {}m) -> released DISPLAY.", idle_s / 60.0, max_hold_min),
                );
            }
            set_status(
                &shared,
                IconKind::Paused,
                format!("状态：已达最长保亮保护（{} 分钟）", max_hold_min as u32),
                "Iris: 保亮超时，已释放息屏".into(),
            );
            std::thread::sleep(Duration::from_secs_f64(cfg.poll_sec));
            continue;
        }

        if idle_s < cfg.idle_check_sec {
            if guard.is_active() {
                guard.set_awake(false);
                append_log(&log_path, "User active (keyboard/mouse) -> released DISPLAY.");
            }
            absent_since = None;
            last_present = None;
            set_status(
                &shared,
                IconKind::Active,
                format!("状态：键鼠活跃中（{:.0}s 后开始检测）", (cfg.idle_check_sec - idle_s).max(0.0)),
                "Iris: 键鼠活跃（摄像头休眠中）".into(),
            );
            let wait = (cfg.idle_check_sec - idle_s).clamp(0.25, 1.0);
            std::thread::sleep(Duration::from_secs_f64(wait));
            continue;
        }

        let t0 = Instant::now();
        let probe = ir_camera::capture_ir_frames(1, 0, Duration::from_secs(4), !cfg.prefer_shared);
        let (present, score, frame_mean, cap_ms, inf_ms) = match probe {
            Ok((mut frames, _cam)) => {
                let cap_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let frame = frames.remove(0);
                let frame_mean = frame.mean_luma();
                let ti = Instant::now();
                let score = detector
                    .detect_best_score(&frame.data, frame.width, frame.height)
                    .unwrap_or(0.0);
                let inf_ms = ti.elapsed().as_secs_f64() * 1000.0;
                (score >= cfg.score_thresh, score, frame_mean, cap_ms, inf_ms)
            }
            Err(e) => {
                if pause_on_camera_busy {
                    if guard.is_active() {
                        guard.set_awake(false);
                    }
                    absent_since = None;
                    last_present = None;
                    append_log(&log_path, &format!("IR probe busy ({e}) -> paused (released DISPLAY)."));
                    set_status(
                        &shared,
                        IconKind::Paused,
                        "状态：摄像头占用，已暂停".into(),
                        "Iris: 摄像头被占用，已暂停".into(),
                    );
                } else {
                    append_log(&log_path, &format!("IR probe busy ({e}) -> retrying (pause disabled)."));
                }
                std::thread::sleep(Duration::from_secs_f64(cfg.poll_sec));
                continue;
            }
        };

        if present {
            absent_since = None;
            if keep_awake {
                guard.set_awake(true);
            }
            if last_present != Some(true) {
                let action = if keep_awake { "holding DISPLAY" } else { "keep-awake off" };
                append_log(
                    &log_path,
                    &format!("PRESENT (score={score:.3}, mean={frame_mean:.1}, cap={cap_ms:.0}ms, inf={inf_ms:.1}ms, idle={idle_s:.0}s) -> {action}."),
                );
            }
            let (status, tip) = if keep_awake {
                (
                    format!("状态：人在屏幕前（{score:.2}，保持亮屏）"),
                    format!("Iris: 人在 ({score:.2}) — 保持亮屏"),
                )
            } else {
                (
                    format!("状态：人在屏幕前（{score:.2}）"),
                    format!("Iris: 人在 ({score:.2})"),
                )
            };
            set_status(&shared, IconKind::Active, status, tip);
            last_present = Some(true);
        } else {
            let since = absent_since.get_or_insert_with(Instant::now);
            let absent_for = since.elapsed().as_secs_f64();
            append_log(
                &log_path,
                &format!("ABSENT (score={score:.3}, mean={frame_mean:.1}, {absent_for:.1}/{:.0}s, cap={cap_ms:.0}ms)", absent_lock_sec),
            );
            set_status(
                &shared,
                IconKind::Absent,
                format!("状态：未检测到人（{absent_for:.0}/{:.0}s，score {score:.2}）", absent_lock_sec),
                format!("Iris: 无人 ({absent_for:.0}/{:.0}s)", absent_lock_sec),
            );
            if absent_for >= absent_lock_sec {
                if guard.is_active() {
                    guard.set_awake(false);
                    append_log(&log_path, "Released DISPLAY (absent threshold reached).");
                }
                if auto_lock {
                    append_log(&log_path, "Locking workstation...");
                    power::lock_workstation();
                    absent_since = None;
                    last_present = None;
                    set_status(
                        &shared,
                        IconKind::Paused,
                        "状态：已自动锁屏".into(),
                        "Iris: 已自动锁屏".into(),
                    );
                    std::thread::sleep(Duration::from_secs(3));
                    continue;
                }
            }
            last_present = Some(false);
        }

        std::thread::sleep(Duration::from_secs_f64(cfg.poll_sec));
    }

    drop(guard);
    append_log(&log_path, "Shutdown complete (DISPLAY released).");
}

fn main() {
    let cfg = Config::default();
    let log_path = log_file_path();

    if !ensure_single_instance() {
        append_log(&log_path, "Another instance is already running, exiting.");
        return;
    }

    let running = Arc::new(AtomicBool::new(true));
    let shared = Arc::new(Mutex::new(SharedState {
        icon: IconKind::Active,
        status_text: "状态：正在初始化...".into(),
        tooltip: "Iris: 启动中...".into(),
        keep_awake: cfg.keep_awake,
        max_hold_min: cfg.max_hold_min,
        auto_lock: cfg.auto_lock,
        absent_lock_sec: cfg.absent_lock_sec,
        pause: PauseState::None,
        pause_on_fullscreen: cfg.pause_on_fullscreen,
        pause_on_camera_busy: cfg.pause_on_camera_busy,
        log_path: log_path.to_string_lossy().to_string(),
        running: running.clone(),
        hwnd: 0,
    }));

    let worker_shared = shared.clone();
    let worker_log = log_path.clone();
    let worker = std::thread::spawn(move || {
        worker_loop(cfg, worker_shared, worker_log);
    });

    tray::run_tray_loop(shared);

    running.store(false, Ordering::SeqCst);
    let _ = worker.join();
}

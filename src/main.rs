#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clahe;
mod ir_camera;
mod power;
mod tray;
mod yunet;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use tray::{IconKind, SharedState};

struct Config {
    idle_check_sec: f64,
    poll_sec: f64,
    absent_lock_sec: f64,
    score_thresh: f32,
    max_hold_min: f64,
    frames_per_poll: usize,
    no_lock: bool,
    dry_run: bool,
    prefer_shared: bool,
    test_once: bool,
    max_seconds: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            idle_check_sec: 30.0,
            poll_sec: 3.0,
            absent_lock_sec: 30.0,
            score_thresh: 0.45,
            max_hold_min: 120.0,
            frames_per_poll: 3,
            no_lock: false,
            dry_run: false,
            prefer_shared: false,
            test_once: false,
            max_seconds: 0.0,
        }
    }
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--no-lock" => cfg.no_lock = true,
            "--dry-run" => cfg.dry_run = true,
            "--prefer-shared" => cfg.prefer_shared = true,
            "--test-once" => cfg.test_once = true,
            "--idle-check-sec" => {
                i += 1;
                cfg.idle_check_sec = args.get(i).ok_or("missing")?.parse().map_err(|_| "bad")?;
            }
            "--poll-sec" => {
                i += 1;
                cfg.poll_sec = args.get(i).ok_or("missing")?.parse().map_err(|_| "bad")?;
            }
            "--absent-lock-sec" => {
                i += 1;
                cfg.absent_lock_sec = args.get(i).ok_or("missing")?.parse().map_err(|_| "bad")?;
            }
            "--score-thresh" => {
                i += 1;
                cfg.score_thresh = args.get(i).ok_or("missing")?.parse().map_err(|_| "bad")?;
            }
            "--max-hold-min" => {
                i += 1;
                cfg.max_hold_min = args.get(i).ok_or("missing")?.parse().map_err(|_| "bad")?;
            }
            "--frames" => {
                i += 1;
                cfg.frames_per_poll = args.get(i).ok_or("missing")?.parse().map_err(|_| "bad")?;
            }
            "--max-seconds" => {
                i += 1;
                cfg.max_seconds = args.get(i).ok_or("missing")?.parse().map_err(|_| "bad")?;
            }
            other => return Err(format!("Unknown argument: {other}")),
        }
        i += 1;
    }
    Ok(cfg)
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
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Simple UTC+8 local clock display (avoids pulling chrono crate)
    let local = secs + 8 * 3600;
    let tod = local % 86400;
    let h = tod / 3600;
    let m = (tod % 3600) / 60;
    let s = tod % 60;
    let line = format!("[{h:02}:{m:02}:{s:02}] {msg}\r\n");

    // Keep log bounded (~512 KB)
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() > 512 * 1024 {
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
            "Loaded embedded YuNet in {:.1} ms | idle_check={}s poll={}s absent_lock={}s thresh={} frames={} max_hold={}m",
            t_load.elapsed().as_secs_f64() * 1000.0,
            cfg.idle_check_sec,
            cfg.poll_sec,
            cfg.absent_lock_sec,
            cfg.score_thresh,
            cfg.frames_per_poll,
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
    let start = Instant::now();
    let mut absent_since: Option<Instant> = None;
    let mut last_present: Option<bool> = None;

    while running.load(Ordering::SeqCst) {
        if cfg.max_seconds > 0.0 && start.elapsed().as_secs_f64() >= cfg.max_seconds {
            append_log(&log_path, "Reached --max-seconds, exiting cleanly.");
            break;
        }

        // Check tray pause / manual probe request
        let (paused, no_lock, force_probe) = {
            let mut st = shared.lock().unwrap();
            let p = st.is_paused();
            let nl = st.no_lock;
            let fp = st.probe_now;
            st.probe_now = false;
            (p, nl, fp)
        };

        if paused && !force_probe {
            if guard.is_active() {
                guard.set_awake(false);
                append_log(&log_path, "Paused -> released DISPLAY.");
            }
            absent_since = None;
            last_present = None;
            let mins_left = shared
                .lock()
                .unwrap()
                .paused_until
                .map(|u| (u.saturating_duration_since(Instant::now()).as_secs() + 59) / 60)
                .unwrap_or(0);
            set_status(
                &shared,
                IconKind::Paused,
                format!("状态：已暂停（剩 {mins_left} 分钟）"),
                format!("Iris: 已暂停（剩 {mins_left} 分钟）"),
            );
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }

        if power::is_workstation_locked() && !force_probe {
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

        let idle_s = power::get_idle_seconds();

        if cfg.max_hold_min > 0.0 && idle_s >= cfg.max_hold_min * 60.0 && !force_probe {
            if guard.is_active() {
                guard.set_awake(false);
                append_log(
                    &log_path,
                    &format!("Safety cap reached (idle {:.1}m >= {}m) -> released DISPLAY.", idle_s / 60.0, cfg.max_hold_min),
                );
            }
            set_status(
                &shared,
                IconKind::Paused,
                format!("状态：已达最长保亮保护（{} 分钟）", cfg.max_hold_min as u32),
                "Iris: 保亮超时，已释放息屏".into(),
            );
            std::thread::sleep(Duration::from_secs_f64(cfg.poll_sec));
            continue;
        }

        if idle_s < cfg.idle_check_sec && !force_probe {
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
            let wait = (cfg.idle_check_sec - idle_s).clamp(0.5, 2.0);
            std::thread::sleep(Duration::from_secs_f64(wait));
            continue;
        }

        let t0 = Instant::now();
        let probe = ir_camera::capture_ir_frames(
            cfg.frames_per_poll,
            4,
            Duration::from_secs(4),
            !cfg.prefer_shared,
        );
        let (present, best_score, cap_ms, inf_ms) = match probe {
            Ok((frames, _cam)) => {
                let cap_ms = t0.elapsed().as_secs_f64() * 1000.0;
                let mut best = 0.0f32;
                let mut inf_total = 0.0f64;
                for f in &frames {
                    let ti = Instant::now();
                    if let Ok(sc) = detector.detect_best_score(&f.data, f.width, f.height) {
                        if sc > best {
                            best = sc;
                        }
                    }
                    inf_total += ti.elapsed().as_secs_f64() * 1000.0;
                }
                (best >= cfg.score_thresh, best, cap_ms, inf_total)
            }
            Err(e) => {
                append_log(&log_path, &format!("IR probe skipped ({e}) -> released DISPLAY."));
                guard.set_awake(false);
                set_status(
                    &shared,
                    IconKind::Paused,
                    "状态：摄像头占用/跳过".into(),
                    "Iris: 摄像头忙碌，已暂停保持亮屏".into(),
                );
                std::thread::sleep(Duration::from_secs_f64(cfg.poll_sec));
                continue;
            }
        };

        if force_probe {
            let tag = if present { "有人" } else { "无人" };
            append_log(&log_path, &format!("MANUAL_PROBE: {tag} score={best_score:.3} cap={cap_ms:.0}ms inf={inf_ms:.1}ms"));
            set_status(
                &shared,
                if present { IconKind::Active } else { IconKind::Absent },
                format!("手动检测：{tag}（置信度 {best_score:.3}）"),
                format!("Iris: 手动检测 {tag} ({best_score:.2})"),
            );
            if idle_s < cfg.idle_check_sec {
                continue;
            }
        }

        if present {
            absent_since = None;
            guard.set_awake(true);
            if last_present != Some(true) {
                append_log(
                    &log_path,
                    &format!("PRESENT (score={best_score:.3}, cap={cap_ms:.0}ms, inf={inf_ms:.1}ms, idle={idle_s:.0}s) -> holding DISPLAY."),
                );
            }
            set_status(
                &shared,
                IconKind::Active,
                format!("状态：人在屏幕前（{best_score:.2}，保持亮屏）"),
                format!("Iris: 人在 ({best_score:.2}) — 保持亮屏"),
            );
            last_present = Some(true);
        } else {
            let since = absent_since.get_or_insert_with(Instant::now);
            let absent_for = since.elapsed().as_secs_f64();
            append_log(
                &log_path,
                &format!("ABSENT (score={best_score:.3}, {absent_for:.1}/{:.0}s, cap={cap_ms:.0}ms)", cfg.absent_lock_sec),
            );
            set_status(
                &shared,
                IconKind::Absent,
                format!("状态：未检测到人（{absent_for:.0}/{:.0}s，score {best_score:.2}）", cfg.absent_lock_sec),
                format!("Iris: 无人 ({absent_for:.0}/{:.0}s)", cfg.absent_lock_sec),
            );
            if absent_for >= cfg.absent_lock_sec {
                if guard.is_active() {
                    guard.set_awake(false);
                    append_log(&log_path, "Released DISPLAY (absent threshold reached).");
                }
                if !no_lock && !cfg.dry_run {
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
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            let lp = log_file_path();
            append_log(&lp, &format!("Arg error: {e}"));
            std::process::exit(2);
        }
    };

    let log_path = log_file_path();

    if cfg.test_once {
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        if let Ok(det) = yunet::YuNet::load() {
            if let Ok((frames, cam)) =
                ir_camera::capture_ir_frames(3, 5, Duration::from_secs(5), !cfg.prefer_shared)
            {
                let mut scores = Vec::new();
                for f in &frames {
                    scores.push(format!(
                        "{:.3}",
                        det.detect_best_score(&f.data, f.width, f.height).unwrap_or(0.0)
                    ));
                }
                append_log(&log_path, &format!("TEST_ONCE {cam} scores=[{}]", scores.join(", ")));
            }
        }
        return;
    }

    if !ensure_single_instance() {
        append_log(&log_path, "Another instance is already running, exiting.");
        return;
    }

    let running = Arc::new(AtomicBool::new(true));
    let shared = Arc::new(Mutex::new(SharedState {
        icon: IconKind::Active,
        status_text: "状态：正在初始化...".into(),
        tooltip: "Iris: 启动中...".into(),
        no_lock: cfg.no_lock,
        paused_until: None,
        probe_now: false,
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

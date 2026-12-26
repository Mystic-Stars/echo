//! daemon 的后台多端同步线程。
//!
//! daemon 本身是单线程 Win32 消息循环；同步的 SQLite 读写与 WinHTTP 请求都放在这个独立线程里，
//! 不阻塞采集、托盘和管道。线程每 5 秒醒来读一次配置（文件很小），启用自动同步时每 120 秒
//! 同步一次，失败按 30 / 60 / 120 / 240 / 300 秒退避；收到 `SyncNow` 时立即执行。
//! 云端合并改动了本机配置时，通过 `PostMessageW` 请界面线程重新读取 config.toml。

use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use echo_core::config::Config;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_APP_SYNC_RELOAD: u32 = WM_APP + 3;
const POLL: Duration = Duration::from_secs(5);
const AUTO_INTERVAL: Duration = Duration::from_secs(120);
const MAX_BACKOFF: Duration = Duration::from_secs(300);

pub struct SyncWorker {
    tx: Sender<()>,
}

impl SyncWorker {
    pub fn start(hwnd: HWND, config_path: PathBuf, db_path: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel::<()>();
        let hwnd = hwnd as usize;
        let _ = std::thread::Builder::new()
            .name("echo-sync".into())
            .spawn(move || {
                let hwnd = hwnd as HWND;
                run_loop(hwnd, &config_path, &db_path, &rx);
            });
        SyncWorker { tx }
    }

    /// 让后台线程尽快同步（设置页「立即同步」/ 保存同步设置后）。
    pub fn wake(&self) {
        let _ = self.tx.send(());
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn backoff(failures: u32) -> Duration {
    if failures == 0 {
        return AUTO_INTERVAL;
    }
    let secs = 30u64.saturating_mul(1u64 << failures.min(4));
    Duration::from_secs(secs).min(MAX_BACKOFF)
}

fn run_loop(
    hwnd: HWND,
    config_path: &std::path::Path,
    db_path: &std::path::Path,
    rx: &mpsc::Receiver<()>,
) {
    let mut last_attempt: Option<Instant> = None;
    let mut failures: u32 = 0;
    let mut force = false;
    let mut was_active = false;

    loop {
        match rx.recv_timeout(POLL) {
            Ok(()) => force = true,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let cfg = Config::load_or_default(config_path);
        let active = cfg.sync.enabled && cfg.sync.is_configured();
        if !active {
            if was_active || force {
                // 写入「未启用 / 未配置」状态，让设置页描述保持准确。
                let _ = echo_sync::service::sync_now(config_path, db_path, now_unix());
            }
            was_active = false;
            failures = 0;
            force = false;
            last_attempt = None;
            continue;
        }
        was_active = true;
        if !cfg.sync.auto_sync && !force {
            continue;
        }
        let elapsed = last_attempt.map_or(Duration::from_secs(9999), |t| t.elapsed());
        if !force && elapsed < backoff(failures) {
            continue;
        }
        force = false;
        last_attempt = Some(Instant::now());
        let now = now_unix();
        match echo_sync::service::sync_now(config_path, db_path, now) {
            Ok(outcome) => {
                failures = 0;
                if outcome.status.phase == "ok" {
                    echo_core::log_info!("多端同步完成");
                }
                if outcome.config_changed {
                    // 让 daemon 的界面线程重新读取 config.toml（主题 / 提醒等可能已随云端更新）。
                    unsafe {
                        PostMessageW(hwnd, WM_APP_SYNC_RELOAD, 0, 0);
                    }
                }
            }
            Err(e) => {
                failures = failures.saturating_add(1);
                echo_core::log_warn!("多端同步未完成（第 {failures} 次）：{e}");
            }
        }
    }
}

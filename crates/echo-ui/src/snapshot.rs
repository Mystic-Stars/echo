//! 开发用的离屏截图（只在 debug 构建里）：
//!
//! ```text
//! Echo.exe --snapshot <输出目录> [--dark] [--accent <预设>] [--size <宽>x<高>] [--scale <倍数>] [--pages home,screen,...] [--celebrate] [--daemon-ok]
//! ```
//!
//! 用软件渲染器离屏创建完整的 `AppWindow`，照常 `setup_all` 加载真实数据，依次切到每个页面，
//! 等后台查询和动画走完后各存一张 `<页面>.png`。不开窗口、不抢前台焦点，改界面时用来对照效果。
//! `--daemon-ok` 让主页把后台当作在运行（截图时没有 daemon，否则会显示「后台记录没有在运行」）。
//! 用 `ECHO_DATA_DIR` 指向一份数据副本。截图不会自动启动记录程序。

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use echo_core::config::AccentPreset;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{EventLoopProxy, Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, EventLoopError, LogicalSize};

use crate::{
    AchievementData, AppWindow, DeveloperData, Page, Router, SettingsData, SyncData, Theme,
};

pub const FLAG: &str = "--snapshot";

type Job = Box<dyn FnOnce() + Send>;

static CLOCK_OFFSET_MS: AtomicU64 = AtomicU64::new(0);
static PRETEND_DAEMON: AtomicBool = AtomicBool::new(false);

/// 截图时是否把后台当作在运行（`--daemon-ok`）。
pub fn pretend_daemon() -> bool {
    PRETEND_DAEMON.load(Ordering::Relaxed)
}

struct Proxy(Arc<Mutex<VecDeque<Job>>>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(&self, event: Job) -> Result<(), EventLoopError> {
        self.0
            .lock()
            .map_err(|_| EventLoopError::EventLoopTerminated)?
            .push_back(event);
        Ok(())
    }
}

struct SnapPlatform {
    window: Rc<MinimalSoftwareWindow>,
    // 帧间断言使用手动时钟，避免编译或并发测试占用的墙钟时间跳过动画。
    start: Option<Instant>,
    queue: Arc<Mutex<VecDeque<Job>>>,
}

#[cfg(test)]
thread_local! {
    static CLIPBOARD: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

impl Platform for SnapPlatform {
    #[cfg(test)]
    fn set_clipboard_text(&self, text: &str, _: slint::platform::Clipboard) {
        CLIPBOARD.with_borrow_mut(|value| text.clone_into(value));
    }

    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.start.map_or(Duration::ZERO, |t| t.elapsed())
            + Duration::from_millis(CLOCK_OFFSET_MS.load(Ordering::Relaxed))
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.queue.clone())))
    }
}

struct Args {
    out: PathBuf,
    dark: bool,
    accent: Option<AccentPreset>,
    width: f32,
    height: f32,
    scale: f32,
    pages: Vec<String>,
    celebrate: bool,
}

fn parse(args: &[OsString]) -> Result<Args, String> {
    let s = |i: usize| args.get(i).and_then(|a| a.to_str()).unwrap_or_default();
    let mut a = Args {
        out: PathBuf::from(args.first().ok_or("缺少输出目录")?),
        dark: false,
        accent: None,
        width: 1200.0,
        height: 780.0,
        scale: 1.0,
        pages: [
            "home",
            "screen",
            "keyboard",
            "gamepad",
            "notifications",
            "settings",
            "achievements",
            "report",
        ]
        .iter()
        .map(|p| (*p).to_owned())
        .collect(),
        celebrate: false,
    };
    let mut i = 1;
    while i < args.len() {
        match s(i) {
            "--dark" => a.dark = true,
            "--celebrate" => a.celebrate = true,
            "--daemon-ok" => PRETEND_DAEMON.store(true, Ordering::Relaxed),
            "--accent" => {
                i += 1;
                a.accent = Some(AccentPreset::parse(s(i)).ok_or("无法识别的强调色")?);
            }
            "--size" => {
                i += 1;
                let (w, h) = s(i).split_once('x').ok_or("尺寸格式是 宽x高")?;
                a.width = w.parse().map_err(|_| "宽度不是数字")?;
                a.height = h.parse().map_err(|_| "高度不是数字")?;
            }
            "--scale" => {
                i += 1;
                a.scale = s(i).parse().map_err(|_| "倍数不是数字")?;
                if !(1.0..=4.0).contains(&a.scale) {
                    return Err("倍数应在 1 到 4 之间".into());
                }
            }
            "--pages" => {
                i += 1;
                a.pages = s(i).split(',').map(str::to_owned).collect();
            }
            other => return Err(format!("未知参数：{other}")),
        }
        i += 1;
    }
    Ok(a)
}

fn page_of(name: &str) -> Option<Page> {
    Some(match name {
        "home" => Page::Home,
        "screen" | "screen-treemap" | "screen-day" | "screen-month" => Page::Screen,
        "keyboard" => Page::Keyboard,
        "gamepad" => Page::Gamepad,
        "notifications" => Page::Notifications,
        "settings"
        | "settings-record"
        | "settings-folders"
        | "settings-sync"
        | "settings-sync-edit"
        | "settings-sync-key"
        | "settings-sync-key-preview"
        | "settings-sync-quark"
        | "settings-sync-snapshots"
        | "settings-sync-provider-picker"
        | "settings-sync-browser-login"
        | "settings-privacy"
        | "settings-privacy-confirm"
        | "settings-about"
        | "developer" => Page::Settings,
        "achievements" => Page::Achievements,
        "report" => Page::Report,
        _ => return None,
    })
}

/// 命令行是 `--snapshot ...` 时截图并返回退出码；否则返回 `None`。
pub fn run_if_requested() -> Option<i32> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.first().is_none_or(|a| a != FLAG) {
        return None;
    }
    Some(match parse(&args[1..]) {
        Ok(a) => match run(&a) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("snapshot: {e}");
                3
            }
        },
        Err(e) => {
            eprintln!("snapshot: {e}");
            1
        }
    })
}

fn run(a: &Args) -> Result<(), String> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    slint::platform::set_platform(Box::new(SnapPlatform {
        window: window.clone(),
        start: Some(Instant::now()),
        queue: queue.clone(),
    }))
    .map_err(|e| e.to_string())?;

    let family = crate::fonts::register();
    let ctx = crate::app::AppCtx::load();
    let ui = AppWindow::new().map_err(|e| e.to_string())?;
    ui.global::<Theme>().set_font_family(family.into());
    crate::theme::apply(&ui, &ctx.config().appearance);
    let theme = ui.global::<Theme>();
    theme.set_dark(a.dark);
    if let Some(acc) = a.accent {
        theme.set_use_custom_accent(false);
        theme.set_accent_preset(acc.index() as i32);
    }
    {
        let c = ctx.clone();
        ui.global::<Router>()
            .on_navigated(move |page| c.page_shown(page));
    }
    crate::pages::setup_all(&ui, &ctx);
    if !a.celebrate {
        ui.global::<AchievementData>().set_celebrate_visible(false);
    }

    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: a.scale,
    });
    window.set_size(LogicalSize::new(a.width, a.height));
    ui.show().map_err(|e| e.to_string())?;
    ctx.page_shown(Page::Home);

    let pump = |ms: u64| {
        let end = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < end {
            let jobs: Vec<Job> = queue
                .lock()
                .map(|mut q| q.drain(..).collect())
                .unwrap_or_default();
            for j in jobs {
                j();
            }
            CLOCK_OFFSET_MS.fetch_add(200, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    pump(600);

    std::fs::create_dir_all(&a.out).map_err(|e| e.to_string())?;
    for name in &a.pages {
        let Some(page) = page_of(name) else {
            return Err(format!("未知页面：{name}"));
        };
        if page == Page::Settings {
            ui.global::<SettingsData>()
                .set_section(match name.as_str() {
                    "settings-record" | "settings-folders" => 1,
                    "settings-sync"
                    | "settings-sync-edit"
                    | "settings-sync-key"
                    | "settings-sync-key-preview"
                    | "settings-sync-quark"
                    | "settings-sync-snapshots"
                    | "settings-sync-provider-picker"
                    | "settings-sync-browser-login" => 2,
                    "settings-privacy" | "settings-privacy-confirm" => 3,
                    "settings-about" => 4,
                    "developer" => {
                        let dev = ui.global::<DeveloperData>();
                        dev.set_enabled(true);
                        5
                    }
                    _ => 0,
                });
        }
        if page == Page::Gamepad {
            ui.global::<Router>().set_show_gamepad(true);
        }
        if page == Page::Report {
            crate::pages::report::open(&ui, 0, Page::Screen);
        } else {
            ui.global::<Router>().invoke_go(page);
        }
        pump(900);
        match name.as_str() {
            "screen-day" => ui.global::<crate::ScreenData>().invoke_select_mode(0),
            "screen-month" => ui.global::<crate::ScreenData>().invoke_select_mode(2),
            "screen-treemap" | "settings-folders" => {
                ui.window().take_snapshot().map_err(|e| e.to_string())?;
                ui.window().dispatch_event(WindowEvent::PointerScrolled {
                    position: slint::LogicalPosition::new(480., 310.),
                    delta_x: 0.,
                    delta_y: if name == "screen-treemap" {
                        -500.
                    } else {
                        -10_000.
                    },
                });
            }
            "settings-sync-edit" => {
                ui.global::<SyncData>().invoke_sync_configure_provider(0);
            }
            "settings-privacy-confirm" => {
                ui.global::<SettingsData>().set_confirm_encryption(true);
            }
            "settings-sync-key" | "settings-sync-key-preview" => {
                let d = ui.global::<SyncData>();
                d.invoke_sync_configure_provider(0);
                d.set_encrypt_draft(true);
                d.set_recovery_key("".into());
                d.invoke_generate_key();
                if name == "settings-sync-key-preview" {
                    d.set_key_backed_up(true);
                    d.set_sync_preview_ok(true);
                    d.set_sync_preview_text("本地 31 天 · 云端 21 天（1 台其他设备）· 合并后 52 天。将使用独立的加密文件，旧明文由你在存储服务中清理。".into());
                }
            }
            "settings-sync-quark" => {
                ui.global::<SyncData>().invoke_sync_configure_provider(3);
            }
            "settings-sync-snapshots" => {
                ui.global::<SyncData>().invoke_sync_open_snapshots();
            }
            "settings-sync-browser-login" => {
                ui.global::<SyncData>().invoke_sync_configure_provider(3);
                let d = ui.global::<SyncData>();
                d.set_sync_login_busy(true);
                d.set_sync_login_text("已打开默认浏览器，请在浏览器中确认夸克授权…".into());
            }
            "settings-sync-provider-picker" => {
                ui.global::<SyncData>().invoke_sync_open_provider_picker();
            }
            _ => {}
        }
        pump(350);
        let shot = ui.window().take_snapshot().map_err(|e| e.to_string())?;
        let path = a.out.join(format!("{name}.png"));
        crate::pages::report::png_out::write_rgb(
            &path,
            shot.width(),
            shot.height(),
            shot.as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        println!("{}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod import_test;
#[cfg(test)]
mod settings_test;

/// Slint 平台、数据目录和 IPC 名称按测试进程隔离。
#[cfg(test)]
fn isolated_test(name: &str) -> Option<std::path::PathBuf> {
    if std::env::var("ECHO_SNAPSHOT_CHILD").as_deref() != Ok(name) {
        let dir = std::env::temp_dir().join(format!(
            "echo-ui-test-{}-{}",
            std::process::id(),
            time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env("ECHO_SNAPSHOT_CHILD", name)
            .env("ECHO_NO_DAEMON", "1")
            .env("ECHO_DATA_DIR", &dir)
            .args(["--exact", name, "--nocapture"])
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::remove_dir_all(dir).unwrap();
        return None;
    }
    let dir = echo_core::paths::data_dir().unwrap();
    assert!(
        dir.starts_with(std::env::temp_dir())
            && dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("echo-ui-test-")
    );
    assert!(!dir.join("echo.db").exists());
    Some(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Layout;
    use slint::{LogicalPosition, platform::PointerEventButton};

    #[test]
    fn sidebar_and_settings_interactions() {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(SnapPlatform {
            window: window.clone(),
            start: None,
            queue: Arc::default(),
        }))
        .unwrap();
        let ui = AppWindow::new().unwrap();
        ui.global::<Theme>().set_system_reduce_motion(true);
        window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1. });
        window.set_size(LogicalSize::new(1200., 780.));
        ui.show().unwrap();
        let layout = ui.global::<Layout>();
        let click = |x: f32, y: f32| {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
            CLOCK_OFFSET_MS.fetch_add(600, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
        };
        slint::platform::update_timers_and_animations();
        ui.window().take_snapshot().unwrap();
        assert_eq!(layout.get_content_width(), 1071.);
        click(32., 120.);
        assert_eq!(ui.global::<Router>().get_current(), Page::Screen);
        let refreshed = Rc::new(std::cell::RefCell::new(Vec::new()));
        let sections = refreshed.clone();
        ui.global::<SettingsData>()
            .on_refresh_section(move |i| sections.borrow_mut().push(i));
        click(32., 752.);
        assert_eq!(ui.global::<Router>().get_current(), Page::Settings);
        click(150., 220.);
        let data = ui.global::<SettingsData>();
        assert_eq!(data.get_section(), 2);
        assert!(data.get_can_start());
        data.set_picking(true);
        assert!(!data.get_can_start());
        data.set_picking(false);
        data.set_confirm_import(true);
        assert!(!data.get_can_start());
        let _ = ui.window().take_snapshot().unwrap();
        data.set_importing(true);
        data.set_confirm_import(false);
        assert!(!data.get_can_start());
        data.set_importing(false);
        data.set_exporting(true);
        assert!(!data.get_can_start());
        data.set_exporting(false);
        data.set_confirm_delete(true);
        assert!(!data.get_can_start());
        data.set_confirm_delete(false);
        data.set_deleting(true);
        assert!(!data.get_can_start());
        data.set_deleting(false);
        assert!(data.get_can_start());
        click(32., 120.);
        click(32., 752.);
        assert_eq!(*refreshed.borrow(), [0, 2, 2]);
        click(150., 128.);
        assert_eq!(ui.global::<SettingsData>().get_section(), 0);
        let chosen = Rc::new(std::cell::Cell::new(-1));
        let selected = chosen.clone();
        ui.global::<SettingsData>()
            .on_set_theme(move |i| selected.set(i));
        click(740., 200.);
        assert_eq!(chosen.get(), 1);
        click(150., 356.);
        assert_eq!(ui.global::<SettingsData>().get_section(), 5);
        let dev = ui.global::<DeveloperData>();
        assert!(!dev.get_enabled());
        click(1148., 140.);
        assert!(dev.get_enabled());
        click(1110., 254.);
        CLIPBOARD.with_borrow(|text| assert!(text.contains("1200 × 780"), "{text:?}"));
        ui.global::<Theme>().set_system_reduce_motion(false);
        click(1148., 444.);
        assert!(dev.get_show_size());
        click(1148., 508.);
        assert!(ui.global::<Theme>().get_reduce_motion());
        // 模拟今天：前一天 / 后一天 / 回到今天都把新的偏移交给 Rust
        let offsets = Rc::new(std::cell::RefCell::new(Vec::new()));
        let got = offsets.clone();
        dev.on_set_date_offset(move |d| got.borrow_mut().push(d));
        click(1046., 572.);
        click(860., 572.);
        assert_eq!(*offsets.borrow(), [1, -1]);
        dev.set_date_offset(3);
        click(1124., 572.);
        assert_eq!(offsets.borrow().last(), Some(&0));
        dev.set_date_offset(0);
        click(1110., 636.);
        assert!(dev.get_preview());
        assert!(!ui.global::<AchievementData>().get_celebrate_visible());
        window.dispatch_event(WindowEvent::KeyPressed {
            text: slint::platform::Key::Escape.into(),
        });
        assert!(!dev.get_preview());
        click(1148., 140.);
        assert!(!dev.get_enabled());
        assert!(!dev.get_show_size());
        assert!(!ui.global::<Theme>().get_preview_reduce_motion());
        window.set_size(LogicalSize::new(960., 640.));
        slint::platform::update_timers_and_animations();
        assert!(layout.get_compact());
        assert_eq!(layout.get_content_width(), 831.);

        // 紧凑布局下通知页足够长。验证滚轮确实移动了内容，切页后仍能恢复原滚动位置。
        let advance = |ms| {
            CLOCK_OFFSET_MS.fetch_add(ms, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
            let shot = ui.window().take_snapshot().unwrap();
            // 只比较标题所在区域，避开侧栏、滚动条和预览插画。
            shot.as_slice()
                .chunks_exact(shot.width() as usize)
                .skip(50)
                .take(180)
                .flat_map(|row| row[90..400].iter().copied())
                .collect::<Vec<_>>()
        };
        let router = ui.global::<Router>();
        router.invoke_go(Page::Notifications);
        let top = advance(600);
        window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(480., 310.),
            delta_x: 0.,
            delta_y: -120.,
        });
        let scrolled = advance(600);
        assert!(top != scrolled, "滚动后标题区域应发生变化");
        router.invoke_go(Page::Screen);
        advance(600);
        router.invoke_go(Page::Notifications);
        assert!(advance(60) != scrolled, "再次进入页面时仍应有淡入过渡");
        assert!(advance(600) == scrolled, "返回通知页后滚动位置应保持不变");

        verify_timeline_and_long_table(&ui, &window);
    }

    // Slint 的事件代理只能注册一次，复用上面的离屏窗口和紧凑布局。
    fn verify_timeline_and_long_table(ui: &AppWindow, window: &MinimalSoftwareWindow) {
        use crate::{
            HomeData, ScreenAppRow, ScreenData, ScreenTreemapBlock, TimelineSegment, TooltipState,
        };
        use slint::{Model, ModelRc, VecModel};

        let advance = |ms| {
            CLOCK_OFFSET_MS.fetch_add(ms, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
        };
        let router = ui.global::<Router>();
        ui.global::<Theme>().set_system_reduce_motion(true);
        crate::pages::timeline::setup(ui);
        let home = ui.global::<HomeData>();
        home.set_has_data(true);
        home.set_loading(false);
        home.set_timeline(VecModel::from_slice(&[
            TimelineSegment {
                start: 0.0,
                end: 0.4,
                app_id: 1,
                tip: "A".into(),
            },
            TimelineSegment {
                start: 0.4,
                end: 0.8,
                app_id: 2,
                tip: "B".into(),
            },
        ]));
        router.invoke_go(Page::Home);
        advance(1);
        advance(600);
        let color = ui.global::<Theme>().get_data().row_data(1).unwrap();
        let find_color = |x: usize| {
            let shot = ui.window().take_snapshot().unwrap();
            shot.as_slice()
                .chunks_exact(shot.width() as usize)
                .enumerate()
                .find_map(|(y, row)| {
                    let p = row[x];
                    (p.r == color.red() && p.g == color.green() && p.b == color.blue())
                        .then_some(y as f32)
                })
        };
        let y = find_color(250).expect("时间色带应按应用颜色绘制") + 5.;
        let tip = ui.global::<TooltipState>();
        // 等待悬停延迟和淡入结束，检查提示框实际绘制的位置。
        let check_tooltip = |x, y, sample_x: usize| {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, y),
            });
            advance(1);
            advance(400);
            ui.window().take_snapshot().unwrap();
            advance(200);
            let shot = ui.window().take_snapshot().unwrap();
            assert!(tip.get_shown());
            assert!(tip.get_anchor_width() > 0. && tip.get_anchor_height() > 0.);
            let background = ui.global::<Theme>().get_text();
            let pixel = shot.as_slice()[y as usize * shot.width() as usize + sample_x];
            assert_eq!(
                (pixel.r, pixel.g, pixel.b),
                (background.red(), background.green(), background.blue()),
                "悬停 ({x}, {y}) 时，({sample_x}, {y}) 应在提示框内"
            );
        };
        // 取按钮右侧提示框的内边距，避开文字。
        check_tooltip(32., 120., 66);
        for (x, text) in [(250., "A"), (600., "B"), (880., "")] {
            window.dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(x, y),
            });
            advance(1);
            advance(400);
            assert_eq!(tip.get_shown(), !text.is_empty());
            if !text.is_empty() {
                assert_eq!(tip.get_text(), text);
            }
        }

        let screen = ui.global::<ScreenData>();
        screen.set_has_data(true);
        screen.set_loading(false);
        let bar = crate::ScreenBar {
            tip: "12月19日 周六 · 25 分钟\nMicrosoft Edge Beta  13 分钟\nEcho  12 分钟".into(),
            ..Default::default()
        };
        screen.set_bars(ModelRc::new(VecModel::from(vec![bar; 7])));
        screen.set_apps(ModelRc::new(VecModel::from(
            (0..300)
                .map(|i| ScreenAppRow {
                    app_id: 8 * i + 1,
                    name: format!("Test {i}").into(),
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )));
        let opened = Rc::new(std::cell::Cell::new(0));
        let selected = opened.clone();
        screen.on_open_app(move |id| selected.set(id));
        router.invoke_go(Page::Screen);
        advance(1);
        advance(600);
        ui.window().take_snapshot().unwrap();
        ui.global::<Theme>().set_dark(true);
        // 周六的长提示在右侧放不下，应贴着该列左边显示。
        check_tooltip(747., 394., 684);
        ui.global::<Theme>().set_dark(false);

        // 由真实渲染位置命中拼图。同一行的「其他」不能触发应用详情。
        window.set_size(LogicalSize::new(960., 1350.));
        screen.set_treemap(VecModel::from_slice(&[
            ScreenTreemapBlock {
                app_id: 73,
                name: "Editor".into(),
                width: 320.,
                height: 200.,
                ..Default::default()
            },
            ScreenTreemapBlock {
                other: true,
                name: "其他".into(),
                x: 325.,
                width: 320.,
                height: 200.,
                ..Default::default()
            },
        ]));
        advance(1);
        advance(600);
        let y = find_color(240).expect("时长拼图应绘制应用色块") + 80.;
        for x in [240., 560.] {
            let position = LogicalPosition::new(x, y);
            let button = PointerEventButton::Left;
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
            assert_eq!(opened.get(), 73);
        }
        window.set_size(LogicalSize::new(960., 640.));
        advance(600);
        ui.window().take_snapshot().unwrap();
        window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(480., 310.),
            delta_x: 0.,
            delta_y: -10000.,
        });
        advance(600);
        let y = find_color(120).expect("快速滚动后应用行仍应显示") + 5.;
        let position = LogicalPosition::new(120., y);
        let button = PointerEventButton::Left;
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        assert!(
            opened.get() > 8 * 150,
            "应打开滚动后可见的应用，实际为 {}",
            opened.get()
        );
    }
}

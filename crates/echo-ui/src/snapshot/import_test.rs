//! 子进程隔离环境变量、单实例锁和数据库，使用真实 Slint 回调。
use super::*;
use crate::MigrationData;
use slint::Model;
use std::path::Path;

#[test]
fn migration_roundtrip() {
    if std::env::var_os("ECHO_IMPORT_TEST_CHILD").is_none() {
        let dir = std::env::temp_dir().join(format!(
            "echo-migration-{}-{}",
            std::process::id(),
            time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env("ECHO_IMPORT_TEST_CHILD", "1")
            .env("ECHO_DATA_DIR", &dir)
            .args([
                "--exact",
                "snapshot::import_test::migration_roundtrip",
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::remove_dir_all(dir).unwrap();
        return;
    }
    let dir = echo_core::paths::data_dir().unwrap();
    assert!(
        dir.starts_with(std::env::temp_dir())
            && dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("echo-migration-")
    );
    assert!(!dir.join("echo.db").exists());
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    slint::platform::set_platform(Box::new(SnapPlatform {
        window: window.clone(),
        start: Instant::now(),
        queue: queue.clone(),
    }))
    .unwrap();
    let family = crate::fonts::register();
    let ctx = crate::app::AppCtx::load();
    let ui = AppWindow::new().unwrap();
    ui.global::<Theme>().set_font_family(family.into());
    let c = ctx.clone();
    ui.global::<Router>().on_navigated(move |p| c.page_shown(p));
    crate::pages::setup_all(&ui, &ctx);
    window.set_size(LogicalSize::new(1120., 780.));
    ui.show().unwrap();
    let m = ui.global::<MigrationData>();
    let pump = |ms: u64| {
        let start = Instant::now();
        loop {
            let jobs: Vec<Job> = queue.lock().unwrap().drain(..).collect();
            for j in jobs {
                j()
            }
            CLOCK_OFFSET_MS.fetch_add(200, Ordering::Relaxed);
            slint::platform::update_timers_and_animations();
            if start.elapsed() >= Duration::from_millis(ms) && m.get_busy().is_empty() {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(m.get_error().is_empty(), "{}", m.get_error());
    };
    let shot = |name: &str| {
        pump(350);
        let frame = ui.window().take_snapshot().unwrap();
        if let Some(out) = std::env::var_os("ECHO_IMPORT_UI_SHOTS") {
            let p = Path::new(&out).join(format!("{name}.png"));
            crate::pages::report::png_out::write_rgb(
                &p,
                frame.width(),
                frame.height(),
                frame.as_bytes(),
            )
            .unwrap();
        }
    };
    ui.global::<Router>().invoke_go(Page::Settings);
    let settings = ui.global::<SettingsData>();
    settings.set_section(2);
    settings.invoke_import_json();
    shot("sources");
    assert!(m.get_open());
    let db = echo_core::Db::open(&dir.join("echo.db")).unwrap();
    let record = ctx.config().record.clone();
    let conflict = time::macros::date!(2025 - 12 - 03);
    let start = echo_core::daytime::day_start_ts(conflict, record.day_start(), &record.time_zone());
    db.conn()
        .execute(
            "INSERT INTO input_minute (minute_ts,app_id,keys,lclick) VALUES (?1,0,1800,120)",
            [start],
        )
        .unwrap();
    // 用系统自带应用验证真实图标复用，避免依赖第三方软件安装。
    for (file, name) in [
        (r"C:\Windows\explorer.exe", "explorer.exe"),
        (r"C:\Windows\System32\notepad.exe", "notepad.exe"),
    ] {
        let exe = Path::new(file);
        if exe.exists() {
            let icon = crate::pages::archive::local_icon(exe);
            db.ensure_app(
                &echo_core::model::NewApp {
                    exe_path: file.to_string(),
                    exe_name: name.into(),
                    display_name: None,
                    icon,
                },
                start,
            )
            .unwrap();
        }
    }
    drop(db);
    let keys = r#"{
        "version":1, "scope":"currentDevice",
        "history":{
            "2025-12-01":{"keyPresses":4600,"keyPressCounts":{"A":4500,"Ctrl+C":100},
              "leftClicks":320,"sideBackClicks":16,"mouseDistance":856.9},
            "2025-12-02":{"keyPresses":5400,"keyPressCounts":{"S":4800,"G":600},
              "leftClicks":380,"sideForwardClicks":20,
              "appStats":{"notepad":{"appName":"notepad","displayName":"记事本","keyPresses":5400,"leftClicks":380}}},
            "2025-12-03":{"keyPresses":2400,"leftClicks":160,"sideBackClicks":8}
        }}"#;
    let csv = "Date,App,Description,Seconds,Category
2025-12-01,notepad,记事本,12600,工具
2025-12-02,notepad,记事本,7200,工具
2025-12-02,explorer,文件资源管理器,9000,系统";
    for (i, (file, content)) in [("data.json", keys), ("data.csv", csv)]
        .into_iter()
        .enumerate()
    {
        let path = dir.join(file);
        std::fs::write(&path, content).unwrap();
        crate::pages::settings::migration::inspect(&ui, &ctx, path.clone());
        pump(300);
        assert_eq!(m.get_stage(), 1);
        assert_eq!(m.get_count(), 2);
        if i == 0 {
            assert_eq!(m.get_days().row_count(), 3);
        }
        shot(if i == 0 { "key-preview" } else { "tai-preview" });
        // 文件在用户核对期间被改动，提交仍使用同一份预览快照。
        std::fs::write(&path, "{}").unwrap();
        m.invoke_action("commit".into());
        pump(300);
        assert_eq!(m.get_stage(), 3);
        m.invoke_action("view".into());
        shot(if i == 0 { "keys" } else { "usage" });
        if i == 0 {
            let k = ui.global::<crate::KeyboardData>();
            assert_eq!(k.get_total_keys(), 5400.);
            k.set_period(2);
            k.invoke_period_changed(2);
            shot("keyboard-month");
            assert_eq!(k.get_total_keys(), 11800.);
            assert_eq!(
                ui.global::<crate::ArchiveData>()
                    .get_input_days()
                    .row_count(),
                31
            );
        } else {
            assert_eq!(
                ui.global::<crate::ArchiveData>()
                    .get_usage_apps()
                    .row_count(),
                2
            );
        }
        ui.global::<Router>().invoke_go(Page::Settings);
        m.invoke_action("back".into());
        pump(300);
        assert_eq!(m.get_stage(), 2);
        assert_eq!(m.get_history().row_count(), i + 1);
        m.invoke_action("back".into());
        ui.global::<Theme>().set_dark(true);
        window.set_size(LogicalSize::new(940., 680.));
    }
    m.invoke_action("history".into());
    shot("history");
    m.invoke_show_batch(0);
    m.set_stage(4);
    m.invoke_action("undo".into());
    pump(300);
    m.invoke_action("history".into());
    pump(300);
    assert_eq!(m.get_history().row_count(), 1);
}

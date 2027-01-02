//! 真实设置回调及首次同步的集成回归。只在回环地址使用临时凭据。

use super::*;
use crate::KeyboardData;
use echo_core::config::{Config, FontSize, GamepadMode, KeyboardLayout, SyncProvider};
use slint::Model;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

#[test]
fn preferences_and_first_sync() {
    let Some(dir) = isolated_test("snapshot::settings_test::preferences_and_first_sync") else {
        return;
    };
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    slint::platform::set_platform(Box::new(SnapPlatform {
        window: window.clone(),
        start: Some(Instant::now()),
        queue: queue.clone(),
    }))
    .unwrap();
    crate::fonts::register();
    let mut config = Config::default();
    config.update.auto_check = false;
    config.save(&dir.join("config.toml")).unwrap();
    let ctx = crate::app::AppCtx::load();
    let ui = AppWindow::new().unwrap();
    crate::pages::setup_all(&ui, &ctx);
    window.set_size(LogicalSize::new(960., 640.));
    ui.show().unwrap();
    let data = ui.global::<SettingsData>();
    let theme = ui.global::<Theme>();
    let keyboard = ui.global::<KeyboardData>();
    assert_eq!(keyboard.get_layout_options().row_count(), 8);
    keyboard.invoke_layout_changed(KeyboardLayout::Compact65.index() as i32);
    data.invoke_set_font_size(FontSize::ExtraLarge.index() as i32);
    data.invoke_set_custom_accent("#40a784".into());
    assert_eq!(theme.get_font_scale(), 1.2);
    assert!(theme.get_use_custom_accent());
    for dark in [false, true] {
        theme.set_dark(dark);
        for level in 1..=4 {
            let bg = theme.invoke_heat_color(level);
            let ink = theme.invoke_heat_ink(level);
            assert_eq!(theme.invoke_contrast_ink(bg), ink);
        }
    }
    let saved = Config::load(&dir.join("config.toml")).unwrap();
    assert_eq!(saved.appearance.keyboard_layout, KeyboardLayout::Compact65);
    assert_eq!(saved.appearance.custom_accent.as_deref(), Some("#40A784"));
    data.invoke_set_custom_accent("bogus".into());
    assert!(!data.get_custom_accent_error().is_empty());
    assert_eq!(*ctx.config(), saved);
    data.invoke_filter_fonts("no_such_font_92054".into());
    assert_eq!(data.get_font_options().row_count(), 0);
    data.invoke_filter_fonts("".into());
    assert!(data.get_font_options().row_count() > 0);
    data.invoke_set_accent(1);
    assert!(!theme.get_use_custom_accent());

    assert!(ctx.update_record(|r| {
        r.excluded_paths = vec![r"D:\Games".into(), r"\\server\private".into()];
    }));
    crate::pages::settings::load_from_config(&ui, &ctx);
    assert_eq!(data.get_excluded_paths().row_count(), 2);
    data.invoke_remove_excluded_path("d:/games/".into());
    assert_eq!(data.get_excluded_paths().row_count(), 1);
    assert_eq!(
        data.get_excluded_paths().row_data(0).unwrap(),
        r"\\server\private"
    );
    assert_eq!(
        Config::load(&dir.join("config.toml"))
            .unwrap()
            .record
            .excluded_paths,
        [r"\\server\private"]
    );

    let path = dir.join("config.toml");
    let mut latest = Config::load(&path).unwrap();
    latest.record.excluded_paths.push(r"C:\private".into());
    latest.save(&path).unwrap();
    assert!(ctx.update_record(|r| r.idle_minutes = 10));
    assert_eq!(
        ctx.config().record.excluded_paths,
        latest.record.excluded_paths
    );
    let current = ctx.config().clone();
    std::fs::write(&path, "[record").unwrap();
    data.set_auto_update(true);
    data.invoke_set_auto_update(true);
    assert!(!data.get_auto_update());
    assert!(data.get_update_save_failed());
    data.invoke_remove_excluded_path(r"C:\private".into());
    assert!(data.get_record_failed());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[record");
    assert_eq!(*ctx.config(), current);
    current.save(&path).unwrap();
    data.invoke_remove_excluded_path(r"C:\private".into());
    assert!(!data.get_record_failed());

    assert!(!keyboard.get_capture_all_shortcuts());
    keyboard.invoke_set_capture_all_shortcuts(true);
    assert!(
        Config::load(&dir.join("config.toml"))
            .unwrap()
            .record
            .shortcut_capture_all
    );
    keyboard.invoke_set_capture_all_shortcuts(false);
    assert!(
        keyboard
            .invoke_edit_shortcut("add".into(), "Ctrl+Numpad+".into())
            .is_empty()
    );
    assert_eq!(
        keyboard.get_allowlist().row_data(0).unwrap(),
        "Ctrl+NumpadAdd"
    );
    assert!(
        !keyboard
            .invoke_edit_shortcut("add".into(), "Shift+A".into())
            .is_empty()
    );

    let sync = ui.global::<SyncData>();
    assert_eq!(sync.get_sync_cloud_options().row_count(), 5);
    assert_eq!(sync.get_sync_server_options().row_count(), 5);
    sync.invoke_sync_configure_provider(SyncProvider::WebDavCompat.index() as i32);
    sync.invoke_sync_preview();
    assert!(!sync.get_sync_preview_ok());
    assert!(!sync.get_sync_preview_text().is_empty());

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/echo/", server.local_addr().unwrap());
    let serving = std::thread::spawn(move || {
        // 首次明文配置和升级到加密时，预览和保存复核各发一次只读请求。
        for _ in 0..4 {
            let (mut stream, _) = server.accept().unwrap();
            let mut input = BufReader::new(&stream);
            let mut first = String::new();
            input.read_line(&mut first).unwrap();
            assert!(first.starts_with("PROPFIND /echo/ "), "{first}");
            let mut size = 0;
            for line in input.by_ref().lines() {
                let header = line.unwrap().to_ascii_lowercase();
                if header.is_empty() {
                    break;
                }
                if let Some(n) = header.strip_prefix("content-length:") {
                    size = n.trim().parse().unwrap();
                }
            }
            input.read_exact(&mut vec![0; size]).unwrap();
            let body = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/echo/</d:href></d:response></d:multistatus>"#;
            write!(stream,"HTTP/1.1 207 Multi-Status\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let finish = || {
        let start = Instant::now();
        while sync.get_sync_busy() {
            let jobs: Vec<Job> = queue.lock().unwrap().drain(..).collect();
            for job in jobs {
                job();
            }
            slint::platform::update_timers_and_animations();
            assert!(start.elapsed() < Duration::from_secs(15));
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    sync.set_sync_endpoint(endpoint.clone().into());
    sync.set_sync_username("test".into());
    sync.set_sync_password("temporary-test-only".into());
    sync.invoke_sync_preview();
    finish();
    assert!(
        sync.get_sync_preview_ok(),
        "{}",
        sync.get_sync_preview_text()
    );
    assert!(!echo_sync::store::credentials_path().unwrap().exists());
    sync.invoke_sync_save();
    finish();
    assert!(sync.get_sync_enabled(), "{}", sync.get_sync_preview_text());
    let saved = Config::load(&dir.join("config.toml")).unwrap();
    assert_eq!(saved.sync.endpoint, endpoint);
    assert!(saved.sync.enabled && saved.sync.is_configured());
    assert!(
        echo_sync::store::load_credentials(&saved.sync)
            .unwrap()
            .is_some()
    );
    sync.invoke_sync_configure_provider(SyncProvider::WebDavCompat.index() as i32);
    sync.set_encrypt_draft(true);
    sync.invoke_generate_key();
    let code = sync.get_recovery_key();
    let key = echo_sync::encryption::SyncKey::parse(&code).unwrap();
    assert!(sync.get_key_generated());
    sync.invoke_sync_preview();
    finish();
    assert!(
        sync.get_sync_preview_ok(),
        "{}",
        sync.get_sync_preview_text()
    );
    sync.invoke_sync_save();
    assert!(!sync.get_sync_busy());
    assert!(!Config::load(&path).unwrap().sync.end_to_end);
    sync.set_key_backed_up(true);
    sync.invoke_sync_save();
    finish();
    assert!(
        sync.get_sync_encrypted(),
        "{}",
        sync.get_sync_preview_text()
    );
    assert!(sync.get_recovery_key().is_empty());
    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains(code.as_str())
    );
    let saved = Config::load(&path).unwrap();
    let (login, saved_key) = echo_sync::store::load_credentials(&saved.sync)
        .unwrap()
        .unwrap();
    assert_eq!(login.password, "temporary-test-only");
    assert!(saved_key.as_ref() == Some(&key));
    sync.invoke_sync_configure_provider(SyncProvider::WebDavCompat.index() as i32);
    assert!(sync.get_encrypt_draft());
    assert!(sync.get_recovery_key() == code);
    sync.invoke_sync_cancel_edit();
    assert!(sync.get_recovery_key().is_empty());
    serving.join().unwrap();
    sync.invoke_sync_disable();
    assert!(!Config::load(&dir.join("config.toml")).unwrap().sync.enabled);

    let router = ui.global::<Router>();
    assert_eq!(
        data.get_gamepad_mode_index(),
        GamepadMode::Auto.index() as i32
    );
    assert!(!router.get_show_gamepad());

    data.invoke_set_gamepad_mode(GamepadMode::On.index() as i32);
    assert!(router.get_show_gamepad());
    assert_eq!(Config::load(&path).unwrap().record.gamepad, GamepadMode::On);

    router.invoke_go(Page::Gamepad);
    assert_eq!(router.get_current(), Page::Gamepad);
    data.invoke_set_gamepad_mode(GamepadMode::Off.index() as i32);
    assert!(!router.get_show_gamepad());
    assert_eq!(router.get_current(), Page::Home);
    assert_eq!(
        Config::load(&path).unwrap().record.gamepad,
        GamepadMode::Off
    );

    {
        let db = echo_core::Db::open(&dir.join("echo.db")).unwrap();
        db.conn()
            .execute(
                "INSERT INTO gamepad_minute(minute_ts, app_id, buttons) VALUES(60, 1, 12)",
                [],
            )
            .unwrap();
    }
    ctx.release_database();
    data.invoke_set_gamepad_mode(GamepadMode::Auto.index() as i32);
    assert!(router.get_show_gamepad());
    assert_eq!(
        Config::load(&path).unwrap().record.gamepad,
        GamepadMode::Auto
    );

    // 模拟清空历史记录后，自动模式刷新应隐藏手柄入口。
    {
        let db = echo_core::Db::open(&dir.join("echo.db")).unwrap();
        echo_core::export::delete_all_data(&db).unwrap();
    }
    crate::pages::gamepad::refresh_visibility(&ui, &ctx);
    assert!(!router.get_show_gamepad());

    // 数据库文件存在但无法打开时，自动模式保守保留入口，避免误隐已有历史；关闭模式仍隐藏。
    ctx.release_database();
    std::fs::write(dir.join("echo.db"), b"not a sqlite file").unwrap();
    crate::pages::gamepad::refresh_visibility(&ui, &ctx);
    assert!(router.get_show_gamepad());
    data.invoke_set_gamepad_mode(GamepadMode::Off.index() as i32);
    assert!(!router.get_show_gamepad());
    ctx.release_database();

    ctx.pipe.finish();
    ui.hide().unwrap();
}

#[test]
fn database_toggle_verifies_storage_and_releases_readers() {
    let Some(dir) = isolated_test(
        "snapshot::settings_test::database_toggle_verifies_storage_and_releases_readers",
    ) else {
        return;
    };
    let mut config = Config::default();
    config.update.auto_check = false;
    config.save(&dir.join("config.toml")).unwrap();
    let path = dir.join("echo.db");
    echo_core::Db::open(&path)
        .unwrap()
        .meta_set("history", "preserved")
        .unwrap();
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    slint::platform::set_platform(Box::new(SnapPlatform {
        window: window.clone(),
        start: Some(Instant::now()),
        queue: queue.clone(),
    }))
    .unwrap();
    crate::fonts::register();
    let ctx = crate::app::AppCtx::load();
    let ui = AppWindow::new().unwrap();
    crate::pages::setup_all(&ui, &ctx);
    window.set_size(LogicalSize::new(960., 640.));
    ui.show().unwrap();
    let d = ui.global::<SettingsData>();
    let wait = |done: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !done() {
            let jobs: Vec<Job> = queue.lock().unwrap().drain(..).collect();
            for job in jobs {
                job();
            }
            slint::platform::update_timers_and_animations();
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "{}",
                d.get_database_message()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    d.set_section(3);
    ui.global::<Router>().invoke_go(Page::Settings);
    d.invoke_refresh_section(3);
    wait(&|| d.get_database_ready());
    assert!(!d.get_database_encrypted());
    assert_eq!(d.get_privacy_sync(), "未启用");
    assert!(!d.get_privacy_checks());
    for enable in [true, false] {
        assert!(ctx.with_db(|db| db.is_encrypted().unwrap()).unwrap() != enable);
        d.set_confirm_encryption(true);
        d.invoke_change_encryption();
        assert!(d.get_database_busy());
        wait(&|| !d.get_database_busy());
        assert!(!d.get_database_failed(), "{}", d.get_database_message());
        assert_eq!(d.get_database_encrypted(), enable);
        let db = echo_core::Db::open_readonly(&path).unwrap();
        assert_eq!(db.is_encrypted().unwrap(), enable);
        assert_eq!(
            db.meta_get("history").unwrap().as_deref(),
            Some("preserved")
        );
    }
    ctx.pipe.finish();
    ui.hide().unwrap();
}

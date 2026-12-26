//! 用公开 API 验证多年的应用统计，不依赖任何本机用户数据。
use echo_core::Db;
use echo_core::config::Record;
use echo_core::daytime::parse_day_key;
use echo_core::migration::{self, File};
use std::io::Write;

#[test]
fn three_years_of_hourly_history_survive_reopen_and_undo() {
    let start = std::time::Instant::now();
    let dir = std::env::temp_dir().join(format!(
        "echo-history-{}-{}",
        std::process::id(),
        time::OffsetDateTime::now_utc().unix_timestamp_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let csv = dir.join("Tai.csv");
    let path = dir.join("echo.db");
    let a = parse_day_key("2020-01-01").unwrap();
    let b = parse_day_key("2022-12-31").unwrap();
    let days = echo_core::daytime::days_between(a, b);
    {
        let mut writer = std::io::BufWriter::new(std::fs::File::create(&csv).unwrap());
        writeln!(writer, "Hour,App,Description,Seconds,Category").unwrap();
        for d in &days {
            for hour in 8..20 {
                for app in ["One", "Two", "Three", "Four"] {
                    writeln!(writer, "{d} {hour:02}:00:00,{app},{app},300,Tools").unwrap();
                }
            }
        }
        writer.flush().unwrap();
    }
    let cfg = Record {
        day_start_minute: 30,
        excluded_apps: vec!["Four.exe".into()],
        ..Default::default()
    };
    let File::External(input) = migration::read(&csv).unwrap() else {
        panic!("expected Tai")
    };
    let db = Db::open(&path).unwrap();
    let p = input.preview(db.conn(), &cfg).unwrap();
    assert_eq!(p.count(), 1096);
    assert_eq!(p.original.hours, 1096 * 12 * 4);
    assert_eq!(p.added.seconds, 1096 * 12 * 3 * 300);
    let (id, _, report) = input.apply(db.conn(), &cfg, &p, &dir).unwrap();
    assert_eq!(p, report);
    drop(db);
    let db = Db::open(&path).unwrap();
    let usage = migration::usage(db.conn(), a, b, &cfg).unwrap();
    assert_eq!(usage.apps.len(), 3);
    assert_eq!(usage.daily.values().sum::<i64>(), report.added.seconds);
    assert_eq!(usage.apps[0].hours[&10], 1096 * 300);
    let File::External(copy) = migration::read(&csv).unwrap() else {
        panic!("expected Tai")
    };
    assert_eq!(copy.preview(db.conn(), &cfg).unwrap().count(), 0);
    migration::undo(db.conn(), id).unwrap();
    assert!(
        migration::usage(db.conn(), a, b, &cfg)
            .unwrap()
            .apps
            .is_empty()
    );
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
    eprintln!(
        "{} rows including duplicate preview and undo in {:?}",
        p.original.hours,
        start.elapsed()
    );
}

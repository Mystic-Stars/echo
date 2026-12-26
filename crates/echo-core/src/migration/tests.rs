use super::fixtures::*;
use super::*;
use crate::{Db, export, report, stats};
use rusqlite::Connection;
use std::path::PathBuf;
use time::macros::date;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "echo-migrate-{}-{}",
            std::process::id(),
            time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Temp(path)
    }
    fn read(&self, s: &str) -> FileData {
        let path = self.0.join("untrusted.data");
        std::fs::write(&path, s).unwrap();
        let File::External(f) = read(&path).unwrap() else {
            panic!("wrong format")
        };
        f
    }
    fn add(&self, db: &Db, f: FileData, r: &Record) -> i64 {
        let p = f.preview(db.conn(), r).unwrap();
        let (id, bak, _) = f.apply(db.conn(), r, &p, &self.0).unwrap();
        let before = Db::open_readonly(&bak).unwrap();
        assert!(history(before.conn()).unwrap().iter().all(|b| b.id != id));
        id
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn keys_preserve_day_counts_without_inventing_events() {
    let t = Temp::new();
    let db = Db::open_in_memory().unwrap();
    let r = Record::default();
    let f = t.read(KEYS);
    let p = f.preview(db.conn(), &r).unwrap();
    assert_eq!(
        (p.count(), p.added.keys, p.added.clicks, p.added.side),
        (2, 330, 31, 7)
    );
    assert!(history(db.conn()).unwrap().is_empty());
    let id = t.add(&db, f, &r);
    let first = date!(2025 - 01 - 04);
    let last = date!(2025 - 01 - 05);
    let k = stats::keyboard_summary(db.conn(), first, last, r.day_start(), &r.time_zone()).unwrap();
    assert_eq!(
        (
            k.total_keys,
            k.mouse.clicks(),
            k.mouse.mouse_mm,
            k.mouse.scroll
        ),
        (330, 31, 0, 32)
    );
    assert_eq!(k.hourly, [0; 24]);
    assert_eq!(k.imported.unknown, 3);
    assert_eq!(k.keys[0].vk, 67);
    assert_eq!(k.shortcuts, vec![("Ctrl+C".to_string(), 100)]);
    let report = report::yearly_report(db.conn(), 2025, r.day_start(), &r.time_zone()).unwrap();
    assert_eq!(report.input.keys, 330);
    assert_eq!(report.keyboard.top_key, Some((67, 100)));
    assert_eq!(report.total_secs, 0);
    let extra = report::report_extras(db.conn(), &report, r.day_start(), &r.time_zone()).unwrap();
    assert_eq!(extra.top_shortcuts, k.shortcuts);
    for table in [
        "key_hour",
        "input_minute",
        "shortcut_day",
        "focus_span",
        "achievement",
        "notification_log",
    ] {
        assert_eq!(
            db.conn()
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        )
    }
    assert_eq!(t.read(KEYS).preview(db.conn(), &r).unwrap().count(), 0);
    assert_eq!(history(db.conn()).unwrap()[0].preview, p);
    undo(db.conn(), id).unwrap();
    assert!(history(db.conn()).unwrap().is_empty());
    assert_eq!(t.read(KEYS).preview(db.conn(), &r).unwrap().count(), 2);
}
#[test]
fn mac_midnight_uses_source_timezone() {
    let t = Temp::new();
    let f = t.read(MAC);
    assert_eq!(f.days.len(), 1);
    assert_eq!(f.days["2025-01-01"].hours[&0], [9, 2]);
}
#[test]
fn tai_db_cross_checks_hours_and_never_imports_web_data() {
    let t = Temp::new();
    let file = t.0.join("data.db");
    Connection::open(&file).unwrap().execute_batch(TAI).unwrap();
    let before = std::fs::read(&file).unwrap();
    let File::External(f) = read(&file).unwrap() else {
        panic!()
    };
    assert_eq!(f.source(), Source::Tai1);
    assert_eq!(before, std::fs::read(&file).unwrap());
    let db = Db::open_in_memory().unwrap();
    let r = Record::default();
    let p = f.preview(db.conn(), &r).unwrap();
    assert_eq!(p.added.seconds, 4440);
    assert!(p.notes.iter().any(|s| s.contains("不符")));
    t.add(&db, f, &r);
    let day = date!(2025 - 01 - 05);
    let u = usage(db.conn(), day, day, &r).unwrap();
    assert_eq!(u.apps[0].hours[&10], 1800);
    assert_eq!(u.apps[0].category, "开发");
    assert!(u.apps[1].hours.is_empty());
    assert!(
        !export::export_json_value(db.conn(), 1)
            .unwrap()
            .to_string()
            .contains("private-web-title")
    );
    Connection::open(&file).unwrap().execute_batch("CREATE TABLE LinkLogModels(Time int); INSERT INTO LinkLogModels VALUES (900); CREATE TABLE SessionLogModels(Seconds int);").unwrap();
    let File::External(f) = read(&file).unwrap() else {
        panic!()
    };
    assert_eq!(f.source(), Source::Tai2);
    assert_eq!(f.preview(db.conn(), &r).unwrap().count(), 0);
}
#[test]
fn csv_handles_bom_quotes_and_legacy_dates() {
    let t = Temp::new();
    let r = Record::default();
    let db = Db::open_in_memory().unwrap();
    for (s, seconds) in [
        (
            "\u{feff}日期,应用,描述,时长（秒）,分类\r\n2025-01-05,foo,\"Foo, Inc\",913,办公",
            913,
        ),
        (
            "时段,应用,描述,时长,分类\n01/05/2025 01:00:00,foo,Foo,302,办公",
            302,
        ),
        (
            "Hour,App,Description,Seconds,Category\n2025-01-05 10:00:00,foo,Foo,479,Office",
            479,
        ),
    ] {
        let f = t.read(s);
        let p = f.preview(db.conn(), &r).unwrap();
        assert_eq!(p.added.seconds, seconds);
        assert_eq!(p.changes[0].day, "2025-01-05");
    }
}
#[test]
fn preserve_native_overlap_and_recheck_after_preview() {
    let t = Temp::new();
    let r = Record::default();
    let db = Db::open_in_memory().unwrap();
    let day = date!(2025 - 01 - 05);
    let ts = daytime::day_start_ts(day, r.day_start(), &r.time_zone());
    let f = t.read(KEYS);
    let p = f.preview(db.conn(), &r).unwrap();
    db.conn()
        .execute(
            "INSERT INTO input_minute (minute_ts,app_id,keys) VALUES (?1,0,420)",
            [ts],
        )
        .unwrap();
    assert!(f.apply(db.conn(), &r, &p, &t.0).is_err());
    assert!(history(db.conn()).unwrap().is_empty());
    let f = t.read(KEYS);
    let p = f.preview(db.conn(), &r).unwrap();
    assert_eq!((p.count(), p.added.keys, p.existing.keys), (1, 200, 420));
    db.conn()
        .execute("UPDATE input_minute SET keys=421", [])
        .unwrap();
    let (id, _, final_report) = f.apply(db.conn(), &r, &p, &t.0).unwrap();
    assert_eq!(
        (final_report.existing.keys, final_report.added.keys),
        (421, 200)
    );
    let tai = t.read("Date,App,Description,Seconds,Category\n2025-01-05,test,Test,480,Other");
    let other = t.add(&db, tai, &r);
    undo(db.conn(), id).unwrap();
    assert_eq!(history(db.conn()).unwrap()[0].id, other);
    assert_eq!(
        stats::input_totals(
            db.conn(),
            daytime::day_range(day, r.day_start(), &r.time_zone()).into()
        )
        .unwrap()
        .keys,
        421
    );
}
#[test]
fn echo_roundtrip_and_reset() {
    let t = Temp::new();
    let r = Record::default();
    let db = Db::open_in_memory().unwrap();
    t.add(&db, t.read(KEYS), &r);
    let v = export::export_json_value(db.conn(), 1).unwrap();
    let target = Db::open_in_memory().unwrap();
    for _ in 0..2 {
        crate::import::from_slice(&serde_json::to_vec(&v).unwrap())
            .unwrap()
            .apply(target.conn(), &r, &t.0)
            .unwrap();
        assert_eq!(history(target.conn()).unwrap().len(), 1);
    }
    export::delete_all_data(&target).unwrap();
    assert!(history(target.conn()).unwrap().is_empty());
    assert!(calendar(target.conn()).unwrap().is_none());
    let mut old = export::export_json_value(target.conn(), 1).unwrap();
    let tables = old["tables"].as_object_mut().unwrap();
    tables.remove("import_day");
    tables.remove("import_batch");
    for row in tables.get_mut("meta").unwrap().as_array_mut().unwrap() {
        if row["key"] == "schema_version" {
            row["value"] = serde_json::json!("2")
        }
    }
    assert!(crate::import::from_slice(&serde_json::to_vec(&old).unwrap()).is_ok());
}
#[test]
fn filters_and_transaction_rollback() {
    let t = Temp::new();
    let r = Record {
        shortcuts: vec![],
        excluded_apps: vec!["code.exe".into()],
        ..Default::default()
    };
    let db = Db::open_in_memory().unwrap();
    let f = t.read(KEYS);
    let p = f.preview(db.conn(), &r).unwrap();
    assert_eq!((p.added.shortcuts, p.added.apps), (0, 0));
    db.conn().execute_batch("CREATE TRIGGER fail BEFORE INSERT ON import_day BEGIN SELECT RAISE(ABORT,'fail'); END;").unwrap();
    assert!(f.apply(db.conn(), &r, &p, &t.0).is_err());
    assert!(history(db.conn()).unwrap().is_empty());
}
#[test]
fn reject_wrong_formats_and_bad_numbers() {
    let t = Temp::new();
    let file = t.0.join("bad.json");
    for s in [
        "Time,Title,URL,Seconds".into(),
        KEYS.replace("130", "-100"),
        KEYS.replace("2025-01-05", "2025-02-31"),
        MAC.replace("currentDevice", "cloud"),
        "{}".into(),
        "{".into(),
    ] {
        std::fs::write(&file, s).unwrap();
        assert!(read(&file).is_err());
    }
}

#[test]
fn capped_time_keeps_the_original_visible_and_icons_follow_the_batch() {
    let t = Temp::new();
    let r = Record::default();
    let db = Db::open_in_memory().unwrap();
    let f=t.read("Hour,App,Description,Seconds,Category\n2025-01-05 10:00:00,test,Test,2500,Office\n2025-01-05 10:00:00,test,Test,2500,Office");
    let p = f.preview(db.conn(), &r).unwrap();
    assert_eq!((p.original.seconds, p.added.seconds), (5000, 3600));
    assert!(p.changes[0].reason.contains("1400"));
    let id = t.add(&db, f, &r);
    let d = date!(2025 - 01 - 05);
    let icon = include_bytes!("../../../../assets/import/tai.png");
    link_icon(db.conn(), id, "test.exe", icon).unwrap();
    let u = usage(db.conn(), d, d, &r).unwrap();
    assert_eq!(u.icons["test.exe"], icon.as_slice());
    undo(db.conn(), id).unwrap();
    assert_eq!(
        db.conn()
            .query_row("SELECT count(*) FROM import_icon", [], |r| r
                .get::<_, i32>(0))
            .unwrap(),
        0
    );
}

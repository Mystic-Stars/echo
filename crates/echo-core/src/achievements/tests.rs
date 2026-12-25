use super::*;
use crate::Db;
use crate::daytime::DayStart;
use crate::model::*;
use crate::testutil::*;
use time::macros::datetime;

fn ids(v: &[Unlocked]) -> Vec<&'static str> {
    let mut ids: Vec<_> = v.iter().map(|u| u.def.id).collect();
    ids.sort();
    ids
}

fn eval(db: &Db, now: i64) -> Vec<Unlocked> {
    evaluate(db, now, DayStart::default(), &TZ).unwrap()
}

#[test]
fn table_is_well_formed() {
    assert_eq!(ACHIEVEMENTS.len(), 20);
    let mut seen = std::collections::HashSet::new();
    for a in ACHIEVEMENTS {
        assert!(seen.insert(a.id), "重复的 id {}", a.id);
        assert!(a.target > 0);
        assert!(a.illustration.starts_with("bobo-"));
        assert!(!a.name.is_empty() && !a.description.is_empty());
    }
    let hidden = ACHIEVEMENTS
        .iter()
        .filter(|a| a.kind == AchievementKind::Hidden)
        .count();
    assert!(hidden >= 2);
    for id in [
        "first_echo",
        "keys_1m",
        "marathon",
        "undo_master",
        "copy_paste",
        "night_owl",
        "early_bird",
        "flow",
        "digital_detox",
        "old_friend",
    ] {
        assert!(find(id).is_some(), "缺少 {id}");
    }
}

#[test]
fn progress_list_preserves_order_and_defaults_for_partial_data() {
    let db = Db::open_in_memory().unwrap();
    db.conn()
        .execute_batch(
            "INSERT INTO achievement VALUES ('old_id', 100, 5), ('keys_1m', 2000000, 8),
                                        ('undo_master', -1, NULL), ('first_echo', NULL, NULL);",
        )
        .unwrap();
    let list = list_with_progress(db.conn()).unwrap();
    assert!(
        list.iter()
            .map(|s| s.def.id)
            .eq(ACHIEVEMENTS.iter().map(|d| d.id))
    );
    assert_eq!(list[0].progress, 0);
    assert_eq!(list[1].progress, 1_000_000);
    assert_eq!(list[1].unlocked_at, Some(8));
    assert!(
        list[2..]
            .iter()
            .all(|s| s.progress == 0 && !s.is_unlocked())
    );
}

#[test]
fn first_run_unlocks_first_echo_only_once() {
    let db = Db::open_in_memory().unwrap();
    let now = local(datetime!(2026-12-11 10:00));
    assert_eq!(ids(&eval(&db, now)), vec!["first_echo"]);
    assert!(eval(&db, now + 60).is_empty());
    let list = list_with_progress(db.conn()).unwrap();
    assert_eq!(list.len(), 20);
    assert!(list[0].is_unlocked());
    assert_eq!(list[0].fraction(), 1.0);
    let hidden = list.iter().find(|s| s.def.id == "new_year").unwrap();
    assert_eq!(hidden.shown_name(), "???");
    assert_eq!(recent_unlocked(db.conn(), 5).unwrap().len(), 1);
}

#[test]
fn cumulative_counters_use_cursor_and_include_live_minutes() {
    let mut db = Db::open_in_memory().unwrap();
    let a = mk_app(&db, "a.exe");
    let c = |keys, mm| InputCounts {
        keys,
        mouse_mm: mm,
        ..Default::default()
    };
    write(
        &mut db,
        FlushBatch {
            input: vec![input(a, datetime!(2026-12-11 09:00), c(6000, 300_000))],
            ..Default::default()
        },
    );
    let now = local(datetime!(2026-12-11 10:00));
    eval(&db, now);
    // 当前分钟还在写：未封口，但也要算进去
    write(
        &mut db,
        FlushBatch {
            input: vec![input(a, datetime!(2026-12-11 10:00), c(4000, 100_000))],
            ..Default::default()
        },
    );
    assert_eq!(ids(&eval(&db, now + 30)), vec!["first_lap", "keys_10k"]);
    // 同一分钟又写了一次：封口后再累计不会重复计算
    write(
        &mut db,
        FlushBatch {
            input: vec![input(a, datetime!(2026-12-11 10:00), c(10, 0))],
            ..Default::default()
        },
    );
    eval(&db, now + 3600);
    let keys_1m = list_with_progress(db.conn())
        .unwrap()
        .into_iter()
        .find(|s| s.def.id == "keys_1m")
        .unwrap();
    assert_eq!(keys_1m.progress, 10_010);
    eval(&db, now + 7200);
    let p = read_row(db.conn(), "keys_1m").unwrap().unwrap().0;
    assert_eq!(p, 10_010);
}

#[test]
fn shortcuts_and_pairs() {
    let mut db = Db::open_in_memory().unwrap();
    let sc = |combo: &str, count| ShortcutCount {
        day: "2026-12-11".into(),
        combo: combo.into(),
        count,
    };
    write(
        &mut db,
        FlushBatch {
            shortcuts: vec![
                sc("Ctrl+C", 10_000),
                sc("Ctrl+V", 9_999),
                sc("Ctrl+S", 1000),
            ],
            ..Default::default()
        },
    );
    let now = local(datetime!(2026-12-11 10:00));
    assert_eq!(ids(&eval(&db, now)), vec!["first_echo", "save_often"]);
    assert_eq!(read_row(db.conn(), "copy_paste").unwrap().unwrap().0, 9_999);
    write(
        &mut db,
        FlushBatch {
            shortcuts: vec![sc("Ctrl+V", 1)],
            ..Default::default()
        },
    );
    assert_eq!(ids(&eval(&db, now + 60)), vec!["copy_paste"]);
}

#[test]
fn moments_night_owl_early_bird_flow_and_dates() {
    let mut db = Db::open_in_memory().unwrap();
    let a = mk_app(&db, "a.exe");
    eval(&db, local(datetime!(2026-10-23 12:00)));
    write(
        &mut db,
        FlushBatch {
            focus: vec![
                // 10-24 凌晨 2:30–3:10：跨过 3:00
                focus(a, datetime!(2026-10-24 02:30), datetime!(2026-10-24 03:10)),
                // 连续 2 小时
                focus(a, datetime!(2026-10-24 09:00), datetime!(2026-10-24 11:00)),
            ],
            sys_events: vec![SysEvent {
                ts: local(datetime!(2026-10-24 05:40)),
                kind: SysEventKind::Boot,
            }],
            ..Default::default()
        },
    );
    let got = eval(&db, local(datetime!(2026-10-24 12:00)));
    assert_eq!(
        ids(&got),
        vec![
            "digital_detox",
            "early_bird",
            "flow",
            "night_owl",
            "programmer_day"
        ]
    );
}

#[test]
fn habits_light_weekday_and_streak() {
    let mut db = Db::open_in_memory().unwrap();
    let a = mk_app(&db, "a.exe");
    crate::stats::set_installed_at(db.conn(), local(datetime!(2026-11-30 12:00))).unwrap();
    let mut spans = Vec::new();
    // 11-30（周一）到 12-06 每天 2 小时，12-02（周三）只有 30 分钟
    for d in 0..7 {
        let day = datetime!(2026-11-30 10:00) + time::Duration::days(d);
        let len = if d == 2 { 30 } else { 120 };
        spans.push(focus(a, day, day + time::Duration::minutes(len)));
    }
    write(
        &mut db,
        FlushBatch {
            focus: spans,
            ..Default::default()
        },
    );
    let got = eval(&db, local(datetime!(2026-12-06 20:00)));
    assert!(ids(&got).contains(&"digital_detox"));
    assert!(ids(&got).contains(&"week_streak"));
    assert_eq!(read_row(db.conn(), "hundred_days").unwrap().unwrap().0, 7);
    // 状态写进了 meta
    assert!(
        db.meta_get(META_STATE)
            .unwrap()
            .unwrap()
            .contains("minute_cursor")
    );
}

#[test]
fn announce_respects_switch_and_dnd() {
    use crate::config::{ClockTime, Config};
    use crate::reminder::DndInput;

    let now = local(datetime!(2026-12-25 10:56));
    let mut cfg = Config::default();
    let calm = DndInput::default();
    assert!(should_announce(&cfg, now, calm, true, &TZ));

    // 成就通知开关关闭：无论免打扰如何都不弹
    cfg.rituals.achievements = false;
    assert!(!should_announce(&cfg, now, calm, true, &TZ));

    // 开着，但用户不在场 / 暂停（active = false）不弹
    cfg.rituals.achievements = true;
    assert!(!should_announce(&cfg, now, calm, false, &TZ));

    // 安静时段内不弹，时段外恢复
    cfg.dnd.quiet_hours = true;
    cfg.dnd.quiet_start = ClockTime::new(6, 0);
    cfg.dnd.quiet_end = ClockTime::new(23, 0);
    assert!(!should_announce(&cfg, now, calm, true, &TZ));
    let late = local(datetime!(2026-12-25 23:30));
    assert!(should_announce(&cfg, late, calm, true, &TZ));

    // 全屏 / 演示 / 系统专注按各自开关判定
    cfg.dnd.quiet_hours = false;
    let fullscreen = DndInput {
        fullscreen: true,
        ..Default::default()
    };
    assert!(!should_announce(&cfg, now, fullscreen, true, &TZ));
    cfg.dnd.when_fullscreen = false;
    assert!(should_announce(&cfg, now, fullscreen, true, &TZ));
    let focus = DndInput {
        focus_assist: true,
        ..Default::default()
    };
    assert!(!should_announce(&cfg, now, focus, true, &TZ));
    cfg.dnd.follow_focus_assist = false;
    assert!(should_announce(&cfg, now, focus, true, &TZ));
}

#[test]
fn evaluate_queues_pending_celebrations_atomically() {
    let db = Db::open_in_memory().unwrap();
    let now = local(datetime!(2026-12-11 10:00));
    let unlocked = eval(&db, now);
    assert!(!unlocked.is_empty());
    let pending: Vec<&str> = pending_celebrations(db.conn())
        .unwrap()
        .iter()
        .map(|d| d.id)
        .collect();
    assert_eq!(pending, ids(&unlocked));
    // 再次评估不会重复追加
    assert!(eval(&db, now + 60).is_empty());
    assert_eq!(
        pending_celebrations(db.conn()).unwrap().len(),
        pending.len()
    );
}

#[test]
fn failed_queue_write_rolls_back_unlock_and_cursor_then_retries_once() {
    let db = Db::open_in_memory().unwrap();
    let now = local(datetime!(2026-12-11 10:00));
    db.conn()
        .execute_batch(
            "CREATE TRIGGER fail_queue BEFORE INSERT ON meta
         WHEN NEW.key = 'achievements.celebrate'
         BEGIN SELECT RAISE(ABORT, 'queue failed'); END;",
        )
        .unwrap();
    assert!(evaluate(&db, now, DayStart::default(), &TZ).is_err());
    assert!(db.meta_get(eval::META_STATE).unwrap().is_none());
    assert!(pending_celebrations(db.conn()).unwrap().is_empty());
    assert!(
        list_with_progress(db.conn())
            .unwrap()
            .iter()
            .all(|a| !a.is_unlocked())
    );
    db.conn().execute_batch("DROP TRIGGER fail_queue").unwrap();
    let first = eval(&db, now + 60);
    assert!(ids(&first).contains(&"first_echo"));
    assert!(eval(&db, now + 120).is_empty());
    assert_eq!(pending_celebrations(db.conn()).unwrap().len(), first.len());
}

//! 聚合查询。所有函数都接受任意 [`TimeRange`]，日 / 周 / 月视图都复用这一套。
//!
//! - 时长类查询只统计未被排除的应用（`app.excluded = 0`），区间会裁剪到查询范围内；
//! - 键鼠计数按 `minute_ts ∈ [start, end)` 统计；
//! - 结果再用 [`crate::ipc::LiveDelta`] 合并 daemon 内存里尚未落盘的部分。

pub mod app_detail;
pub mod gamepad;
pub mod keyboard;
pub mod period;
pub mod together;

#[cfg(test)]
mod ext_tests;

pub use app_detail::{AppDetail, FocusStreak, app_detail, longest_focus};
pub use gamepad::{
    GamepadAppUsage, GamepadButtonHeat, GamepadSummary, gamepad_button_counts,
    gamepad_buttons_by_local_hour, gamepad_by_app, gamepad_summary, gamepad_totals,
    has_gamepad_history, to_button_heat,
};
pub use keyboard::{
    KeyHeat, KeyboardSummary, MouseSummary, key_heatmap, keyboard_summary, mouse_summary,
    top_shortcuts, vk_name,
};
pub use period::{
    AppShare, HeatDay, PeriodCompare, PeriodSummary, StackedDay, StackedDays, app_daily_series,
    app_shares, app_trends, compare_previous, daily_average, daily_series, heat_level,
    month_heatmap, period_summary, stacked_days,
};
pub use together::{days_together, set_installed_at, together_since};

use std::collections::HashMap;

use rusqlite::{Connection, params};
use time::Date;

use crate::daytime::{self, DayStart, TimeZone};
use crate::db::Result;
use crate::model::{
    AppId, AppUsage, DaySummary, DayTotal, FocusSpan, InputCounts, TimeRange, TimelineSegment,
};

/// 时间色带默认的合并间隔：同一应用两段之间空白不超过 60 秒就连成一段（色带上看不出这么短的空隙）。
pub const TIMELINE_MERGE_GAP_SECS: i64 = 60;

/// 与区间相交的前台区间（已裁剪到区间内，按开始时间排序）。
///
/// 包含本机记录和从其他设备同步来的每日汇总（`sync_focus`）。本机自己的同步记录
/// 不会写进 `sync_*` 表，所以本机数据不会被重复计算。
pub fn focus_spans(conn: &Connection, range: TimeRange) -> Result<Vec<FocusSpan>> {
    let mut stmt = conn.prepare_cached(
        "SELECT app_id, start_ts, end_ts FROM (
           SELECT f.app_id AS app_id, MAX(f.start_ts, ?1) AS start_ts, MIN(f.end_ts, ?2) AS end_ts
           FROM focus_span f JOIN app a ON a.id = f.app_id
           WHERE a.excluded = 0 AND f.start_ts < ?2 AND f.end_ts > ?1
           UNION ALL
           SELECT s.app_id, MAX(s.start_ts, ?1), MIN(s.end_ts, ?2)
           FROM sync_focus s JOIN app a ON a.id = s.app_id
           WHERE a.excluded = 0 AND s.start_ts < ?2 AND s.end_ts > ?1
         )
         ORDER BY start_ts",
    )?;
    let rows = stmt.query_map(params![range.start, range.end], |r| {
        Ok(FocusSpan {
            app_id: r.get(0)?,
            start_ts: r.get(1)?,
            end_ts: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// 屏幕时长（秒）：前台区间与查询区间求交后求和（本机 + 已同步设备）。
pub fn screen_secs(conn: &Connection, range: TimeRange) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(secs), 0) FROM (
           SELECT MIN(f.end_ts, ?2) - MAX(f.start_ts, ?1) AS secs
           FROM focus_span f JOIN app a ON a.id = f.app_id
           WHERE a.excluded = 0 AND f.start_ts < ?2 AND f.end_ts > ?1
           UNION ALL
           SELECT MIN(s.end_ts, ?2) - MAX(s.start_ts, ?1)
           FROM sync_focus s JOIN app a ON a.id = s.app_id
           WHERE a.excluded = 0 AND s.start_ts < ?2 AND s.end_ts > ?1
         )",
        params![range.start, range.end],
        |r| r.get(0),
    )?)
}

/// 把区间列表整理成时间色带：按时间排序，同一应用相邻（间隔 ≤ `merge_gap`）的段合并；离开的时间保持空白。
pub fn build_timeline(spans: &[FocusSpan], merge_gap: i64) -> Vec<TimelineSegment> {
    let mut sorted: Vec<&FocusSpan> = spans.iter().filter(|s| s.end_ts > s.start_ts).collect();
    sorted.sort_by_key(|s| (s.start_ts, s.end_ts));
    let mut out: Vec<TimelineSegment> = Vec::with_capacity(sorted.len());
    for s in sorted {
        match out.last_mut() {
            Some(last) if last.app_id == s.app_id && s.start_ts <= last.end + merge_gap => {
                last.end = last.end.max(s.end_ts);
            }
            Some(last) if s.start_ts < last.end => {
                // 不同应用重叠（不应出现）：裁掉重叠部分
                if s.end_ts > last.end {
                    let start = last.end;
                    out.push(TimelineSegment {
                        app_id: s.app_id,
                        start,
                        end: s.end_ts,
                    });
                }
            }
            _ => out.push(TimelineSegment {
                app_id: s.app_id,
                start: s.start_ts,
                end: s.end_ts,
            }),
        }
    }
    out
}

/// 时间色带。`merge_gap` 一般用 [`TIMELINE_MERGE_GAP_SECS`]。
pub fn timeline(
    conn: &Connection,
    range: TimeRange,
    merge_gap: i64,
) -> Result<Vec<TimelineSegment>> {
    Ok(build_timeline(&focus_spans(conn, range)?, merge_gap))
}

/// 各应用时长，按时长降序（同时长按 id 升序）。
pub fn app_usage(conn: &Connection, range: TimeRange) -> Result<Vec<AppUsage>> {
    let mut stmt = conn.prepare_cached(
        "SELECT app_id, SUM(secs) AS secs FROM (
           SELECT f.app_id AS app_id, MIN(f.end_ts, ?2) - MAX(f.start_ts, ?1) AS secs
           FROM focus_span f JOIN app a ON a.id = f.app_id
           WHERE a.excluded = 0 AND f.start_ts < ?2 AND f.end_ts > ?1
           UNION ALL
           SELECT s.app_id, MIN(s.end_ts, ?2) - MAX(s.start_ts, ?1)
           FROM sync_focus s JOIN app a ON a.id = s.app_id
           WHERE a.excluded = 0 AND s.start_ts < ?2 AND s.end_ts > ?1
         )
         GROUP BY app_id
         ORDER BY secs DESC, app_id ASC",
    )?;
    let rows = stmt.query_map(params![range.start, range.end], |r| {
        Ok(AppUsage {
            app_id: r.get(0)?,
            secs: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Top N 应用。
pub fn top_apps(conn: &Connection, range: TimeRange, n: usize) -> Result<Vec<AppUsage>> {
    let mut v = app_usage(conn, range)?;
    v.truncate(n);
    Ok(v)
}

/// 按时长降序排序（合并实时数据后用）。
pub fn sort_usage(apps: &mut [AppUsage]) {
    apps.sort_by(|a, b| b.secs.cmp(&a.secs).then(a.app_id.cmp(&b.app_id)));
}

const INPUT_SUMS: &str =
    "COALESCE(SUM(i.keys),0), COALESCE(SUM(i.lclick),0), COALESCE(SUM(i.rclick),0),
     COALESCE(SUM(i.mclick),0), COALESCE(SUM(i.scroll),0), COALESCE(SUM(i.mouse_mm),0)";

const MERGED_INPUT_SUMS: &str =
    "COALESCE(SUM(keys),0), COALESCE(SUM(lclick),0), COALESCE(SUM(rclick),0),
     COALESCE(SUM(mclick),0), COALESCE(SUM(scroll),0), COALESCE(SUM(mouse_mm),0)";

fn row_to_counts(r: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<InputCounts> {
    Ok(InputCounts {
        keys: r.get(offset)?,
        lclick: r.get(offset + 1)?,
        rclick: r.get(offset + 2)?,
        mclick: r.get(offset + 3)?,
        scroll: r.get(offset + 4)?,
        mouse_mm: r.get(offset + 5)?,
    })
}

/// 键鼠合计（按键 / 左中右键 / 滚轮 / 鼠标毫米）。排除应用不计入。包含已同步的其他设备。
pub fn input_totals(conn: &Connection, range: TimeRange) -> Result<InputCounts> {
    Ok(conn.query_row(
        &format!(
            "SELECT {MERGED_INPUT_SUMS} FROM (
               SELECT i.keys, i.lclick, i.rclick, i.mclick, i.scroll, i.mouse_mm
               FROM input_minute i LEFT JOIN app a ON a.id = i.app_id
               WHERE COALESCE(a.excluded, 0) = 0 AND i.minute_ts >= ?1 AND i.minute_ts < ?2
               UNION ALL
               SELECT s.keys, s.lclick, s.rclick, s.mclick, s.scroll, s.mouse_mm
               FROM sync_input s LEFT JOIN app a ON a.id = s.app_id
               WHERE COALESCE(a.excluded, 0) = 0 AND s.minute_ts >= ?1 AND s.minute_ts < ?2
             )"
        ),
        params![range.start, range.end],
        |r| row_to_counts(r, 0),
    )?)
}

/// 仅本机 `input_minute` 的键鼠合计。成就的累计进度用本机原始分钟计算，
/// 避免同步回来的历史分钟落在评估游标之前导致重复或遗漏。
pub fn input_totals_local(conn: &Connection, range: TimeRange) -> Result<InputCounts> {
    Ok(conn.query_row(
        &format!(
            "SELECT {INPUT_SUMS} FROM input_minute i LEFT JOIN app a ON a.id = i.app_id
             WHERE COALESCE(a.excluded, 0) = 0 AND i.minute_ts >= ?1 AND i.minute_ts < ?2"
        ),
        params![range.start, range.end],
        |r| row_to_counts(r, 0),
    )?)
}

/// 按应用的键鼠计数，按按键数降序。
pub fn input_by_app(conn: &Connection, range: TimeRange) -> Result<Vec<(AppId, InputCounts)>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT app_id, {MERGED_INPUT_SUMS} FROM (
           SELECT i.app_id AS app_id, i.keys, i.lclick, i.rclick, i.mclick, i.scroll, i.mouse_mm
           FROM input_minute i LEFT JOIN app a ON a.id = i.app_id
           WHERE COALESCE(a.excluded, 0) = 0 AND i.minute_ts >= ?1 AND i.minute_ts < ?2
           UNION ALL
           SELECT s.app_id, s.keys, s.lclick, s.rclick, s.mclick, s.scroll, s.mouse_mm
           FROM sync_input s LEFT JOIN app a ON a.id = s.app_id
           WHERE COALESCE(a.excluded, 0) = 0 AND s.minute_ts >= ?1 AND s.minute_ts < ?2
         )
         GROUP BY app_id ORDER BY 2 DESC, app_id"
    ))?;
    let rows = stmt.query_map(params![range.start, range.end], |r| {
        Ok((r.get(0)?, row_to_counts(r, 1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// 各虚拟键码的按下次数（键盘热力图），按次数降序。包含已同步设备。
pub fn key_counts(conn: &Connection, range: TimeRange) -> Result<Vec<(u16, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT vk, SUM(count) AS n FROM (
           SELECT vk, count FROM key_hour WHERE hour_ts >= ?1 AND hour_ts < ?2
           UNION ALL
           SELECT vk, count FROM sync_key_hour WHERE hour_ts >= ?1 AND hour_ts < ?2
         )
         GROUP BY vk ORDER BY n DESC, vk",
    )?;
    let rows = stmt.query_map(params![range.start, range.end], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// 按本地小时（0–23）汇总的按键数。包含已同步设备。
pub fn keys_by_local_hour(
    conn: &Connection,
    range: TimeRange,
    tz: &dyn TimeZone,
) -> Result<[i64; 24]> {
    let mut stmt = conn.prepare_cached(
        "SELECT hour_ts, SUM(count) FROM (
           SELECT hour_ts, count FROM key_hour WHERE hour_ts >= ?1 AND hour_ts < ?2
           UNION ALL
           SELECT hour_ts, count FROM sync_key_hour WHERE hour_ts >= ?1 AND hour_ts < ?2
         )
         GROUP BY hour_ts",
    )?;
    let mut out = [0i64; 24];
    let rows = stmt.query_map(params![range.start, range.end], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
    })?;
    for row in rows {
        let (hour_ts, n) = row?;
        out[usize::from(daytime::local_hour(hour_ts, tz))] += n;
    }
    Ok(out)
}

/// 逻辑日 `[first, last]` 内各快捷键的次数，按次数降序。包含已同步设备。
pub fn shortcut_counts(conn: &Connection, first: Date, last: Date) -> Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT combo, SUM(count) AS n FROM (
           SELECT combo, count FROM shortcut_day WHERE day >= ?1 AND day <= ?2
           UNION ALL
           SELECT combo, count FROM sync_shortcut WHERE day >= ?1 AND day <= ?2
         )
         GROUP BY combo ORDER BY n DESC, combo",
    )?;
    let rows = stmt.query_map(
        params![daytime::day_key(first), daytime::day_key(last)],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// 每个逻辑日的屏幕时长。
pub fn daily_totals(
    conn: &Connection,
    days: &[Date],
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<Vec<DayTotal>> {
    days.iter()
        .map(|&day| {
            let range = TimeRange::from(daytime::day_range(day, start, tz));
            Ok(DayTotal {
                day,
                range,
                secs: screen_secs(conn, range)?,
            })
        })
        .collect()
}

/// `date` 所在周（周一到周日）每天的屏幕时长。
pub fn week_totals(
    conn: &Connection,
    date: Date,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<Vec<DayTotal>> {
    daily_totals(conn, &daytime::week_days(date), start, tz)
}

/// 区间内各应用时长的查表形式。
pub fn usage_map(apps: &[AppUsage]) -> HashMap<AppId, i64> {
    apps.iter().map(|a| (a.app_id, a.secs)).collect()
}

/// 主页用的逻辑日汇总：时长、时间色带、应用排行、键鼠合计、本周 7 天。
pub fn day_summary(
    conn: &Connection,
    day: Date,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<DaySummary> {
    let range = TimeRange::from(daytime::day_range(day, start, tz));
    let spans = focus_spans(conn, range)?;
    Ok(DaySummary {
        day,
        range,
        screen_secs: spans.iter().map(|s| s.end_ts - s.start_ts).sum(),
        timeline: build_timeline(&spans, TIMELINE_MERGE_GAP_SECS),
        apps: app_usage(conn, range)?,
        input: input_totals(conn, range)?,
        week: week_totals(conn, day, start, tz)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;
    use crate::daytime::FixedOffset;
    use crate::model::*;
    use time::macros::{date, datetime};

    const TZ: FixedOffset = FixedOffset(8 * 3600);

    fn local(dt: time::PrimitiveDateTime) -> i64 {
        dt.assume_offset(time::UtcOffset::from_hms(8, 0, 0).unwrap())
            .unix_timestamp()
    }

    fn setup() -> (Db, AppId, AppId, AppId) {
        let mut db = Db::open_in_memory().unwrap();
        let mk = |name: &str| {
            db.ensure_app(
                &NewApp {
                    exe_path: format!("C:\\{name}"),
                    exe_name: name.into(),
                    display_name: None,
                    icon: None,
                },
                0,
            )
            .unwrap()
        };
        let (a, b, x) = (mk("a.exe"), mk("b.exe"), mk("secret.exe"));
        db.set_app_excluded(x, true).unwrap();
        let f = |app_id, s, e| FocusSpan {
            app_id,
            start_ts: local(s),
            end_ts: local(e),
        };
        let c = |keys, lclick| InputCounts {
            keys,
            lclick,
            ..Default::default()
        };
        db.write_batch(&FlushBatch {
            focus: vec![
                // 跨越 12-11 的 4:00 起点：只有 4:00 之后的 30 分钟算 12-11
                f(a, datetime!(2026-12-11 03:30), datetime!(2026-12-11 04:30)),
                f(b, datetime!(2026-12-11 09:00), datetime!(2026-12-11 10:00)),
                f(x, datetime!(2026-12-11 10:00), datetime!(2026-12-11 11:00)),
                f(a, datetime!(2026-12-11 11:00), datetime!(2026-12-11 11:30)),
                // 离开 10 分钟后又回到 a
                f(a, datetime!(2026-12-11 11:40), datetime!(2026-12-11 12:00)),
                // 跨午夜：仍属于 12-11
                f(b, datetime!(2026-12-11 23:30), datetime!(2026-12-12 01:00)),
                // 12-12 的 4:00 之后
                f(a, datetime!(2026-12-12 05:00), datetime!(2026-12-12 06:00)),
                // 周一
                f(a, datetime!(2026-12-07 10:00), datetime!(2026-12-07 12:00)),
            ],
            input: vec![
                InputMinute {
                    minute_ts: local(datetime!(2026-12-11 03:59)),
                    app_id: a,
                    counts: c(5, 1),
                },
                InputMinute {
                    minute_ts: local(datetime!(2026-12-11 04:00)),
                    app_id: a,
                    counts: c(10, 2),
                },
                InputMinute {
                    minute_ts: local(datetime!(2026-12-11 09:30)),
                    app_id: b,
                    counts: c(20, 3),
                },
                InputMinute {
                    minute_ts: local(datetime!(2026-12-11 10:30)),
                    app_id: x,
                    counts: c(99, 9),
                },
                InputMinute {
                    minute_ts: local(datetime!(2026-12-12 03:59)),
                    app_id: b,
                    counts: c(1, 0),
                },
            ],
            key_hours: vec![
                KeyHourCount {
                    hour_ts: local(datetime!(2026-12-11 09:00)),
                    vk: 0x41,
                    count: 5,
                },
                KeyHourCount {
                    hour_ts: local(datetime!(2026-12-11 10:00)),
                    vk: 0x41,
                    count: 2,
                },
                KeyHourCount {
                    hour_ts: local(datetime!(2026-12-11 10:00)),
                    vk: 0x20,
                    count: 9,
                },
            ],
            shortcuts: vec![
                ShortcutCount {
                    day: "2026-12-10".into(),
                    combo: "Ctrl+V".into(),
                    count: 1,
                },
                ShortcutCount {
                    day: "2026-12-11".into(),
                    combo: "Ctrl+C".into(),
                    count: 4,
                },
                ShortcutCount {
                    day: "2026-12-11".into(),
                    combo: "Ctrl+V".into(),
                    count: 2,
                },
            ],
            ..Default::default()
        })
        .unwrap();
        (db, a, b, x)
    }

    fn day_range(d: Date) -> TimeRange {
        daytime::day_range(d, DayStart::default(), &TZ).into()
    }

    #[test]
    fn screen_time_clips_to_logical_day_and_skips_excluded() {
        let (db, ..) = setup();
        let r = day_range(date!(2026 - 12 - 11));
        // a 30 + b 60 + a 30 + a 20 + b 90 = 230 分钟（排除的 secret 不算）
        assert_eq!(screen_secs(db.conn(), r).unwrap(), 230 * 60);
        let r = day_range(date!(2026 - 12 - 10));
        assert_eq!(screen_secs(db.conn(), r).unwrap(), 30 * 60);
        let r = day_range(date!(2026 - 12 - 12));
        assert_eq!(screen_secs(db.conn(), r).unwrap(), 60 * 60);
    }

    #[test]
    fn app_usage_and_top_n() {
        let (db, a, b, _) = setup();
        let r = day_range(date!(2026 - 12 - 11));
        let apps = app_usage(db.conn(), r).unwrap();
        assert_eq!(
            apps,
            vec![
                AppUsage {
                    app_id: b,
                    secs: 150 * 60
                },
                AppUsage {
                    app_id: a,
                    secs: 80 * 60
                },
            ]
        );
        assert_eq!(
            top_apps(db.conn(), r, 1).unwrap(),
            vec![AppUsage {
                app_id: b,
                secs: 150 * 60
            }]
        );
    }

    #[test]
    fn timeline_merges_same_app_and_keeps_gaps() {
        let (db, a, b, _) = setup();
        let r = day_range(date!(2026 - 12 - 11));
        let seg = |app_id, s, e| TimelineSegment {
            app_id,
            start: local(s),
            end: local(e),
        };
        // 合并间隔 60 秒：11:30–11:40 的 10 分钟离开保持空白
        assert_eq!(
            timeline(db.conn(), r, 60).unwrap(),
            vec![
                seg(a, datetime!(2026-12-11 04:00), datetime!(2026-12-11 04:30)),
                seg(b, datetime!(2026-12-11 09:00), datetime!(2026-12-11 10:00)),
                seg(a, datetime!(2026-12-11 11:00), datetime!(2026-12-11 11:30)),
                seg(a, datetime!(2026-12-11 11:40), datetime!(2026-12-11 12:00)),
                seg(b, datetime!(2026-12-11 23:30), datetime!(2026-12-12 01:00)),
            ]
        );
        // 合并间隔 15 分钟：两段 a 连起来
        let merged = timeline(db.conn(), r, 15 * 60).unwrap();
        assert_eq!(merged.len(), 4);
        assert_eq!(
            merged[2],
            seg(a, datetime!(2026-12-11 11:00), datetime!(2026-12-11 12:00))
        );
    }

    #[test]
    fn input_totals_by_minute_range() {
        let (db, a, b, _) = setup();
        let r = day_range(date!(2026 - 12 - 11));
        let t = input_totals(db.conn(), r).unwrap();
        assert_eq!((t.keys, t.lclick), (31, 5));
        let by_app = input_by_app(db.conn(), r).unwrap();
        assert_eq!(
            by_app
                .iter()
                .map(|(id, c)| (*id, c.keys))
                .collect::<Vec<_>>(),
            vec![(b, 21), (a, 10)]
        );
    }

    #[test]
    fn keys_and_shortcuts() {
        let (db, ..) = setup();
        let r = day_range(date!(2026 - 12 - 11));
        assert_eq!(
            key_counts(db.conn(), r).unwrap(),
            vec![(0x20, 9), (0x41, 7)]
        );
        let hours = keys_by_local_hour(db.conn(), r, &TZ).unwrap();
        assert_eq!((hours[9], hours[10]), (5, 11));
        let d = date!(2026 - 12 - 11);
        assert_eq!(
            shortcut_counts(db.conn(), d, d).unwrap(),
            vec![("Ctrl+C".to_string(), 4), ("Ctrl+V".to_string(), 2)]
        );
        assert_eq!(
            shortcut_counts(db.conn(), date!(2026 - 12 - 10), d).unwrap()[1].1,
            3
        );
    }

    #[test]
    fn week_totals_monday_to_sunday() {
        let (db, ..) = setup();
        let week = week_totals(db.conn(), date!(2026 - 12 - 11), DayStart::default(), &TZ).unwrap();
        assert_eq!(week.len(), 7);
        assert_eq!(week[0].day, date!(2026 - 12 - 07));
        let secs: Vec<i64> = week.iter().map(|d| d.secs / 60).collect();
        assert_eq!(secs, vec![120, 0, 0, 30, 230, 60, 0]);
    }

    #[test]
    fn day_summary_combines_everything() {
        let (db, _, b, _) = setup();
        let s = day_summary(db.conn(), date!(2026 - 12 - 11), DayStart::default(), &TZ).unwrap();
        assert_eq!(s.screen_secs, 230 * 60);
        assert_eq!(s.top_apps(1)[0].app_id, b);
        assert_eq!(s.top_apps(10).len(), 2);
        assert_eq!(s.input.keys, 31);
        assert_eq!(s.timeline.len(), 5);
        assert_eq!(s.week[4].secs, s.screen_secs);
    }

    #[test]
    fn build_timeline_handles_overlap_and_empty() {
        let s = |app_id, a, b| FocusSpan {
            app_id,
            start_ts: a,
            end_ts: b,
        };
        let t = build_timeline(&[s(1, 0, 10), s(2, 5, 20), s(2, 20, 20), s(1, 25, 30)], 0);
        assert_eq!(
            t,
            vec![
                TimelineSegment {
                    app_id: 1,
                    start: 0,
                    end: 10
                },
                TimelineSegment {
                    app_id: 2,
                    start: 10,
                    end: 20
                },
                TimelineSegment {
                    app_id: 1,
                    start: 25,
                    end: 30
                },
            ]
        );
        assert!(build_timeline(&[], 60).is_empty());
    }
}

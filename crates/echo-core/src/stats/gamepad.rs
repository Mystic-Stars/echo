//! 手柄统计页：按键热力图、24 小时操作分布、摇杆行程与扳机拉动、常用手柄应用。
//!
//! 隐私：只汇总「分钟 × 应用」与「小时 × 逻辑按键」的计数，无顺序，不可还原具体操作序列。

use rusqlite::{Connection, params};
use time::Date;

use crate::daytime::{self, DayStart, TimeZone};
use crate::db::Result;
use crate::model::{AppId, GamepadCounts, TimeRange};

/// 热力图上的一个手柄按键。`level` 0–4：0 = 没按过，其余按最热按键的比例分档。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GamepadButtonHeat {
    pub button: u8,
    pub count: i64,
    /// 占全部手柄按键的比例（0–1）
    pub share: f64,
    pub level: u8,
}

/// 某应用在区间内的手柄操作汇总。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GamepadAppUsage {
    pub app_id: AppId,
    pub counts: GamepadCounts,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GamepadSummary {
    pub range: TimeRange,
    pub totals: GamepadCounts,
    /// 按次数降序的按键热力数据
    pub buttons: Vec<GamepadButtonHeat>,
    /// 0–23 时的手柄按键次数
    pub hourly: [i64; 24],
    /// 按按键次数降序的应用列表（排除应用不计）
    pub apps: Vec<GamepadAppUsage>,
}

const GAMEPAD_SUMS: &str = "COALESCE(SUM(g.buttons),0), COALESCE(SUM(g.lstick_mm),0),
     COALESCE(SUM(g.rstick_mm),0), COALESCE(SUM(g.lt_pulls),0), COALESCE(SUM(g.rt_pulls),0)";

fn row_to_gamepad_counts(r: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<GamepadCounts> {
    Ok(GamepadCounts {
        buttons: r.get(offset)?,
        lstick_mm: r.get(offset + 1)?,
        rstick_mm: r.get(offset + 2)?,
        lt_pulls: r.get(offset + 3)?,
        rt_pulls: r.get(offset + 4)?,
    })
}

/// 把 `(button, count)` 列表转成 0–4 档热力图数据。
pub fn to_button_heat(counts: &[(u8, i64)]) -> Vec<GamepadButtonHeat> {
    let total: i64 = counts.iter().map(|c| c.1).sum();
    let max = counts.iter().map(|c| c.1).max().unwrap_or(0);
    counts
        .iter()
        .map(|&(button, count)| GamepadButtonHeat {
            button,
            count,
            share: if total > 0 {
                count as f64 / total as f64
            } else {
                0.0
            },
            level: super::period::heat_level(count, max),
        })
        .collect()
}

/// 数据库里是否已有任意一条手柄记录（用于「自动」模式判断是否展示侧边栏入口）。
pub fn has_gamepad_history(conn: &Connection) -> Result<bool> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM gamepad_minute LIMIT 1)
             OR EXISTS(SELECT 1 FROM gamepad_button_hour LIMIT 1)",
        [],
        |r| r.get(0),
    )?;
    Ok(exists)
}

/// 区间内手柄汇总（排除应用不计入）。
pub fn gamepad_totals(conn: &Connection, range: TimeRange) -> Result<GamepadCounts> {
    Ok(conn.query_row(
        &format!(
            "SELECT {GAMEPAD_SUMS} FROM gamepad_minute g LEFT JOIN app a ON a.id = g.app_id
             WHERE COALESCE(a.excluded, 0) = 0 AND g.minute_ts >= ?1 AND g.minute_ts < ?2"
        ),
        params![range.start, range.end],
        |r| row_to_gamepad_counts(r, 0),
    )?)
}

/// 按应用的手柄操作汇总，按按键数降序、摇杆总行程降序。
pub fn gamepad_by_app(conn: &Connection, range: TimeRange) -> Result<Vec<GamepadAppUsage>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT g.app_id, {GAMEPAD_SUMS} FROM gamepad_minute g LEFT JOIN app a ON a.id = g.app_id
         WHERE COALESCE(a.excluded, 0) = 0 AND g.minute_ts >= ?1 AND g.minute_ts < ?2
         GROUP BY g.app_id
         ORDER BY 2 DESC, SUM(g.lstick_mm + g.rstick_mm) DESC, g.app_id ASC"
    ))?;
    let rows = stmt.query_map(params![range.start, range.end], |r| {
        Ok(GamepadAppUsage {
            app_id: r.get(0)?,
            counts: row_to_gamepad_counts(r, 1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// 各逻辑按键的按下次数，按次数降序。
pub fn gamepad_button_counts(conn: &Connection, range: TimeRange) -> Result<Vec<(u8, i64)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT button, SUM(count) AS n FROM gamepad_button_hour
         WHERE hour_ts >= ?1 AND hour_ts < ?2
         GROUP BY button ORDER BY n DESC, button ASC",
    )?;
    let rows = stmt.query_map(params![range.start, range.end], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// 按本地小时（0–23）汇总的手柄按键数。
pub fn gamepad_buttons_by_local_hour(
    conn: &Connection,
    range: TimeRange,
    tz: &dyn TimeZone,
) -> Result<[i64; 24]> {
    let mut stmt = conn.prepare_cached(
        "SELECT hour_ts, SUM(count) FROM gamepad_button_hour
         WHERE hour_ts >= ?1 AND hour_ts < ?2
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

/// 手柄统计页一次拿全（逻辑日 `[first, last]`）。
pub fn gamepad_summary(
    conn: &Connection,
    first: Date,
    last: Date,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<GamepadSummary> {
    let range = TimeRange::from(daytime::days_range(first, last, start, tz));
    Ok(GamepadSummary {
        range,
        totals: gamepad_totals(conn, range)?,
        buttons: to_button_heat(&gamepad_button_counts(conn, range)?),
        hourly: gamepad_buttons_by_local_hour(conn, range, tz)?,
        apps: gamepad_by_app(conn, range)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Db;
    use crate::daytime::FixedOffset;
    use crate::model::{
        FlushBatch, GamepadButton, GamepadButtonHourCount, GamepadCounts, GamepadMinute, NewApp,
    };
    use time::macros::{date, datetime};

    const TZ: FixedOffset = FixedOffset(8 * 3600);

    fn local(dt: time::PrimitiveDateTime) -> i64 {
        dt.assume_offset(time::UtcOffset::from_hms(8, 0, 0).unwrap())
            .unix_timestamp()
    }

    #[test]
    fn equal_button_counts_are_ranked_by_combined_stick_distance() {
        let db = Db::open_in_memory().unwrap();
        db.conn()
            .execute_batch(
                "INSERT INTO gamepad_minute(minute_ts, app_id, buttons, lstick_mm, rstick_mm)
            VALUES(60, 1, 8, 120, 70), (60, 2, 8, 10, 200)",
            )
            .unwrap();
        let ranked = gamepad_by_app(db.conn(), TimeRange::new(0, 120)).unwrap();
        assert_eq!(ranked[0].app_id, 2);
    }

    #[test]
    fn gamepad_summary_aggregates_and_skips_excluded_apps() {
        let mut db = Db::open_in_memory().unwrap();
        let mk = |name: &str| {
            db.ensure_app(
                &NewApp {
                    exe_path: format!("C:\\Games\\{name}"),
                    exe_name: name.into(),
                    display_name: None,
                    icon: None,
                },
                0,
            )
            .unwrap()
        };
        let (game, secret) = (mk("elden.exe"), mk("secret.exe"));
        db.set_app_excluded(secret, true).unwrap();

        db.write_batch(&FlushBatch {
            gamepad_input: vec![
                GamepadMinute {
                    minute_ts: local(datetime!(2026-12-11 20:10)),
                    app_id: game,
                    counts: GamepadCounts {
                        buttons: 40,
                        lstick_mm: 520,
                        rstick_mm: 240,
                        lt_pulls: 4,
                        rt_pulls: 12,
                    },
                },
                GamepadMinute {
                    minute_ts: local(datetime!(2026-12-11 20:10)),
                    app_id: game,
                    counts: GamepadCounts {
                        buttons: 10,
                        lstick_mm: 80,
                        rstick_mm: 60,
                        lt_pulls: 1,
                        rt_pulls: 3,
                    },
                },
                GamepadMinute {
                    minute_ts: local(datetime!(2026-12-11 21:00)),
                    app_id: secret,
                    counts: GamepadCounts {
                        buttons: 999,
                        lstick_mm: 999,
                        rstick_mm: 999,
                        lt_pulls: 99,
                        rt_pulls: 99,
                    },
                },
            ],
            gamepad_button_hours: vec![
                GamepadButtonHourCount {
                    hour_ts: local(datetime!(2026-12-11 20:00)),
                    button: GamepadButton::South.code(),
                    count: 30,
                },
                GamepadButtonHourCount {
                    hour_ts: local(datetime!(2026-12-11 20:00)),
                    button: GamepadButton::RightTrigger.code(),
                    count: 15,
                },
                GamepadButtonHourCount {
                    hour_ts: local(datetime!(2026-12-11 21:00)),
                    button: GamepadButton::South.code(),
                    count: 5,
                },
            ],
            ..Default::default()
        })
        .unwrap();

        let d = date!(2026 - 12 - 11);
        let s = gamepad_summary(db.conn(), d, d, DayStart::default(), &TZ).unwrap();
        assert_eq!(s.totals.buttons, 50);
        assert_eq!(s.totals.lstick_mm, 600);
        assert_eq!(s.totals.rstick_mm, 300);
        assert_eq!(s.totals.lt_pulls, 5);
        assert_eq!(s.totals.rt_pulls, 15);
        assert_eq!(s.apps.len(), 1);
        assert_eq!(s.apps[0].app_id, game);
        assert_eq!(s.buttons.len(), 2);
        assert_eq!(s.buttons[0].button, GamepadButton::South.code());
        assert_eq!(s.buttons[0].count, 35);
        assert_eq!(s.buttons[0].level, 4);
        assert_eq!(s.hourly[20], 45);
        assert_eq!(s.hourly[21], 5);
    }

    #[test]
    fn has_gamepad_history_checks_both_tables() {
        let db = Db::open_in_memory().unwrap();
        assert!(!has_gamepad_history(db.conn()).unwrap());

        db.conn()
            .execute(
                "INSERT INTO gamepad_button_hour(hour_ts, button, count) VALUES(3600, 0, 5)",
                [],
            )
            .unwrap();
        assert!(has_gamepad_history(db.conn()).unwrap());

        db.conn()
            .execute("DELETE FROM gamepad_button_hour", [])
            .unwrap();
        assert!(!has_gamepad_history(db.conn()).unwrap());

        db.conn()
            .execute(
                "INSERT INTO gamepad_minute(minute_ts, app_id, buttons) VALUES(60, 1, 3)",
                [],
            )
            .unwrap();
        assert!(has_gamepad_history(db.conn()).unwrap());
    }
}

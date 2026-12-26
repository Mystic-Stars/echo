//! 成就的增量评估。
//!
//! 便宜的关键：
//! - 键鼠累计值：`input_minute` 只扫描游标之后、已经「封口」的分钟（游标和累计值存在 meta），
//!   当前还在写的最后两分钟每次临时加一下，不进游标；
//! - 快捷键：`shortcut_day` 很小（天 × 白名单组合），直接 SUM；
//! - 时刻类：只看上次评估之后新增的前台区间 / 系统事件；
//! - 习惯类：最多查最近 7 天（连续天数）或游标之后的天数（工作日时长）。
//! - 所有成就都解锁后几乎什么都不查。

use std::collections::HashMap;

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use time::{Date, Duration};

use super::{ACHIEVEMENTS, Rule, Unlocked, read_row};
use crate::daytime::{self, DayStart, TimeZone};
use crate::db::{Db, Result};
use crate::model::{InputCounts, SysEventKind, TimeRange};
use crate::stats::{self, app_detail::longest_streak};

/// meta 里保存评估游标的键。
pub const META_STATE: &str = "achievements.state";

/// 「已封口」的分钟：比当前分钟早 2 分钟以上的数据不会再变。
const SEAL_LAG_SECS: i64 = 120;
/// 第一次评估「工作日时长」时最多回看多少天。
const MAX_LOOKBACK_DAYS: i64 = 400;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct EvalState {
    /// `input_minute` 已累计到的位置（不含）
    minute_cursor: i64,
    /// `[0, minute_cursor)` 的键鼠合计
    totals: InputCounts,
    /// 上一次评估的时间
    last_eval: i64,
    /// 下一个要检查「工作日时长」的逻辑日
    next_light_day: Option<String>,
}

fn load_state(db: &Db) -> Result<EvalState> {
    Ok(db
        .meta_get(META_STATE)?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

fn input_sum(conn: &Connection, from: i64, to: Option<i64>) -> Result<InputCounts> {
    let to = to.unwrap_or(i64::MAX);
    let r = TimeRange::new(from, to);
    stats::input_totals_local(conn, r)
}

/// 本次评估要用到的数据，惰性计算。
struct Ctx<'a> {
    conn: &'a Connection,
    now: i64,
    start: DayStart,
    tz: &'a dyn TimeZone,
    /// 新数据的窗口 `[last_eval, now)`
    window: TimeRange,
    totals: InputCounts,
    shortcuts: HashMap<String, i64>,
    state: &'a mut EvalState,
}

impl Ctx<'_> {
    fn shortcut(&self, combo: &str) -> i64 {
        self.shortcuts.get(combo).copied().unwrap_or(0)
    }

    fn used_between(&self, from_h: u8, to_h: u8) -> Result<bool> {
        let (from, to) = (i64::from(from_h) * 3600, i64::from(to_h) * 3600);
        for s in stats::focus_spans(self.conn, self.window)? {
            let mut t = s.start_ts;
            while t < s.end_ts {
                let sec = daytime::local_secs_of_day(t, self.tz);
                if (from..to).contains(&sec) {
                    return Ok(true);
                }
                t = daytime::local_hour_floor(t, self.tz) + 3600;
            }
        }
        Ok(false)
    }

    fn boot_between(&self, from_h: u8, to_h: u8) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT ts FROM sys_event WHERE kind = ?1 AND ts >= ?2")?;
        // 开机时间是 daemon 启动后补记的，比写入时间早，所以多回看一天
        let since = self.window.start - daytime::SECS_PER_DAY;
        let rows = stmt.query_map(params![SysEventKind::Boot as i64, since], |r| {
            r.get::<_, i64>(0)
        })?;
        for ts in rows {
            let h = daytime::local_hour(ts?, self.tz);
            if (from_h..to_h).contains(&h) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn flow_minutes(&self) -> Result<i64> {
        // 往前多看 3 小时，接上跨越两次评估的长专注
        let r = TimeRange::new(self.window.start - 3 * 3600, self.now);
        let spans = stats::focus_spans(self.conn, r)?;
        Ok(
            longest_streak(&spans, None, stats::app_detail::FOCUS_STREAK_GAP_SECS)
                .map_or(0, |s| s.secs() / 60),
        )
    }

    fn today(&self) -> Date {
        daytime::logical_day(self.now, self.start, self.tz)
    }

    fn light_weekday(&mut self) -> Result<bool> {
        let today = self.today();
        let yesterday = daytime::prev_day(today);
        let first = match self
            .state
            .next_light_day
            .as_deref()
            .and_then(daytime::parse_day_key)
        {
            Some(d) => d,
            None => match stats::together_since(self.conn)? {
                Some(t) => daytime::logical_day(t, self.start, self.tz),
                None => today,
            },
        }
        .max(today - Duration::days(MAX_LOOKBACK_DAYS));
        self.state.next_light_day = Some(daytime::day_key(today));
        if first > yesterday {
            return Ok(false);
        }
        let days = stats::daily_series(self.conn, first, yesterday, self.start, self.tz)?;
        Ok(days
            .iter()
            .any(|d| !daytime::is_weekend(d.day) && d.secs > 0 && d.secs < 3600))
    }

    fn day_streak(&self) -> Result<i64> {
        let today = self.today();
        let days = stats::daily_series(
            self.conn,
            today - Duration::days(6),
            today,
            self.start,
            self.tz,
        )?;
        // 今天还没用过不打断连续（可能只是还没开始）
        let mut it = days.iter().rev().peekable();
        if it.peek().is_some_and(|d| d.secs == 0) {
            it.next();
        }
        Ok(it.take_while(|d| d.secs > 0).count() as i64)
    }

    fn used_on_date(&self, month: u8, day: u8) -> Result<bool> {
        for s in stats::focus_spans(self.conn, self.window)? {
            let first = daytime::local_date(s.start_ts, self.tz);
            let last = daytime::local_date(s.end_ts - 1, self.tz);
            if daytime::days_between(first, last)
                .iter()
                .any(|d| u8::from(d.month()) == month && d.day() == day)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// 规则当前的进度值（会和旧进度取较大值）。
    fn progress(&mut self, rule: Rule) -> Result<i64> {
        let b = |x: bool| i64::from(x);
        Ok(match rule {
            Rule::FirstRun => 1,
            Rule::TotalKeys => self.totals.keys,
            Rule::TotalClicks => self.totals.clicks(),
            Rule::TotalScroll => self.totals.scroll,
            Rule::MouseMeters => self.totals.mouse_mm / 1000,
            Rule::Shortcut(c) => self.shortcut(c),
            Rule::ShortcutPair(a, c) => self.shortcut(a).min(self.shortcut(c)),
            Rule::UsedBetween(f, t) => b(self.used_between(f, t)?),
            Rule::BootBetween(f, t) => b(self.boot_between(f, t)?),
            Rule::FlowMinutes => self.flow_minutes()?,
            Rule::LightWeekday => b(self.light_weekday()?),
            Rule::DaysTogether => stats::days_together(self.conn, self.now, self.start, self.tz)?,
            Rule::DayStreak => self.day_streak()?,
            Rule::UsedOnDate(m, d) => b(self.used_on_date(m, d)?),
        })
    }
}

/// 增量评估全部成就，写入 `achievement` 表，返回本次新解锁的。
///
/// daemon 每次落盘后调用（约 60 秒一次）。`start` 是用户设置的一天起点。
pub fn evaluate(db: &Db, now: i64, start: DayStart, tz: &dyn TimeZone) -> Result<Vec<Unlocked>> {
    let conn = db.conn();
    let tx = conn.unchecked_transaction()?;
    let mut state = load_state(db)?;
    let mut existing = Vec::with_capacity(ACHIEVEMENTS.len());
    for def in ACHIEVEMENTS {
        existing.push(read_row(conn, def.id)?.unwrap_or((0, None)));
    }

    // 键鼠累计：推进游标，再临时加上未封口的部分
    let sealed = daytime::minute_floor(now) - SEAL_LAG_SECS;
    if sealed > state.minute_cursor {
        let add = input_sum(conn, state.minute_cursor, Some(sealed))?;
        state.totals.add(&add);
        state.minute_cursor = sealed;
    }
    let mut totals = state.totals;
    totals.add(&input_sum(conn, state.minute_cursor, None)?);

    let shortcuts: HashMap<String, i64> = {
        let mut stmt =
            conn.prepare_cached("SELECT combo, SUM(count) FROM shortcut_day GROUP BY combo")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };

    let window = TimeRange::new(state.last_eval.min(now), now);
    let mut unlocked = Vec::new();
    {
        let mut ctx = Ctx {
            conn,
            now,
            start,
            tz,
            window,
            totals,
            shortcuts,
            state: &mut state,
        };
        for (def, &(old, unlocked_at)) in ACHIEVEMENTS.iter().zip(existing.iter()) {
            if unlocked_at.is_some() {
                continue;
            }
            let p = ctx.progress(def.rule)?.clamp(0, def.target).max(old);
            let done = p >= def.target;
            if p == old && !done {
                continue;
            }
            let at = done.then_some(now);
            conn.execute(
                "INSERT INTO achievement(id, progress, unlocked_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET progress = excluded.progress,
                   unlocked_at = COALESCE(achievement.unlocked_at, excluded.unlocked_at)",
                params![def.id, p, at],
            )?;
            if done {
                unlocked.push(Unlocked {
                    def,
                    unlocked_at: now,
                });
            }
        }
    }
    state.last_eval = now;
    let json = serde_json::to_string(&state).unwrap_or_default();
    db.meta_set(META_STATE, &json)?;
    // 「待庆祝」和解锁在同一个事务里写入：写入失败就一起回滚，下次评估会重新解锁并补上庆祝。
    if !unlocked.is_empty() {
        let ids: Vec<&str> = unlocked.iter().map(|u| u.def.id).collect();
        super::push_pending_celebrations(db, &ids)?;
    }
    tx.commit()?;
    Ok(unlocked)
}

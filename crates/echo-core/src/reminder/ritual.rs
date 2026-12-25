//! 仪式触发判定（PRODUCT 2.3）和 `ritual_log` 读写。
//!
//! - 早安：过了一天起点后，第一次开机 / 解锁 / 唤醒，且当天还没触发过；周一附带上周周报入口；
//!   前一天没有触发收工卡片（而且那天有使用）时，附带昨日回顾。
//! - 收工：过了设定的收工时间后，第一次锁屏，且当天还没触发过。
//!
//! 触发即写入 `ritual_log`（同一天同一种仪式只会返回一次）。

use rusqlite::{Connection, params};
use time::{Date, Duration, Weekday};

use super::copy::Message;
use crate::config::Config;
use crate::convert::{self, format_duration, lines};
use crate::daytime::{self, TimeZone};
use crate::db::{Db, Result};
use crate::model::TimeRange;
use crate::stats;

pub const RITUAL_MORNING: &str = "morning";
pub const RITUAL_WRAP_UP: &str = "wrap_up";

/// daemon 收到的会话事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    Boot,
    Unlock,
    Wake,
    Lock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MorningCard {
    pub day: Date,
    pub days_together: i64,
    /// 周一：上周周报的周一
    pub weekly_report: Option<Date>,
    /// 昨天没收工：补昨日回顾
    pub recap: Option<Date>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrapUpCard {
    pub day: Date,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ritual {
    Morning(MorningCard),
    WrapUp(WrapUpCard),
}

/// 某天某种仪式是否已经触发过。
pub fn ritual_done(conn: &Connection, day: Date, kind: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM ritual_log WHERE day = ?1 AND kind = ?2)",
        params![daytime::day_key(day), kind],
        |r| r.get(0),
    )?)
}

/// 记录触发；返回 `true` 表示是当天第一次。
pub fn record_ritual(db: &Db, day: Date, kind: &str) -> Result<bool> {
    db.mark_ritual(&daytime::day_key(day), kind)
}

/// `[first, last]` 内的仪式记录（按日期排序）。
pub fn ritual_log(conn: &Connection, first: Date, last: Date) -> Result<Vec<(Date, String)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT day, kind FROM ritual_log WHERE day >= ?1 AND day <= ?2 ORDER BY day, kind",
    )?;
    let rows = stmt.query_map(
        params![daytime::day_key(first), daytime::day_key(last)],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (day, kind) = row?;
        if let Some(d) = daytime::parse_day_key(&day) {
            out.push((d, kind));
        }
    }
    Ok(out)
}

/// 处理一次会话事件，需要展示仪式卡片时返回它（并已写入 `ritual_log`）。
pub fn on_session_event(
    db: &Db,
    event: SessionEvent,
    now: i64,
    cfg: &Config,
    tz: &dyn TimeZone,
) -> Result<Option<Ritual>> {
    let conn = db.conn();
    let start = cfg.day_start();
    let day = daytime::logical_day(now, start, tz);
    let r = &cfg.rituals;
    match event {
        SessionEvent::Boot | SessionEvent::Unlock | SessionEvent::Wake => {
            if !r.morning || ritual_done(conn, day, RITUAL_MORNING)? {
                return Ok(None);
            }
            let yesterday = daytime::prev_day(day);
            let recap = if r.recap_missed_wrap_up && !ritual_done(conn, yesterday, RITUAL_WRAP_UP)?
            {
                let range = TimeRange::from(daytime::day_range(yesterday, start, tz));
                (stats::screen_secs(conn, range)? > 0).then_some(yesterday)
            } else {
                None
            };
            let weekly_report = (r.weekly_report && day.weekday() == Weekday::Monday)
                .then(|| day - Duration::days(7));
            if !record_ritual(db, day, RITUAL_MORNING)? {
                return Ok(None);
            }
            Ok(Some(Ritual::Morning(MorningCard {
                day,
                days_together: stats::days_together(conn, now, start, tz)?,
                weekly_report,
                recap,
            })))
        }
        SessionEvent::Lock => {
            if !r.wrap_up {
                return Ok(None);
            }
            let threshold = (i64::from(r.wrap_up_after.minutes_of_day()) * 60 - start.secs())
                .rem_euclid(daytime::SECS_PER_DAY);
            if daytime::secs_since_day_start(now, start, tz) < threshold
                || ritual_done(conn, day, RITUAL_WRAP_UP)?
                || !record_ritual(db, day, RITUAL_WRAP_UP)?
            {
                return Ok(None);
            }
            Ok(Some(Ritual::WrapUp(WrapUpCard { day })))
        }
    }
}

/// 一天的回顾：时长 + 最常用的应用 + 一个有趣的换算。
fn day_recap_lines(
    conn: &Connection,
    day: Date,
    cfg: &Config,
    tz: &dyn TimeZone,
    who: &str,
) -> Result<Vec<String>> {
    let range = TimeRange::from(daytime::day_range(day, cfg.day_start(), tz));
    let secs = stats::screen_secs(conn, range)?;
    let input = stats::input_totals(conn, range)?;
    let mut lines = vec![format!("{who}我们一起度过了 {}", format_duration(secs))];
    let rules = crate::app_display::DisplayRules::read(conn)?;
    let mut apps = stats::app_usage(conn, range)?;
    rules.project_usage(&mut apps);
    if let Some(top) = apps.first() {
        let name = crate::report::display_label(conn, &rules, top.app_id)?;
        if !name.is_empty() {
            lines.push(format!("和 {name} 待得最久"));
        }
    }
    if let Some(fun) = convert::pick_fun(&input, secs, day) {
        lines.push(fun);
    }
    Ok(lines)
}

/// 早安卡片的文字。
pub fn morning_message(
    conn: &Connection,
    card: &MorningCard,
    now: i64,
    cfg: &Config,
    tz: &dyn TimeZone,
) -> Result<Message> {
    let mut body = vec![lines::days_together_line(card.days_together)];
    if let Some(y) = card.recap {
        body.extend(day_recap_lines(conn, y, cfg, tz, "昨天")?);
    }
    if card.weekly_report.is_some() {
        body.push("上周的周报已经准备好了".to_string());
    }
    Ok(Message {
        title: lines::greeting(now, tz).to_string(),
        body: body.join("\n"),
        button: "开始今天",
        illustration: "bobo-wave",
    })
}

/// 收工卡片（今日回响）的文字。
pub fn wrap_up_message(
    conn: &Connection,
    card: &WrapUpCard,
    cfg: &Config,
    tz: &dyn TimeZone,
) -> Result<Message> {
    Ok(Message {
        title: "今日回响".to_string(),
        body: day_recap_lines(conn, card.day, cfg, tz, "今天")?.join("\n"),
        button: "收工啦",
        illustration: "bobo-nap",
    })
}

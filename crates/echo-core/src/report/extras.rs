//! 长图报告比卡片多出来的数据：一天里的节奏、完整的应用排行、最长一次专注、键位 / 快捷键排行、
//! 平均每天从几点开始。和 [`Report`] 分开查，卡片版不用为这些多花时间。

use std::collections::BTreeMap;

use rusqlite::Connection;

use super::{Report, display_label};
use crate::daytime::{self, DayStart, TimeZone};
use crate::db::Result;
use crate::model::AppId;
use crate::stats::{self, app_detail};

/// 应用排行最多几名。
pub const RANKING_LEN: usize = 6;
/// 键位排行最多几个。
pub const TOP_KEYS_LEN: usize = 8;
/// 快捷键排行最多几个。
pub const TOP_SHORTCUTS_LEN: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub struct RankedApp {
    pub app_id: AppId,
    pub name: String,
    pub secs: i64,
    /// 占总屏幕时间的比例 0–1
    pub share: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LongestFocus {
    pub app_id: AppId,
    pub name: String,
    pub start: i64,
    pub end: i64,
}

impl LongestFocus {
    pub fn secs(&self) -> i64 {
        self.end - self.start
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReportExtras {
    /// 按本地小时（0–23）的屏幕秒数
    pub hourly: [i64; 24],
    pub ranking: Vec<RankedApp>,
    pub longest_focus: Option<LongestFocus>,
    /// (键码, 名字, 次数)，只保留有名字的键
    pub top_keys: Vec<(u16, &'static str, i64)>,
    pub top_shortcuts: Vec<(String, i64)>,
    /// 有记录的日子里，平均每天第一次使用的时刻（距本地 0 点的秒数，按「一天起点」之后计算，可能超过 86400）
    pub first_use_avg: Option<i64>,
}

pub fn report_extras(
    conn: &Connection,
    r: &Report,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<ReportExtras> {
    let rules = crate::app_display::DisplayRules::read(conn)?;
    let mut spans = stats::focus_spans(conn, r.range)?;
    rules.project_spans(&mut spans);
    let hourly = app_detail::hourly_secs(&spans, tz);

    let mut ranking = Vec::new();
    for a in rules
        .shares(&stats::app_shares(conn, r.range)?)
        .into_iter()
        .filter(|a| a.secs > 0)
        .take(RANKING_LEN)
    {
        ranking.push(RankedApp {
            app_id: a.app_id,
            name: display_label(conn, &rules, a.app_id)?,
            secs: a.secs,
            share: a.share,
        });
    }

    let longest_focus =
        match app_detail::longest_streak(&spans, None, app_detail::FOCUS_STREAK_GAP_SECS) {
            Some(s) => Some(LongestFocus {
                app_id: s.app_id,
                name: display_label(conn, &rules, s.app_id)?,
                start: s.start,
                end: s.end,
            }),
            None => None,
        };

    let imported = crate::migration::keyboard(conn, r.first, r.last, start, tz)?;
    let top_keys = imported
        .merged_keys(stats::key_counts(conn, r.range)?)
        .into_iter()
        .filter_map(|(vk, n)| stats::vk_name(vk).map(|name| (vk, name, n)))
        .take(TOP_KEYS_LEN)
        .collect();
    let mut top_shortcuts =
        imported.merged_shortcuts(stats::shortcut_counts(conn, r.first, r.last)?);
    top_shortcuts.truncate(TOP_SHORTCUTS_LEN);

    // 每个逻辑日最早的开始时刻
    let mut firsts: BTreeMap<time::Date, i64> = BTreeMap::new();
    for s in spans.iter().filter(|s| s.end_ts > s.start_ts) {
        let day = daytime::logical_day(s.start_ts, start, tz);
        firsts
            .entry(day)
            .and_modify(|t| *t = (*t).min(s.start_ts))
            .or_insert(s.start_ts);
    }
    let first_use_avg = (!firsts.is_empty()).then(|| {
        let sum: i64 = firsts
            .values()
            .map(|&ts| daytime::secs_since_day_start(ts, start, tz) + start.secs())
            .sum();
        sum / firsts.len() as i64
    });

    Ok(ReportExtras {
        hourly,
        ranking,
        longest_focus,
        top_keys,
        top_shortcuts,
        first_use_avg,
    })
}

//! 报告（PRODUCT 2.5）：周报、月报、年度回响。
//!
//! 报告是一组竖版卡片，每张一个主题：总时长与对比、最爱应用 Top 3、最忙的一天、最晚的一次使用、
//! 键盘之最、鼠标里程换算、波波的总结。这里只生成数据和文案，排版和 PNG 导出在 UI 里做。

use rusqlite::{Connection, OptionalExtension};
use time::{Date, Month};

use crate::config::ClockTime;
use crate::convert::{self, lines::Period};
use crate::daytime::{self, DayStart, TimeZone};
use crate::db::Result;
use crate::model::{AppId, DayTotal, InputCounts, TimeRange};
use crate::stats::{self, AppShare, PeriodCompare};

pub use crate::convert::lines::Period as ReportKind;

mod extras;
pub use extras::{
    LongestFocus, RANKING_LEN, RankedApp, ReportExtras, TOP_KEYS_LEN, TOP_SHORTCUTS_LEN,
    report_extras,
};

/// 最晚的一次使用（按「距一天起点最远」算：起点 4:00 时，凌晨 2 点比晚上 11 点更晚）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatestUse {
    /// 结束使用的时刻（unix 秒）
    pub ts: i64,
    /// 所属逻辑日
    pub day: Date,
    /// 本地钟点
    pub clock: ClockTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KeyboardHighlights {
    pub imported_days: usize,
    pub total_keys: i64,
    /// 最常按的键：(vk, 次数)
    pub top_key: Option<(u16, i64)>,
    /// 最常按的键的名字（`A`、`空格`…）
    pub top_key_name: Option<&'static str>,
    /// 快捷键冠军
    pub top_shortcut: Option<(String, i64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub kind: ReportKind,
    pub first: Date,
    pub last: Date,
    pub range: TimeRange,
    pub total_secs: i64,
    /// 与上一个同长度区间的对比（只有差值）
    pub compare: PeriodCompare,
    pub daily_avg_secs: i64,
    /// 有使用记录的天数
    pub active_days: usize,
    pub daily: Vec<DayTotal>,
    /// 最爱应用 Top 3
    pub top_apps: Vec<AppShare>,
    /// Top 3 的显示名（与 `top_apps` 对应）
    pub top_app_names: Vec<String>,
    pub busiest_day: Option<DayTotal>,
    pub latest_use: Option<LatestUse>,
    pub keyboard: KeyboardHighlights,
    pub input: InputCounts,
    /// 鼠标里程换算的一句话
    pub mouse_line: String,
    /// 波波的总结
    pub bobo_line: String,
}

/// 生成好的报告标题，例如「12 月 7 日 – 12 月 13 日」「2026 年 12 月」「2026 年度回响」。
pub fn report_title(r: &Report) -> String {
    match r.kind {
        Period::Week => format!(
            "{} 月 {} 日 – {} 月 {} 日",
            u8::from(r.first.month()),
            r.first.day(),
            u8::from(r.last.month()),
            r.last.day()
        ),
        Period::Month => format!("{} 年 {} 月", r.first.year(), u8::from(r.first.month())),
        Period::Year => format!("{} 年度回响", r.first.year()),
    }
}

/// 周报：`monday` 所在的那一周（传任意一天都会对齐到周一）。
pub fn weekly_report(
    conn: &Connection,
    monday: Date,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<Report> {
    let first = daytime::week_monday(monday);
    let last = first + time::Duration::days(6);
    build_report(conn, Period::Week, first, last, start, tz)
}

/// 月报：`year` 年 `month` 月。
pub fn monthly_report(
    conn: &Connection,
    year: i32,
    month: Month,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<Report> {
    let any = Date::from_calendar_date(year, month, 1).unwrap_or(Date::MIN);
    let (first, last) = daytime::month_bounds(any);
    build_report(conn, Period::Month, first, last, start, tz)
}

/// 年度回响：`year` 年 1 月 1 日到 12 月 31 日。
pub fn yearly_report(
    conn: &Connection,
    year: i32,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<Report> {
    let first = Date::from_calendar_date(year, Month::January, 1).unwrap_or(Date::MIN);
    let last = Date::from_calendar_date(year, Month::December, 31).unwrap_or(Date::MIN);
    build_report(conn, Period::Year, first, last, start, tz)
}

/// 应用的显示名（FileDescription 优先，其次 exe 名去掉 `.exe`）；找不到返回空串。
pub fn app_label(conn: &Connection, id: AppId) -> Result<String> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT exe_name, display_name FROM app WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.map_or_else(String::new, |(exe_name, display_name)| {
        crate::model::AppInfo {
            id,
            exe_path: String::new(),
            exe_name,
            display_name,
            excluded: false,
            first_seen: 0,
        }
        .label()
        .to_string()
    }))
}

pub(crate) fn display_label(
    conn: &Connection,
    rules: &crate::app_display::DisplayRules,
    id: AppId,
) -> Result<String> {
    match rules.alias(id) {
        Some(name) => Ok(name.into()),
        None => app_label(conn, id),
    }
}

/// 区间内「最晚」的一次使用。
pub fn latest_use(
    conn: &Connection,
    range: TimeRange,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<Option<LatestUse>> {
    let spans = stats::focus_spans(conn, range)?;
    Ok(spans
        .iter()
        .filter(|s| s.end_ts > s.start_ts)
        .max_by_key(|s| {
            (
                daytime::secs_since_day_start(s.end_ts - 1, start, tz),
                s.end_ts,
            )
        })
        .map(|s| {
            let secs = daytime::local_secs_of_day(s.end_ts, tz);
            LatestUse {
                ts: s.end_ts,
                day: daytime::logical_day(s.end_ts - 1, start, tz),
                clock: ClockTime::new((secs / 3600) as u8, (secs % 3600 / 60) as u8),
            }
        }))
}

/// 任意 `[first, last]` 的报告。
pub fn build_report(
    conn: &Connection,
    kind: ReportKind,
    first: Date,
    last: Date,
    start: DayStart,
    tz: &dyn TimeZone,
) -> Result<Report> {
    let summary = stats::period_summary(conn, first, last, last, start, tz)?;
    let range = summary.range;
    let imported = crate::migration::keyboard(conn, first, last, start, tz)?;
    let mut input = stats::input_totals(conn, range)?;
    input.add(&imported.input);
    let rules = crate::app_display::DisplayRules::read(conn)?;
    let top_apps: Vec<AppShare> = rules.shares(&summary.apps).into_iter().take(3).collect();
    let top_app_names = top_apps
        .iter()
        .map(|a| display_label(conn, &rules, a.app_id))
        .collect::<Result<Vec<_>>>()?;
    let busiest_day = summary
        .daily
        .iter()
        .filter(|d| d.secs > 0)
        .max_by_key(|d| (d.secs, std::cmp::Reverse(d.day)))
        .copied();
    let top_key = imported
        .merged_keys(stats::key_counts(conn, range)?)
        .into_iter()
        .next();
    let keyboard = KeyboardHighlights {
        imported_days: imported.days,
        total_keys: input.keys,
        top_key,
        top_key_name: top_key.and_then(|(vk, _)| stats::vk_name(vk)),
        top_shortcut: imported
            .merged_shortcuts(stats::shortcut_counts(conn, first, last)?)
            .into_iter()
            .next(),
    };
    let mouse_line = convert::pick_mouse(input.mouse_mm, last);
    let bobo_line = convert::lines::report_summary_line(
        kind,
        summary.total_secs,
        &input,
        top_app_names.first().map(String::as_str),
        last,
    );
    Ok(Report {
        kind,
        first,
        last,
        range,
        total_secs: summary.total_secs,
        compare: summary.compare,
        daily_avg_secs: summary.daily_avg_secs,
        active_days: summary.daily.iter().filter(|d| d.secs > 0).count(),
        daily: summary.daily,
        top_apps,
        top_app_names,
        busiest_day,
        latest_use: latest_use(conn, range, start, tz)?,
        keyboard,
        input,
        mouse_line,
        bobo_line,
    })
}

/// 报告的「是否已生成 / 可查看」判断：周报在下周一之后、月报在下月 1 日之后、年度回响从 12 月 15 日开放。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportAvailability {
    /// 最近一份可以看的周报（周一）
    pub last_week_monday: Date,
    /// 最近一份可以看的月报（年, 月）
    pub last_month: (i32, u8),
    /// 今年的年度回响是否开放
    pub year_open: bool,
}

/// 根据今天（逻辑日）算出可以看哪些报告。
pub fn availability(today: Date) -> ReportAvailability {
    let last_week_monday = daytime::week_monday(today) - time::Duration::days(7);
    let (first_of_month, _) = daytime::month_bounds(today);
    let prev = daytime::prev_day(first_of_month);
    ReportAvailability {
        last_week_monday,
        last_month: (prev.year(), u8::from(prev.month())),
        year_open: today.month() == Month::December && today.day() >= 15,
    }
}

#[cfg(test)]
mod tests;

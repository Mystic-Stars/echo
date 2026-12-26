use echo_core::config::ClockTime;
use echo_core::daytime::DayStart;
use echo_core::model::{DayTotal, InputCounts, TimeRange};
use echo_core::report::{KeyboardHighlights, LatestUse, Report, ReportKind};
use echo_core::stats::{AppShare, PeriodCompare};
use time::Date;
use time::macros::date;

use super::period::ReportPeriod;
use super::view::{self, Inputs, Kind, Pose};
use super::view_charts;

fn day_total(day: Date, secs: i64) -> DayTotal {
    DayTotal {
        day,
        range: TimeRange::new(0, 0),
        secs,
    }
}

pub(super) fn week_report() -> Report {
    let first = date!(2026 - 11 - 30);
    let daily: Vec<DayTotal> = (0..7)
        .map(|i| {
            day_total(
                first + time::Duration::days(i),
                [3600, 7200, 30_000, 0, 3600, 600, 0][i as usize],
            )
        })
        .collect();
    let total: i64 = daily.iter().map(|d| d.secs).sum();
    Report {
        kind: ReportKind::Week,
        first,
        last: first + time::Duration::days(6),
        range: TimeRange::new(0, 0),
        total_secs: total,
        compare: PeriodCompare {
            current_secs: total,
            previous_secs: total - 7500,
            previous_range: TimeRange::new(0, 0),
            delta_secs: 7500,
        },
        daily_avg_secs: total / 7,
        active_days: 5,
        busiest_day: Some(daily[2]),
        daily,
        top_apps: vec![
            AppShare {
                app_id: 3,
                secs: 20_000,
                share: 0.5,
            },
            AppShare {
                app_id: 9,
                secs: 10_000,
                share: 0.25,
            },
        ],
        top_app_names: vec!["Code".into(), "Edge".into()],
        latest_use: Some(LatestUse {
            ts: 0,
            day: date!(2026 - 12 - 02),
            clock: ClockTime::new(1, 23),
        }),
        keyboard: KeyboardHighlights {
            imported_days: 0,
            total_keys: 12_345,
            top_key: Some((0x20, 2000)),
            top_key_name: Some("空格"),
            top_shortcut: Some(("Ctrl+C".into(), 321)),
        },
        input: InputCounts {
            keys: 12_345,
            lclick: 100,
            rclick: 10,
            mclick: 0,
            scroll: 50,
            mouse_mm: 1_234_567,
        },
        mouse_line: String::new(),
        bobo_line: "这一周，我们一起度过了 11 小时 50 分".into(),
    }
}

fn build(r: &Report, period: ReportPeriod) -> Vec<view::Card> {
    view::build(&Inputs {
        report: r,
        period,
        today: date!(2026 - 12 - 12),
        since: Some(date!(2026 - 10 - 01)),
        latest_pos: Some(0.89),
        day_start: DayStart::default(),
    })
}

#[test]
fn week_has_eight_cards_and_bobo_at_most_twice() {
    let r = week_report();
    let cards = build(&r, ReportPeriod::Week(r.first));
    let kinds: Vec<Kind> = cards.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        vec![
            Kind::Cover,
            Kind::Total,
            Kind::Apps,
            Kind::Busiest,
            Kind::Latest,
            Kind::Keyboard,
            Kind::Mouse,
            Kind::Summary
        ]
    );
    assert_eq!(cards[0].bobo, Pose::Glasses);
    assert_eq!(cards[7].bobo, Pose::Wave);
    assert_eq!(cards[1].index, "2 / 8");
    assert_eq!(cards[1].footer, "周报 · 11 月 30 日 – 12 月 6 日");
    // 10 月 1 日（周四）所在周是第 1 周，11 月 30 日那周是第 10 周
    assert_eq!(cards[0].detail, "这是我们一起的第 10 周");
}

#[test]
fn total_and_compare_are_neutral() {
    let r = week_report();
    let cards = build(&r, ReportPeriod::Week(r.first));
    let t = &cards[1];
    assert_eq!((t.n1, t.u1.as_str()), (12.0, "小时"));
    assert!(t.show_n2);
    assert_eq!((t.n2, t.u2.as_str()), (30.0, "分"));
    assert_eq!(t.chip, "比上周多 2 小时 5 分");
    assert_eq!(view::compare_text(ReportKind::Month, 100, 0), "");
    assert_eq!(
        view::compare_text(ReportKind::Year, 3600, 3630),
        "和去年差不多"
    );
    assert_eq!(
        view::compare_text(ReportKind::Week, 0, 7200),
        "比上周少 2 小时"
    );
}

#[test]
fn apps_keyboard_and_latest() {
    let r = week_report();
    let cards = build(&r, ReportPeriod::Week(r.first));
    let apps = &cards[2];
    assert_eq!(apps.hero_text, "Code");
    assert_eq!(apps.rows.len(), 2);
    assert_eq!(apps.rows[0].share, 1.0);
    assert_eq!(apps.rows[1].share, 0.5);
    assert_eq!(apps.rows[1].initial, "E");

    let kb = &cards[5];
    assert_eq!(kb.rows[0].keys, vec!["空格".to_string()]);
    assert_eq!(kb.rows[1].keys, vec!["Ctrl".to_string(), "C".to_string()]);
    assert_eq!(kb.rows[1].value, "321 次");

    let late = &cards[4];
    assert_eq!(late.hero_text, "01:23");
    assert_eq!(late.detail, "12 月 2 日 · 周三");
    assert!((late.marker - 0.89).abs() < 1e-6);
    assert_eq!(late.ticks, vec!["04:00", "16:00", "次日 04:00"]);
    assert_eq!(late.note, "那天忙到了第二天，辛苦啦");
}

#[test]
fn busiest_bars_highlight_the_top_day() {
    let r = week_report();
    let bars = view_charts::bars(&r);
    assert_eq!(bars.len(), 7);
    assert!(bars[2].highlight);
    assert_eq!(bars[2].value, 1.0);
    assert_eq!(bars.iter().filter(|b| b.highlight).count(), 1);
    assert_eq!(bars[0].label, "一");
}

#[test]
fn year_adds_highlights_and_monthly_bars() {
    let mut r = week_report();
    r.kind = ReportKind::Year;
    let cards = build(&r, ReportPeriod::Year(2026));
    assert_eq!(cards.len(), 9);
    assert_eq!(cards[1].kind, Kind::Highlights);
    assert_eq!(cards[8].bobo, Pose::Celebrate);
    assert_eq!(cards[0].detail, "这是我们一起的第 1 年");
    let bars = view_charts::bars(&r);
    assert_eq!(bars.len(), 12);
    // 11 月 30 日在 11 月，其余 6 天在 12 月
    assert!(bars[11].highlight);
    assert_eq!(bars[0].label, "1 月");
}

#[test]
fn together_line_edges() {
    assert_eq!(view::together_line(ReportPeriod::Year(2026), None), "");
    assert_eq!(
        view::together_line(
            ReportPeriod::Week(date!(2026 - 09 - 21)),
            Some(date!(2026 - 10 - 01))
        ),
        ""
    );
    assert_eq!(
        view::together_line(
            ReportPeriod::Month(2027, time::Month::January),
            Some(date!(2026 - 10 - 31))
        ),
        "这是我们一起的第 4 个月"
    );
}

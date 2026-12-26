//! 把 `echo_core::report::Report` 整理成一组卡片（纯数据，可单元测试）。
//!
//! 每张卡一个主题、一个主角；文案只陈述不评判（DESIGN 10），环比用中性的标签。

use echo_core::convert::{self, format_amount, format_count, format_duration};
use echo_core::daytime::{self, DayStart};
use echo_core::report::{Report, ReportKind};
use time::Date;

use super::period::ReportPeriod;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Cover,
    Highlights,
    Total,
    Apps,
    Busiest,
    Latest,
    Keyboard,
    Mouse,
    Summary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Pose {
    #[default]
    Glasses,
    Wave,
    Celebrate,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Row {
    pub label: String,
    pub value: String,
    pub sub: String,
    pub color_id: i32,
    pub initial: String,
    pub share: f32,
    pub keys: Vec<String>,
}

impl Row {
    fn stat(label: &str, value: String, sub: String) -> Self {
        Row {
            label: label.to_string(),
            value,
            sub,
            color_id: -1,
            share: -1.0,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Bar {
    pub value: f32,
    pub label: String,
    pub highlight: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Card {
    pub kind: Kind,
    pub eyebrow: String,
    pub index: String,
    pub lead: String,
    pub hero_text: String,
    pub n1: f32,
    pub n1_decimals: i32,
    pub u1: String,
    pub show_n2: bool,
    pub n2: f32,
    pub u2: String,
    pub detail: String,
    pub chip: String,
    pub note: String,
    pub rows: Vec<Row>,
    pub bars: Vec<Bar>,
    pub marker: f32,
    pub ticks: Vec<String>,
    pub bobo: Pose,
    pub footer: String,
}

impl Card {
    pub(super) fn new(kind: Kind, eyebrow: &str) -> Self {
        Card {
            kind,
            eyebrow: eyebrow.to_string(),
            marker: -1.0,
            ..Default::default()
        }
    }

    /// 时长主角：`32 小时 15 分`；不到 1 小时只显示分钟；≥ 100 小时不显示分钟。
    pub(super) fn set_duration(&mut self, secs: i64) {
        let mins = secs.max(0) / 60;
        let (h, m) = (mins / 60, mins % 60);
        if h == 0 {
            (self.n1, self.u1) = (m as f32, "分钟".into());
        } else {
            (self.n1, self.u1) = (h as f32, "小时".into());
            if h < 100 && m > 0 {
                (self.show_n2, self.n2, self.u2) = (true, m as f32, "分".into());
            }
        }
    }
}

pub struct Inputs<'a> {
    pub report: &'a Report,
    pub period: ReportPeriod,
    pub today: Date,
    /// 最早一条记录所在的逻辑日（算「第 N 周」）
    pub since: Option<Date>,
    /// 最晚的一次在「一天起点 → 次日起点」上的位置 0–1
    pub latest_pos: Option<f64>,
    pub day_start: DayStart,
}

/// 这一期有没有任何记录。
pub fn has_data(r: &Report) -> bool {
    r.total_secs > 0 || !r.input.is_zero()
}

const WEEKDAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];

fn weekday(d: Date) -> &'static str {
    WEEKDAYS[d.weekday().number_days_from_monday() as usize]
}

/// 「12 月 2 日 · 周三」
pub fn day_label(d: Date) -> String {
    format!("{} 月 {} 日 · {}", u8::from(d.month()), d.day(), weekday(d))
}

fn prev_noun(kind: ReportKind) -> &'static str {
    match kind {
        ReportKind::Week => "上周",
        ReportKind::Month => "上个月",
        ReportKind::Year => "去年",
    }
}

pub(super) fn next_line(kind: ReportKind) -> &'static str {
    match kind {
        ReportKind::Week => "下周见",
        ReportKind::Month => "下个月见",
        ReportKind::Year => "明年见",
    }
}

/// 中性的环比：「比上周多 2 小时 5 分」「和上周差不多」；上一期没有记录时不显示。
pub fn compare_text(kind: ReportKind, cur: i64, prev: i64) -> String {
    if prev <= 0 {
        return String::new();
    }
    let delta = cur - prev;
    let noun = prev_noun(kind);
    if delta.abs() < 60 {
        format!("和{noun}差不多")
    } else if delta > 0 {
        format!("比{noun}多 {}", format_duration(delta))
    } else {
        format!("比{noun}少 {}", format_duration(-delta))
    }
}

/// 最忙的一天和日均比：「比日均多 3 小时」；差不到 1 分钟时不显示。
pub fn compare_text_daily(day: i64, avg: i64) -> String {
    let delta = day - avg;
    if avg <= 0 || delta < 60 {
        String::new()
    } else {
        format!("比日均多 {}", format_duration(delta))
    }
}

/// 「这是我们一起的第 N 周」（没有记录或这一期在相识之前时返回空串）。
pub fn together_line(period: ReportPeriod, since: Option<Date>) -> String {
    let Some(since) = since else {
        return String::new();
    };
    let first = period.first();
    let (n, unit) = match period {
        ReportPeriod::Week(_) => (
            daytime::days_diff(daytime::week_monday(since), first).div_euclid(7) + 1,
            "周",
        ),
        ReportPeriod::Month(..) => (
            i64::from(first.year() - since.year()) * 12 + i64::from(u8::from(first.month()))
                - i64::from(u8::from(since.month()))
                + 1,
            "个月",
        ),
        ReportPeriod::Year(y) => (i64::from(y - since.year()) + 1, "年"),
    };
    if n < 1 {
        String::new()
    } else {
        format!("这是我们一起的第 {n} {unit}")
    }
}

/// 距离主角：`< 1000 m` 用米，否则公里保留一位小数。
pub(super) fn distance(mm: i64) -> (f32, i32, &'static str) {
    let m = mm.max(0) as f64 / 1000.0;
    if m < 1000.0 {
        (m.round() as f32, 0, "m")
    } else {
        ((m / 100.0).round() as f32 / 10.0, 1, "km")
    }
}

/// 整组卡片（年度回响多一张「这一年」）。
pub fn build(i: &Inputs) -> Vec<Card> {
    let r = i.report;
    let title = i.period.title();
    let footer = format!("{title} · {}", i.period.label(i.today));
    let mut cards = vec![cover(i)];
    if r.kind == ReportKind::Year {
        cards.push(highlights(r));
    }
    cards.push(total(r));
    cards.push(apps(r));
    cards.push(super::view_charts::busiest(r));
    cards.push(super::view_charts::latest(r, i.latest_pos, i.day_start));
    cards.push(keyboard(r));
    cards.push(mouse(r));
    cards.push(summary(r));
    let n = cards.len();
    for (k, c) in cards.iter_mut().enumerate() {
        c.index = format!("{} / {n}", k + 1);
        c.footer.clone_from(&footer);
    }
    cards
}

fn cover(i: &Inputs) -> Card {
    let mut c = Card::new(Kind::Cover, i.period.title());
    c.hero_text = i.period.label(i.today);
    c.detail = together_line(i.period, i.since);
    c.note = "你和 Windows 的每一天，都值得被记住。".into();
    c.bobo = Pose::Glasses;
    c
}

fn highlights(r: &Report) -> Card {
    let mut c = Card::new(Kind::Highlights, "这一年");
    c.lead = "这一年，我们一起度过了".into();
    c.n1 = (r.total_secs.max(0) / 3600) as f32;
    c.u1 = "小时".into();
    if r.total_secs >= 86_400 {
        c.detail = format!(
            "差不多是 {} 个完整的 24 小时",
            format_amount(r.total_secs as f64 / 86_400.0)
        );
    }
    if let (Some(a), Some(name)) = (r.top_apps.first(), r.top_app_names.first()) {
        c.rows
            .push(Row::stat("最爱应用", name.clone(), format_duration(a.secs)));
    }
    if let Some(d) = r.busiest_day {
        c.rows.push(Row::stat(
            "最长的一天",
            format!("{} 月 {} 日", u8::from(d.day.month()), d.day.day()),
            format_duration(d.secs),
        ));
    }
    c.rows.push(Row::stat(
        "累计按键",
        format!("{} 次", format_count(r.input.keys)),
        format!(
            "够打完 {} 页《小王子》",
            format_amount(convert::book_pages(r.input.keys))
        ),
    ));
    c.rows.push(Row::stat(
        "鼠标里程",
        convert::format_distance(r.input.mouse_mm),
        format!(
            "绕标准操场 {} 圈",
            format_amount(convert::track_laps(r.input.mouse_mm))
        ),
    ));
    c
}

fn total(r: &Report) -> Card {
    let mut c = Card::new(Kind::Total, "屏幕时间");
    c.lead = format!("{}，我们一起度过了", r.kind.noun());
    c.set_duration(r.total_secs);
    c.chip = compare_text(r.kind, r.compare.current_secs, r.compare.previous_secs);
    if r.total_secs >= 3600 {
        c.note = format!(
            "这些时间，够看 {} 部电影",
            format_amount(convert::movies(r.total_secs))
        );
    }
    c.rows.push(Row::stat(
        "日均",
        format_duration(r.daily_avg_secs),
        String::new(),
    ));
    c.rows.push(Row::stat(
        "有记录的天数",
        format!("{} / {} 天", r.active_days, r.daily.len()),
        String::new(),
    ));
    c
}

fn apps(r: &Report) -> Card {
    let mut c = Card::new(Kind::Apps, "最爱应用");
    c.lead = format!("{}使用时间最长的是", r.kind.noun());
    let top_share = r.top_apps.first().map_or(0.0, |a| a.share);
    match (r.top_apps.first(), r.top_app_names.first()) {
        (Some(a), Some(name)) => {
            c.hero_text = name.clone();
            c.detail = format!(
                "{} · 占 {}%",
                format_duration(a.secs),
                (a.share * 100.0).round() as i64
            );
        }
        _ => {
            c.hero_text = "—".into();
            c.detail = "这段时间还没有打开过应用".into();
        }
    }
    for (a, name) in r.top_apps.iter().zip(&r.top_app_names) {
        c.rows.push(Row {
            label: name.clone(),
            value: format_duration(a.secs),
            color_id: crate::theme::data_color_index(a.app_id) as i32,
            initial: name.chars().next().map(String::from).unwrap_or_default(),
            share: if top_share > 0.0 {
                (a.share / top_share) as f32
            } else {
                0.0
            },
            ..Default::default()
        });
    }
    c
}

fn keyboard(r: &Report) -> Card {
    let k = &r.keyboard;
    let mut c = Card::new(Kind::Keyboard, "键盘之最");
    c.lead = format!("{}一共敲下了", r.kind.noun());
    c.n1 = k.total_keys.max(0) as f32;
    c.u1 = "次".into();
    if k.total_keys > 0 {
        c.detail = format!(
            "够打完 {} 页《小王子》",
            format_amount(convert::book_pages(k.total_keys))
        );
    }
    if k.imported_days > 0 {
        c.detail = format!("含 KeyStats 的 {} 天历史汇总", k.imported_days);
    }
    let mut key = Row::stat("最常按的键", String::new(), "还没有记录".into());
    if let (Some((_, n)), Some(name)) = (k.top_key, k.top_key_name) {
        key.keys = vec![name.to_string()];
        key.value = format!("{} 次", format_count(n));
    }
    let mut combo = Row::stat("最常用的快捷键", String::new(), "还没有记录".into());
    if let Some((s, n)) = &k.top_shortcut {
        combo.keys = s.split('+').map(|p| p.trim().to_string()).collect();
        combo.value = format!("{} 次", format_count(*n));
    }
    c.rows = vec![key, combo];
    c
}

pub(super) fn mouse(r: &Report) -> Card {
    let input = &r.input;
    let mut c = Card::new(Kind::Mouse, "鼠标里程");
    c.lead = format!("{}，鼠标一共走了", r.kind.noun());
    (c.n1, c.n1_decimals, c.u1) = {
        let (n, d, u) = distance(input.mouse_mm);
        (n, d, u.into())
    };
    let clicks = input.lclick + input.rclick + input.mclick;
    c.rows = vec![
        Row::stat(
            "绕标准操场",
            format!("{} 圈", format_amount(convert::track_laps(input.mouse_mm))),
            String::new(),
        ),
        Row::stat(
            "从天安门走到故宫",
            format!(
                "{} 次",
                format_amount(convert::palace_walks(input.mouse_mm))
            ),
            String::new(),
        ),
        Row::stat(
            "点击",
            format!("{} 次", format_count(clicks)),
            format!("够点 {} 次赞", format_amount(convert::likes(clicks))),
        ),
        Row::stat(
            "滚轮",
            format!("{} 格", format_count(input.scroll)),
            format!(
                "滚过了 {} 层楼高的网页",
                format_amount(convert::scroll_floors(input.scroll))
            ),
        ),
    ];
    c
}

fn summary(r: &Report) -> Card {
    let mut c = Card::new(Kind::Summary, "波波的总结");
    c.hero_text = r.bobo_line.clone();
    c.note = next_line(r.kind).into();
    c.bobo = if r.kind == ReportKind::Year {
        Pose::Celebrate
    } else {
        Pose::Wave
    };
    c
}

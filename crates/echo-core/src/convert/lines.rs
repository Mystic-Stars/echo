//! 波波说的话：问候语、「今日一句」、报告总结句。
//!
//! 语气（DESIGN 第 10 节）：口语、简短、有画面感；每句最多一个语气词（啦 / ～ / 呀）；不评判，
//! 只说「今天用了 9 小时」，不说「用太久了」。

use time::Date;

use super::{
    book_pages, daily, format_amount, format_count, format_duration, stable_index, track_laps,
};
use crate::daytime::{TimeZone, local_hour};
use crate::model::InputCounts;

/// 一天里的时段，决定问候语和波波的动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TimeOfDay {
    /// 5:00–11:00
    Morning,
    /// 11:00–13:00
    Noon,
    /// 13:00–18:00
    Afternoon,
    /// 18:00–23:00
    Evening,
    /// 23:00–5:00
    LateNight,
}

impl TimeOfDay {
    pub fn from_hour(hour: u8) -> Self {
        match hour {
            5..=10 => TimeOfDay::Morning,
            11..=12 => TimeOfDay::Noon,
            13..=17 => TimeOfDay::Afternoon,
            18..=22 => TimeOfDay::Evening,
            _ => TimeOfDay::LateNight,
        }
    }

    pub fn at(ts: i64, tz: &dyn TimeZone) -> Self {
        Self::from_hour(local_hour(ts, tz))
    }

    /// 主页标题的问候语。
    pub fn greeting(self) -> &'static str {
        match self {
            TimeOfDay::Morning => "早上好",
            TimeOfDay::Noon => "中午好",
            TimeOfDay::Afternoon => "下午好",
            TimeOfDay::Evening => "晚上好",
            TimeOfDay::LateNight => "夜深了",
        }
    }

    /// 这个时段波波的插画（`assets/illustrations/<名字>.png`）。
    pub fn bobo_illustration(self) -> &'static str {
        match self {
            TimeOfDay::Morning => "bobo-tea",
            TimeOfDay::Noon | TimeOfDay::Afternoon => "bobo-wave",
            TimeOfDay::Evening => "bobo-idle",
            TimeOfDay::LateNight => "bobo-blanket",
        }
    }

    fn salt(self) -> u64 {
        self as u64 + 100
    }
}

/// 问候语（按本地时间）。
pub fn greeting(ts: i64, tz: &dyn TimeZone) -> &'static str {
    TimeOfDay::at(ts, tz).greeting()
}

/// 「今天是我们相处的第 N 天」。
pub fn days_together_line(days: i64) -> String {
    if days <= 1 {
        "今天是我们认识的第一天".to_string()
    } else {
        format!("今天是我们相处的第 {days} 天")
    }
}

/// 「今日一句」需要的当天数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DailyContext {
    /// 逻辑日（决定选哪一句）
    pub day: Option<Date>,
    pub screen_secs: i64,
    pub input: InputCounts,
    /// 最常用应用的名字
    pub top_app: Option<String>,
    pub days_together: i64,
}

const MORNING_LINES: &[&str] = &[
    "早，我这杯茶还烫着",
    "来啦，今天从哪儿开始？",
    "我也刚醒，先陪你坐一会儿",
    "早，昨晚睡得好吗？",
    "早餐吃了什么？我有点好奇",
    "今天想先听首什么歌？",
    "你慢慢来，我先吹吹茶",
    "见到你了，早安",
];
const NOON_LINES: &[&str] = &[
    "中午吃什么，想好了吗？",
    "我给你留了个靠窗的位子",
    "饭点到了，我也有点饿了",
    "吃完饭，要一起出去走走吗？",
    "要是想眯一会儿，我就小点声",
    "午休想听歌，还是想安静会儿？",
    "去吃饭的话，我在这儿等你",
    "一到中午就想念家里的菜",
];
const AFTERNOON_LINES: &[&str] = &[
    "下午好，要分你一块饼干吗？",
    "你忙你的，我在这儿坐坐",
    "一起伸个懒腰？",
    "这会儿喝茶，还是喝咖啡？",
    "想歇一会儿的话，我陪你发呆",
    "你那边的窗外，能看见树吗？",
    "下午有点犯困，我去洗把脸",
    "有点想吃刚出炉的面包了",
];
const EVENING_LINES: &[&str] = &[
    "今天过得怎么样？",
    "要不要一起挑部电影？",
    "晚饭吃到喜欢的菜了吗？",
    "我往旁边挪挪，咱俩一起看",
    "我喜欢晚上这会儿，能慢慢来",
    "这个点，想开盏小灯听听歌",
    "今天有哪件小事让你笑了吗？",
    "今晚想做点什么？我陪你",
];
const LATE_LINES: &[&str] = &[
    "毯子够大，分你一半",
    "我把声音放轻一点",
    "这么安静，连翻页声都听得见",
    "有点困了，我靠着你坐会儿",
    "睡前还想听首歌吗？",
    "我在呢，你慢慢收尾",
    "先说声晚安，免得一会儿睡着了",
    "我打了个哈欠，传给你了吗？",
];

/// 波波的「今日一句」：先看时段，再看有没有数据，从候选里按「日期 + 时段」稳定地选一句。
pub fn bobo_daily_line(ctx: &DailyContext, tod: TimeOfDay) -> String {
    if ctx.days_together > 1 && ctx.days_together % 100 == 0 {
        // 整百天优先
        return format!("我们认识 {} 天啦", ctx.days_together);
    }
    let day = ctx.day.unwrap_or(Date::MIN);
    // 气泡会保留一个时段。换算留给下方实时更新的卡片，避免念两遍或数字对不上。
    let mut pool = match tod {
        TimeOfDay::Morning => MORNING_LINES,
        TimeOfDay::Noon => NOON_LINES,
        TimeOfDay::Afternoon => AFTERNOON_LINES,
        TimeOfDay::Evening => EVENING_LINES,
        TimeOfDay::LateNight => LATE_LINES,
    }
    .to_vec();
    if ctx.input.keys > 0 {
        pool.push("你敲键盘，我在旁边打拍子");
    }
    let app = ctx.top_app.as_deref().unwrap_or_default();
    if ctx.screen_secs > 0 && !app.is_empty() {
        pool.push("今天陪你最久的是 {app}");
    }
    daily(&pool, day, tod.salt()).replace("{app}", app)
}

/// 报告类型（周报 / 月报 / 年度回响）的称呼。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Period {
    Week,
    Month,
    Year,
}

impl Period {
    pub fn noun(self) -> &'static str {
        match self {
            Period::Week => "这一周",
            Period::Month => "这个月",
            Period::Year => "这一年",
        }
    }
}

/// 报告最后一张卡片上波波的总结。只陈述，不评判多少好坏。
pub fn report_summary_line(
    period: Period,
    total_secs: i64,
    input: &InputCounts,
    top_app: Option<&str>,
    seed_day: Date,
) -> String {
    let noun = period.noun();
    let mut pool = Vec::new();
    if total_secs > 0 {
        let duration = format_duration(total_secs);
        pool.push(format!("咱俩前前后后见了 {duration}"));
        pool.push(format!("我在屏幕这头陪了你 {duration}"));
        if let Some(app) = top_app.filter(|a| !a.is_empty()) {
            pool.push(format!("陪你最久的应用是 {app}"));
        }
    }
    let pages = book_pages(input.keys);
    if pages >= 1.0 {
        pool.push(format!(
            "敲过的键，够写满 {} 页日记",
            format_amount(pages.floor())
        ));
    }
    let laps = track_laps(input.mouse_mm);
    if laps >= 1.0 {
        pool.push(format!(
            "跟着鼠标，咱俩能绕操场走 {} 圈",
            format_amount(laps)
        ));
    }
    if input.clicks() > 0 {
        pool.push(format!(
            "要是每点一下都算个赞，能送你 {} 个",
            format_count(input.clicks())
        ));
    }
    if pool.is_empty() {
        return if input.is_zero() {
            format!("{noun}我们没怎么见面，下次见")
        } else {
            format!("{noun}，咱俩也见过面了")
        };
    }
    let i = stable_index(seed_day, 200 + period as u64, pool.len());
    format!("{noun}，{}", pool.swap_remove(i))
}

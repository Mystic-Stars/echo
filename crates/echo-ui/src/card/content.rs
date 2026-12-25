//! 仪式卡片的内容：解析 `--card` 的参数，用 echo-core 的真实文案函数生成标题、正文和按钮。
//! 独立小窗和通知管理页的预览共用这里。

use echo_core::Db;
use echo_core::achievements;
use echo_core::config::Config;
use echo_core::convert::format_duration;
use echo_core::daytime::{self, TimeZone};
use echo_core::festival;
use echo_core::model::TimeRange;
use echo_core::reminder::card::CardKind;
use echo_core::reminder::copy::Message;
use echo_core::reminder::ritual::{self, MorningCard, WrapUpCard};
use echo_core::stats;
use time::Date;

use crate::BoboPose;

/// `Echo.exe --card <kind> [--day D] [--recap D] [--weekly D] [--achievement ID]`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardArgs {
    pub kind: CardKind,
    pub day: Option<Date>,
    pub recap: Option<Date>,
    pub weekly: Option<Date>,
    pub achievement: Option<String>,
}

impl CardArgs {
    pub fn new(kind: CardKind) -> Self {
        CardArgs {
            kind,
            day: None,
            recap: None,
            weekly: None,
            achievement: None,
        }
    }

    /// `args` 是 `--card` 之后的参数。kind 认不出时返回 `None`；未知选项忽略。
    pub fn parse(args: &[String]) -> Option<Self> {
        let mut out = CardArgs::new(CardKind::parse(args.first()?)?);
        let mut it = args[1..].iter();
        while let Some(flag) = it.next() {
            let Some(v) = it.next() else { break };
            match flag.as_str() {
                "--day" => out.day = daytime::parse_day_key(v),
                "--recap" => out.recap = daytime::parse_day_key(v),
                "--weekly" => out.weekly = daytime::parse_day_key(v),
                // 成就 id 只取字母数字下划线，并且必须在成就表里
                "--achievement" => {
                    out.achievement = achievements::find(v.trim()).map(|d| d.id.to_string());
                }
                _ => {}
            }
        }
        Some(out)
    }
}

/// 卡片上显示的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardContent {
    pub illustration: &'static str,
    pub title: String,
    /// 两三行，用 `\n` 分隔
    pub body: String,
    pub button: String,
    /// 文字按钮（周一的周报入口），空字符串表示没有
    pub link: String,
    /// 文字按钮打开的页面（`echo://open/<page>`）
    pub link_page: String,
    /// 主按钮点击后除了收起，还要打开的页面（欢迎卡片 → 主页）
    pub primary_page: Option<String>,
    /// 点击卡片空白处打开的页面
    pub open_page: String,
}

/// 卡片最多显示几行正文。
const MAX_LINES: usize = 3;

pub fn build(
    args: &CardArgs,
    db: Option<&Db>,
    cfg: &Config,
    now: i64,
    tz: &dyn TimeZone,
) -> CardContent {
    let start = cfg.day_start();
    let today = daytime::logical_day(now, start, tz);
    let mut c = match args.kind {
        CardKind::Morning => morning(args, db, cfg, now, tz),
        CardKind::WrapUp => {
            let card = WrapUpCard {
                day: args.day.unwrap_or(today),
            };
            let msg = db
                .and_then(|d| ritual::wrap_up_message(d.conn(), &card, cfg, tz).ok())
                .unwrap_or_else(|| Message {
                    title: "今日回响".into(),
                    body: "今天辛苦了，早点休息".into(),
                    button: "收工啦",
                    illustration: "bobo-tea",
                });
            from_message(msg, "bobo-tea", "home")
        }
        CardKind::Milestone => {
            let def = args.achievement.as_deref().and_then(achievements::find);
            CardContent {
                illustration: "bobo-celebrate",
                title: def.map_or_else(|| "新的里程碑".into(), |d| d.name.to_string()),
                body: match def {
                    Some(d) => format!("{}\n这一天值得被记住，谢谢你一路带着我", d.description),
                    None => "我们又一起走过了一段路".into(),
                },
                button: "好的".into(),
                link: String::new(),
                link_page: String::new(),
                primary_page: None,
                open_page: "achievements".into(),
            }
        }
        CardKind::Welcome => CardContent {
            illustration: "bobo-wave",
            title: "你好，我是波波".into(),
            body: "从今天起，我会安静地记下你和这台电脑的每一天\n所有数据只存在这台电脑上，按键只计数，不记内容"
                .into(),
            button: "认识一下".into(),
            link: String::new(),
            link_page: String::new(),
            primary_page: Some("home".into()),
            open_page: "home".into(),
        },
    };
    c.body = c
        .body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(MAX_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    c
}

fn from_message(msg: Message, illustration: &'static str, page: &str) -> CardContent {
    CardContent {
        illustration,
        title: msg.title,
        body: msg.body,
        button: msg.button.to_string(),
        link: String::new(),
        link_page: String::new(),
        primary_page: None,
        open_page: page.to_string(),
    }
}

fn morning(
    args: &CardArgs,
    db: Option<&Db>,
    cfg: &Config,
    now: i64,
    tz: &dyn TimeZone,
) -> CardContent {
    let start = cfg.day_start();
    let day = args
        .day
        .unwrap_or_else(|| daytime::logical_day(now, start, tz));
    let days_together = db
        .and_then(|d| stats::days_together(d.conn(), now, start, tz).ok())
        .unwrap_or(1);
    // 周报入口单独做成文字按钮，所以这里不传 weekly_report
    let card = MorningCard {
        day,
        days_together,
        weekly_report: None,
        recap: args.recap,
    };
    let mut msg = db
        .and_then(|d| ritual::morning_message(d.conn(), &card, now, cfg, tz).ok())
        .unwrap_or_else(|| Message {
            title: echo_core::convert::lines::greeting(now, tz).to_string(),
            body: echo_core::convert::lines::days_together_line(days_together),
            button: "开始今天",
            illustration: "bobo-wave",
        });
    // 昨天已经收工（没有补回顾）时，用一句话回顾昨天
    if args.recap.is_none()
        && let Some(line) = db.and_then(|d| yesterday_line(d, day, cfg, tz))
    {
        msg.body = format!("{}\n{line}", msg.body);
    }
    let mut c = from_message(msg, "bobo-wave", "home");
    if args.weekly.is_some() {
        c.link = "上周周报已生成".into();
        c.link_page = "report/weekly".into();
    }
    // 节日当天换上节日插画和文案
    if cfg.rituals.holidays
        && let Some(f) = festival_today(db, day, cfg, tz)
    {
        c.illustration = f.illustration;
        let seed = u64::from(day.ordinal());
        c.body = format!("{}\n{}", f.line(seed), c.body);
    }
    c
}

fn yesterday_line(db: &Db, day: Date, cfg: &Config, tz: &dyn TimeZone) -> Option<String> {
    let y = daytime::prev_day(day);
    let range = TimeRange::from(daytime::day_range(y, cfg.day_start(), tz));
    let secs = stats::screen_secs(db.conn(), range).ok()?;
    (secs >= 60).then(|| format!("昨天我们一起度过了 {}", format_duration(secs)))
}

fn festival_today(
    db: Option<&Db>,
    day: Date,
    cfg: &Config,
    tz: &dyn TimeZone,
) -> Option<festival::Festival> {
    let birthday = cfg
        .rituals
        .birthday
        .as_deref()
        .and_then(festival::parse_birthday);
    let installed = db
        .and_then(|d| d.installed_at().ok().flatten())
        .map(|ts| daytime::local_date(ts, tz));
    festival::festival_for(day, birthday, installed)
}

/// 插画名 → 波波姿势（未知的按待机）。
pub fn pose(illustration: &str) -> BoboPose {
    match illustration {
        "bobo-wave" => BoboPose::Wave,
        "bobo-empty" => BoboPose::Empty,
        "bobo-celebrate" => BoboPose::Celebrate,
        "bobo-glasses" => BoboPose::Glasses,
        "bobo-nap" => BoboPose::Nap,
        "bobo-surprised" => BoboPose::Surprised,
        "bobo-tea" => BoboPose::Tea,
        "bobo-blanket" => BoboPose::Blanket,
        "bobo-newyear" => BoboPose::Newyear,
        "bobo-birthday" => BoboPose::Birthday,
        "bobo-1024" => BoboPose::Coder,
        "bobo-anniversary" => BoboPose::Anniversary,
        _ => BoboPose::Idle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::daytime::SystemTz;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_card_args() {
        let a = CardArgs::parse(&args(&[
            "morning",
            "--day",
            "2026-12-14",
            "--weekly",
            "2026-12-07",
            "--bogus",
            "x",
        ]))
        .unwrap();
        assert_eq!(a.kind, CardKind::Morning);
        assert!(a.day.is_some() && a.weekly.is_some() && a.recap.is_none());
        let m = CardArgs::parse(&args(&["milestone", "--achievement", "hundred_days"])).unwrap();
        assert_eq!(m.achievement.as_deref(), Some("hundred_days"));
        let bad = CardArgs::parse(&args(&["milestone", "--achievement", "../x"])).unwrap();
        assert_eq!(bad.achievement, None);
        assert_eq!(CardArgs::parse(&args(&["nope"])), None);
        assert_eq!(CardArgs::parse(&[]), None);
    }

    #[test]
    fn contents_without_db() {
        let cfg = Config::default();
        for k in CardKind::ALL {
            let mut a = CardArgs::new(k);
            a.weekly = daytime::parse_day_key("2026-12-07");
            let c = build(&a, None, &cfg, 1_765_000_000, &SystemTz);
            assert!(!c.title.is_empty() && !c.button.is_empty(), "{k:?}");
            assert!(c.body.lines().count() <= MAX_LINES);
            assert_ne!(pose(c.illustration), BoboPose::Idle);
        }
        let m = build(&CardArgs::new(CardKind::Morning), None, &cfg, 0, &SystemTz);
        assert_eq!(m.button, "开始今天");
        assert!(m.link.is_empty());
    }

    #[test]
    fn morning_lunar_birthday_respects_leap_month_and_holiday_switch() {
        let mut cfg = Config::default();
        cfg.rituals.birthday = Some("lunar-leap:06-01".into());
        let card = |day: &str, config: &Config| {
            let mut a = CardArgs::new(CardKind::Morning);
            a.day = daytime::parse_day_key(day);
            build(&a, None, config, 1_765_000_000, &SystemTz).illustration
        };
        assert_ne!(card("2025-06-25", &cfg), "bobo-birthday");
        assert_eq!(card("2025-07-25", &cfg), "bobo-birthday");
        assert_eq!(card("2026-07-14", &cfg), "bobo-birthday");
        cfg.rituals.holidays = false;
        assert_ne!(card("2026-07-14", &cfg), "bobo-birthday");
    }

    #[test]
    fn morning_with_db() {
        let db = echo_core::Db::open_in_memory().unwrap();
        let cfg = Config::default();
        let mut a = CardArgs::new(CardKind::Morning);
        a.weekly = daytime::parse_day_key("2026-12-07");
        let c = build(&a, Some(&db), &cfg, 1_765_000_000, &SystemTz);
        assert!(c.body.contains("第"));
        assert_eq!(c.link_page, "report/weekly");
    }
}

//! 节日彩蛋（PRODUCT 2.3）：元旦、春节、用户生日、10 月 24 日程序员节、Echo 周年。
//!
//! 节日当天，主页问候区换成节日插画（`assets/illustrations/<illustration>.png`）和波波的节日文案。
//! 这里只做纯日期判断，不碰数据库和配置：生日来自 `config.rituals.birthday`（用
//! [`parse_birthday`] 解析），安装日期来自 `Db::installed_at`（调用方换成本地日期）。

use time::{Date, Month};

mod lunar;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FestivalKind {
    /// 1 月 1 日
    NewYear,
    /// 春节（农历正月初一）
    SpringFestival,
    /// 用户生日
    Birthday,
    /// 10 月 24 日程序员节
    ProgrammerDay,
    /// Echo 周年（安装日期的第 `years` 个周年）
    Anniversary { years: i32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Festival {
    pub kind: FestivalKind,
    /// 插画名（`assets/illustrations/<名字>.png`）
    pub illustration: &'static str,
    /// 波波的节日文案（2–3 条，口语、简短，每句最多一个语气词）
    pub lines: Vec<String>,
}

impl Festival {
    /// 按种子挑一条文案（同一天用同一个种子，刷新时不跳来跳去）。
    pub fn line(&self, seed: u64) -> &str {
        if self.lines.is_empty() {
            return "";
        }
        &self.lines[(seed % self.lines.len() as u64) as usize]
    }
}

/// 今天是不是节日。同一天撞上多个节日时，按「生日 → 周年 → 元旦 → 春节 → 程序员节」取第一个。
///
/// - `birthday`：按对应历法每年庆祝一次，见 [`Birthday::next_on_or_after`]。
/// - `installed_at`：安装那天的本地日期；满一年及以上的那天才算周年（2 月 29 日同样处理）。
pub fn festival_for(
    date: Date,
    birthday: Option<Birthday>,
    installed_at: Option<Date>,
) -> Option<Festival> {
    if birthday.and_then(|b| b.next_on_or_after(date)) == Some(date) {
        return Some(make(FestivalKind::Birthday));
    }
    if let Some(inst) = installed_at {
        let years = date.year() - inst.year();
        if years >= 1 && same_day_of_year(date, inst.month() as u8, inst.day()) {
            return Some(make(FestivalKind::Anniversary { years }));
        }
    }
    let (m, d) = (date.month() as u8, date.day());
    if (m, d) == (1, 1) {
        return Some(make(FestivalKind::NewYear));
    }
    if lunar::occurrence(date.year(), 1, 1, false) == Some(date) {
        return Some(make(FestivalKind::SpringFestival));
    }
    if (m, d) == (10, 24) {
        return Some(make(FestivalKind::ProgrammerDay));
    }
    None
}

/// `date` 是不是每年的 (月, 日)；2 月 29 日在平年里算 2 月 28 日。
fn same_day_of_year(date: Date, month: u8, day: u8) -> bool {
    let (m, d) = (date.month() as u8, date.day());
    if (month, day) == (2, 29) && !time::util::is_leap_year(date.year()) {
        return (m, d) == (2, 28);
    }
    (m, d) == (month, day)
}

fn make(kind: FestivalKind) -> Festival {
    let (illustration, lines): (&'static str, Vec<String>) = match kind {
        FestivalKind::NewYear => (
            "bobo-newyear",
            strs(&[
                "新年第一天，我们又见面啦",
                "新的一年，也请多多关照～",
                "旧的一年我都记住了，新的一年接着走",
            ]),
        ),
        FestivalKind::SpringFestival => (
            "bobo-newyear",
            strs(&[
                "过年好！今天就别太忙啦",
                "春节快乐，我给你提了盏小灯笼",
                "新春快乐，愿你今年事事顺心",
            ]),
        ),
        FestivalKind::Birthday => (
            "bobo-birthday",
            strs(&[
                "生日快乐！今天你最重要",
                "我偷偷记着今天呢，生日快乐～",
                "许个愿吧，我替你保密",
            ]),
        ),
        FestivalKind::ProgrammerDay => (
            "bobo-1024",
            strs(&[
                "1024 快乐！今天的每一下敲击都算数",
                "程序员节快乐，愿代码一次跑通～",
                "今天是 1024，祝你零 bug",
            ]),
        ),
        FestivalKind::Anniversary { years } => (
            "bobo-anniversary",
            vec![
                format!("我们认识整整 {years} 年啦"),
                format!("{years} 周年快乐，谢谢你一直带着我"),
                "又是一年，你的每一天我都记着呢".to_string(),
            ],
        ),
    };
    Festival {
        kind,
        illustration,
        lines,
    }
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Calendar {
    #[default]
    Solar,
    Lunar,
    LunarLeap,
}

impl Calendar {
    /// 生日不含出生年份。农历所有月份都允许选三十，实际庆祝时再按当年大小月处理。
    pub fn max_day(self, month: u8) -> u8 {
        match self {
            Self::Solar => {
                Month::try_from(month).map_or(31, |m| time::util::days_in_month(m, 2024))
            }
            Self::Lunar | Self::LunarLeap => 30,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Birthday {
    pub calendar: Calendar,
    pub month: u8,
    pub day: u8,
}

impl Birthday {
    /// 包含今天的下一次生日。公历 2 月 29 日在平年提前到 28 日。
    /// 农历年可能跨到次年公历一、二月，须从上一农历年找起。
    pub fn next_on_or_after(self, today: Date) -> Option<Date> {
        let year = today.year();
        if self.calendar == Calendar::Solar {
            let month = Month::try_from(self.month).ok()?;
            return [year, year + 1].into_iter().find_map(|y| {
                let day = self.day.min(time::util::days_in_month(month, y));
                Date::from_calendar_date(y, month, day)
                    .ok()
                    .filter(|d| *d >= today)
            });
        }
        (year - 1..=year + 1).find_map(|y| {
            lunar::occurrence(
                y,
                self.month,
                self.day,
                self.calendar == Calendar::LunarLeap,
            )
            .filter(|d| *d >= today)
        })
    }

    pub fn to_config(self) -> String {
        let prefix = match self.calendar {
            Calendar::Solar => "",
            Calendar::Lunar => "lunar:",
            Calendar::LunarLeap => "lunar-leap:",
        };
        format!("{prefix}{:02}-{:02}", self.month, self.day)
    }
}

/// 旧版公历仍为 MM-DD（也接受 M-D）。农历前缀可让旧版本安全忽略陌生日期。
pub fn parse_birthday(s: &str) -> Option<Birthday> {
    let (calendar, date) = match s.trim().split_once(':') {
        None => (Calendar::Solar, s),
        Some(("lunar", date)) => (Calendar::Lunar, date),
        Some(("lunar-leap", date)) => (Calendar::LunarLeap, date),
        _ => return None,
    };
    let (m, d) = date.split_once('-')?;
    let (month, day) = (m.trim().parse().ok()?, d.trim().parse().ok()?);
    ((1..=12).contains(&month) && (1..=calendar.max_day(month)).contains(&day)).then_some(
        Birthday {
            calendar,
            month,
            day,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::date;

    fn kind(d: Date, bd: Option<(u8, u8)>, inst: Option<Date>) -> Option<FestivalKind> {
        festival_for(
            d,
            bd.map(|(month, day)| Birthday {
                calendar: Calendar::Solar,
                month,
                day,
            }),
            inst,
        )
        .map(|f| f.kind)
    }

    #[test]
    fn fixed_dates() {
        assert_eq!(
            kind(date!(2027 - 01 - 01), None, None),
            Some(FestivalKind::NewYear)
        );
        assert_eq!(
            kind(date!(2026 - 10 - 24), None, None),
            Some(FestivalKind::ProgrammerDay)
        );
        assert_eq!(kind(date!(2026 - 12 - 12), None, None), None);
        assert_eq!(kind(date!(2026 - 01 - 02), None, None), None);
    }

    #[test]
    fn spring_festival_table() {
        const SPRING_FESTIVAL: [(i32, u8, u8); 11] = [
            (2025, 1, 29),
            (2026, 2, 17),
            (2027, 2, 6),
            (2028, 1, 26),
            (2029, 2, 13),
            (2030, 2, 3),
            (2031, 1, 23),
            (2032, 2, 11),
            (2033, 1, 31),
            (2034, 2, 19),
            (2035, 2, 8),
        ];

        for (y, m, d) in SPRING_FESTIVAL {
            let dt = Date::from_calendar_date(y, Month::try_from(m).unwrap(), d).unwrap();
            assert_eq!(
                kind(dt, None, None),
                Some(FestivalKind::SpringFestival),
                "{dt}"
            );
        }
        assert_eq!(
            kind(date!(2026 - 02 - 17), None, None),
            Some(FestivalKind::SpringFestival)
        );
        assert_eq!(kind(date!(2026 - 02 - 18), None, None), None);
        assert_eq!(
            kind(date!(2036 - 01 - 28), None, None),
            Some(FestivalKind::SpringFestival)
        );
    }

    #[test]
    fn birthday_and_leap_day() {
        assert_eq!(
            kind(date!(2026 - 05 - 20), Some((5, 20)), None),
            Some(FestivalKind::Birthday)
        );
        assert_eq!(kind(date!(2026 - 05 - 21), Some((5, 20)), None), None);
        // 2 月 29 日的生日：平年 2 月 28 日过，闰年还是 2 月 29 日
        assert_eq!(
            kind(date!(2027 - 02 - 28), Some((2, 29)), None),
            Some(FestivalKind::Birthday)
        );
        assert_eq!(kind(date!(2028 - 02 - 28), Some((2, 29)), None), None);
        assert_eq!(
            kind(date!(2028 - 02 - 29), Some((2, 29)), None),
            Some(FestivalKind::Birthday)
        );
    }

    #[test]
    fn anniversary() {
        let inst = Some(date!(2025 - 12 - 12));
        assert_eq!(
            kind(date!(2025 - 12 - 12), None, inst),
            None,
            "安装当天不算"
        );
        assert_eq!(
            kind(date!(2026 - 12 - 12), None, inst),
            Some(FestivalKind::Anniversary { years: 1 })
        );
        let f = festival_for(date!(2028 - 12 - 12), None, inst).unwrap();
        assert_eq!(f.kind, FestivalKind::Anniversary { years: 3 });
        assert!(f.lines.iter().any(|l| l.contains('3')));
        assert_eq!(f.illustration, "bobo-anniversary");
    }

    #[test]
    fn priority_birthday_first() {
        // 生日撞上元旦：生日优先；周年撞上程序员节：周年优先
        assert_eq!(
            kind(date!(2027 - 01 - 01), Some((1, 1)), None),
            Some(FestivalKind::Birthday)
        );
        assert_eq!(
            kind(date!(2027 - 10 - 24), None, Some(date!(2026 - 10 - 24))),
            Some(FestivalKind::Anniversary { years: 1 })
        );
    }

    #[test]
    fn lines_are_short_and_varied() {
        let all = [
            date!(2027 - 01 - 01),
            date!(2027 - 02 - 06),
            date!(2027 - 10 - 24),
        ];
        for d in all {
            let f = festival_for(d, None, None).unwrap();
            assert!((2..=3).contains(&f.lines.len()));
            for l in &f.lines {
                assert!(l.chars().count() <= 20, "{l}");
                // 每句最多一个语气词
                let particles = l.matches('啦').count() + l.matches('～').count();
                assert!(particles <= 1, "{l}");
            }
            assert_ne!(f.line(0), f.line(1));
        }
    }

    #[test]
    fn birthday_parse_format() {
        for (raw, canonical) in [
            (" 2-29 ", "02-29"),
            ("05-20", "05-20"),
            ("12-31", "12-31"),
            ("lunar:2-30", "lunar:02-30"),
            ("lunar-leap:06-01", "lunar-leap:06-01"),
        ] {
            assert_eq!(parse_birthday(raw).unwrap().to_config(), canonical);
        }
        for raw in [
            "02-30",
            "13-01",
            "00-10",
            "abc",
            "lunar:13-01",
            "lunar:01-31",
            "lunar-leap:06-00",
            "unknown:05-20",
        ] {
            assert_eq!(parse_birthday(raw), None);
        }
    }

    #[test]
    fn lunar_birthday_priority_and_preview() {
        let b = parse_birthday("lunar:01-01").unwrap();
        let today = date!(2026 - 02 - 17);
        assert_eq!(b.next_on_or_after(today), Some(today));
        assert_eq!(
            festival_for(today, Some(b), None).unwrap().kind,
            FestivalKind::Birthday
        );
        assert_eq!(
            b.next_on_or_after(date!(2026 - 02 - 18)),
            Some(date!(2027 - 02 - 06))
        );
        let eve = parse_birthday("lunar:12-30").unwrap();
        assert_eq!(
            eve.next_on_or_after(date!(2024 - 01 - 01)),
            Some(date!(2024 - 02 - 09))
        );
        assert_eq!(
            eve.next_on_or_after(date!(2024 - 02 - 10)),
            Some(date!(2025 - 01 - 28))
        );
        assert_eq!(
            eve.next_on_or_after(date!(2026 - 01 - 01)),
            Some(date!(2026 - 02 - 16))
        );
    }
}

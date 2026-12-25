//! 通知管理页的纯逻辑：下拉选项、右栏预览文案（取 echo-core 的真实文案函数）、相对时间。

use echo_core::Db;
use echo_core::config::{ClockTime, Config};
use echo_core::daytime::{self, TimeZone};
use echo_core::reminder::ReminderKind;
use echo_core::reminder::card::CardKind;
use echo_core::reminder::copy::reminder_message;

use crate::card::content::{self, CardArgs};

pub const SEDENTARY_MINUTES: [u32; 8] = [30, 40, 45, 50, 60, 75, 90, 120];
pub const LIMIT_MINUTES: [u32; 9] = [15, 30, 45, 60, 90, 120, 180, 240, 360];
pub const DEFER_MINUTES: [u32; 5] = [10, 15, 30, 60, 120];

/// 深夜提醒可选时刻：22:00–2:00 每半小时。
pub fn late_times() -> Vec<ClockTime> {
    (0..9)
        .map(|i| {
            let m = (22 * 60 + i * 30) % (24 * 60);
            ClockTime::new((m / 60) as u8, (m % 60) as u8)
        })
        .collect()
}

/// 收工时间：16:00–22:00 每半小时。
pub fn wrapup_times() -> Vec<ClockTime> {
    (32..=44)
        .map(|i| ClockTime::new((i / 2) as u8, if i % 2 == 0 { 0 } else { 30 }))
        .collect()
}

/// 安静时段：整点。
pub fn quiet_times() -> Vec<ClockTime> {
    (0..24).map(|h| ClockTime::new(h, 0)).collect()
}

/// 把当前值并进选项（配置里可能是别的值），按 `key` 排序去重；返回选项和当前值的序号。
pub fn with_current<T: Copy + PartialEq, K: Ord>(
    base: &[T],
    current: T,
    key: impl Fn(&T) -> K,
) -> (Vec<T>, i32) {
    let mut v = base.to_vec();
    if !v.contains(&current) {
        v.push(current);
        v.sort_by_key(|x| key(x));
    }
    let i = v.iter().position(|x| *x == current).unwrap_or(0) as i32;
    (v, i)
}

/// 深夜时刻的排序：22:00 在 0:30 之前。
pub fn night_order(t: &ClockTime) -> u32 {
    (t.minutes_of_day() + 12 * 60) % (24 * 60)
}

pub fn clock(t: ClockTime) -> String {
    format!("{}:{:02}", t.hour, t.minute)
}

pub fn minutes_label(m: u32) -> String {
    match (m / 60, m % 60) {
        (0, m) => format!("{m} 分钟"),
        (h, 0) => format!("{h} 小时"),
        (h, m) => format!("{h} 小时 {m} 分"),
    }
}

/// 右栏预览。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    pub card: bool,
    pub illustration: &'static str,
    pub title: String,
    pub body: String,
    pub buttons: Vec<String>,
    pub button: String,
    pub link: String,
    pub badge: String,
    pub note: String,
}

fn toast(kind: &ReminderKind, day: time::Date, snooze: bool) -> Preview {
    let m = reminder_message(kind, day);
    let first = if snooze {
        "稍后提醒"
    } else {
        "看看今天"
    };
    Preview {
        card: false,
        illustration: m.illustration,
        title: m.title,
        body: m.body,
        buttons: vec![first.into(), m.button.into()],
        ..Preview::default()
    }
}

fn card(args: &CardArgs, db: Option<&Db>, cfg: &Config, now: i64, tz: &dyn TimeZone) -> Preview {
    let c = content::build(args, db, cfg, now, tz);
    Preview {
        card: true,
        illustration: c.illustration,
        title: c.title,
        body: c.body,
        button: c.button,
        link: c.link,
        ..Preview::default()
    }
}

/// 某一项的预览。`key` 与 `NotificationsData` 的约定一致。
pub fn preview(key: &str, cfg: &Config, db: Option<&Db>, now: i64, tz: &dyn TimeZone) -> Preview {
    let day = daytime::logical_day(now, cfg.day_start(), tz);
    let r = &cfg.reminders;
    let rit = &cfg.rituals;
    let d = &cfg.dnd;
    let sedentary = ReminderKind::Sedentary {
        minutes: r.sedentary.minutes,
    };
    let (mut p, on, note) = match key {
        "eye" => (
            toast(&ReminderKind::EyeCare, day, true),
            r.eye.enabled,
            format!("每 {} 分钟提醒一次", r.eye.interval_minutes),
        ),
        "late" => (
            toast(
                &ReminderKind::LateNight {
                    after: clock(r.late_night.after),
                },
                day,
                true,
            ),
            r.late_night.enabled,
            format!(
                "过了 {} 仍在使用时提醒，一晚一次",
                clock(r.late_night.after)
            ),
        ),
        "limits" => {
            let l = r.app_limits.first();
            let limit = l.map_or(60, |l| l.minutes_per_day.max(1));
            let kind = ReminderKind::AppLimit {
                exe_name: l.map_or_else(|| "Chrome.exe".into(), |l| l.exe_name.clone()),
                limit_minutes: limit,
                used_minutes: limit * 4 / 5,
                percent: 80,
            };
            let note = if l.is_some() {
                "用到额度的 80% 和 100% 时各提醒一次"
            } else {
                "示例：还没有设置额度。用到 80% 和 100% 时各提醒一次"
            };
            (toast(&kind, day, false), true, note.to_string())
        }
        "morning" | "recap" => (
            card(&CardArgs::new(CardKind::Morning), db, cfg, now, tz),
            rit.morning,
            "每天第一次开机或解锁时出现在屏幕右下角，8 秒后自动收起".into(),
        ),
        "weekly" => {
            let mut a = CardArgs::new(CardKind::Morning);
            a.weekly = Some(daytime::week_monday(day) - time::Duration::days(7));
            (
                card(&a, db, cfg, now, tz),
                rit.morning && rit.weekly_report,
                "周一的早安卡片里多一个周报入口".into(),
            )
        }
        "wrapup" => {
            let mut a = CardArgs::new(CardKind::WrapUp);
            a.day = Some(day);
            (
                card(&a, db, cfg, now, tz),
                rit.wrap_up,
                format!(
                    "过了 {} 第一次锁屏时出现，回顾今天",
                    clock(rit.wrap_up_after)
                ),
            )
        }
        "achievement" => (
            Preview {
                card: false,
                illustration: "bobo-celebrate",
                title: "解锁成就：滚滚长江".into(),
                body: "滚轮累计滚动 10 万格".into(),
                buttons: vec!["去看看".into()],
                ..Preview::default()
            },
            rit.achievements,
            "攒到目标时发一条通知，下次打开界面时播放波波庆祝动画".into(),
        ),
        "milestone" => {
            let mut a = CardArgs::new(CardKind::Milestone);
            a.achievement = Some("hundred_days".into());
            (
                card(&a, db, cfg, now, tz),
                rit.milestones && rit.achievements,
                "相处 100 天、365 天，累计按键 100 万次……这些日子会用卡片庆祝".into(),
            )
        }
        "fullscreen" | "defer" => {
            let mut p = toast(&sedentary, day, true);
            p.badge = "推迟中".into();
            let note = format!(
                "全屏或演示时，到点的提醒先等一等；最多等 {}，过期就不再弹",
                minutes_label(d.max_defer_minutes)
            );
            (p, d.when_fullscreen, note)
        }
        "focus" => {
            let mut p = toast(&sedentary, day, true);
            p.badge = "只进通知中心".into();
            (
                p,
                d.follow_focus_assist,
                "Windows 开着专注或勿扰时，提醒不弹横幅，直接进入通知中心".into(),
            )
        }
        "quiet" | "quiet-start" | "quiet-end" => {
            let mut p = toast(&sedentary, day, true);
            p.badge = "安静时段".into();
            let note = format!(
                "{} – {} 之间不弹提醒",
                clock(d.quiet_start),
                clock(d.quiet_end)
            );
            (p, d.quiet_hours, note)
        }
        _ => (
            toast(&sedentary, day, true),
            r.sedentary.enabled,
            format!(
                "连续活跃 {}、中间没有离开 {} 以上时提醒",
                minutes_label(r.sedentary.minutes),
                minutes_label(r.sedentary.break_minutes)
            ),
        ),
    };
    if on {
        p.note = note;
    } else {
        p.badge = "已关闭".into();
        p.note = format!("这项现在是关闭的。打开后：{note}");
    }
    p
}

/// 「10 分钟前」「今天 9:05」「昨天 22:40」「12月3日 22:40」「2025年12月3日」。
pub fn relative_time(ts: i64, now: i64, tz: &dyn TimeZone) -> String {
    let d = now - ts;
    if (0..60).contains(&d) {
        return "刚刚".into();
    }
    if (60..3600).contains(&d) {
        return format!("{} 分钟前", d / 60);
    }
    let (date, today) = (daytime::local_date(ts, tz), daytime::local_date(now, tz));
    let secs = daytime::local_secs_of_day(ts, tz);
    let hm = format!("{}:{:02}", secs / 3600, secs % 3600 / 60);
    if date == today {
        format!("今天 {hm}")
    } else if date == daytime::prev_day(today) {
        format!("昨天 {hm}")
    } else if date.year() == today.year() {
        format!("{}月{}日 {hm}", date.month() as u8, date.day())
    } else {
        format!("{}年{}月{}日", date.year(), date.month() as u8, date.day())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::daytime::SystemTz;

    struct Utc;
    impl TimeZone for Utc {
        fn offset_at(&self, _ts: i64) -> i32 {
            0
        }
    }

    #[test]
    fn options_include_current() {
        let (v, i) = with_current(&SEDENTARY_MINUTES, 55, |m| *m);
        assert_eq!(v[i as usize], 55);
        assert!(v.windows(2).all(|w| w[0] < w[1]));
        let (v, i) = with_current(&late_times(), ClockTime::new(0, 30), night_order);
        assert_eq!(i, 5);
        assert_eq!(v.len(), 9);
        let (v, _) = with_current(&late_times(), ClockTime::new(21, 0), night_order);
        assert_eq!(v[0], ClockTime::new(21, 0));
        assert_eq!(wrapup_times().len(), 13);
        assert_eq!(minutes_label(90), "1 小时 30 分");
    }

    #[test]
    fn relative_times() {
        let now = 1_765_540_800; // 2025-12-12 12:00 UTC
        assert_eq!(relative_time(now - 10, now, &Utc), "刚刚");
        assert_eq!(relative_time(now - 600, now, &Utc), "10 分钟前");
        assert_eq!(relative_time(now - 3 * 3600, now, &Utc), "今天 9:00");
        assert_eq!(
            relative_time(now - 13 * 3600 - 20 * 60, now, &Utc),
            "昨天 22:40"
        );
        assert_eq!(relative_time(now - 9 * 86_400, now, &Utc), "12月3日 12:00");
        assert_eq!(
            relative_time(now - 400 * 86_400, now, &Utc),
            "2024年11月7日"
        );
    }

    #[test]
    fn every_key_has_a_preview() {
        let cfg = Config::default();
        for k in [
            "sedentary",
            "eye",
            "late",
            "limits",
            "morning",
            "recap",
            "weekly",
            "wrapup",
            "achievement",
            "milestone",
            "fullscreen",
            "defer",
            "focus",
            "quiet",
        ] {
            let p = preview(k, &cfg, None, 1_765_540_800, &SystemTz);
            assert!(!p.title.is_empty() && !p.note.is_empty(), "{k}");
            assert_eq!(p.card, !p.button.is_empty(), "{k}");
        }
        // 护眼默认关闭
        assert_eq!(preview("eye", &cfg, None, 0, &SystemTz).badge, "已关闭");
        assert!(!preview("weekly", &cfg, None, 0, &SystemTz).link.is_empty());
    }

    #[test]
    fn milestone_preview_follows_achievements_switch() {
        let now = 1_765_540_800;
        let mut cfg = Config::default();
        assert!(
            preview("milestone", &cfg, None, now, &SystemTz)
                .badge
                .is_empty()
        );
        cfg.rituals.milestones = true;
        cfg.rituals.achievements = false;
        assert_eq!(
            preview("milestone", &cfg, None, now, &SystemTz).badge,
            "已关闭"
        );
        assert_eq!(
            preview("achievement", &cfg, None, now, &SystemTz).badge,
            "已关闭"
        );
    }
}

use super::lines::*;
use super::*;
use crate::daytime::FixedOffset;
use crate::model::InputCounts;
use time::macros::date;

const PARTICLES: &[char] = &['啦', '～', '呀', '吧', '哦', '呢'];

fn particle_count(s: &str) -> usize {
    s.chars().filter(|c| PARTICLES.contains(c)).count()
}

#[test]
fn conversions_match_documented_assumptions() {
    // 750 键 = 300 字 = 1 页
    assert!((book_pages(750) - 1.0).abs() < 1e-9);
    assert!((track_laps(400_000) - 1.0).abs() < 1e-9);
    assert!((palace_walks(1_200_000) - 2.0).abs() < 1e-9);
    // 3000 / 26.5 ≈ 113.2 格一层楼
    assert!((scroll_floors(1132) - 10.0).abs() < 0.01);
    assert_eq!(likes(42), 42.0);
    assert!((movies(3 * 7200) - 3.0).abs() < 1e-9);
    assert_eq!(book_pages(-5), 0.0);
}

#[test]
fn formatting() {
    assert_eq!(format_amount(0.0), "0");
    assert_eq!(format_amount(1.34), "1.3");
    assert_eq!(format_amount(3.0), "3");
    assert_eq!(format_amount(123.6), "124");
    assert_eq!(format_amount(25_000.0), "2.5 万");
    assert_eq!(format_amount(f64::NAN), "0");
    assert_eq!(format_count(1234567), "123.5 万");
    assert_eq!(format_count(12345), "12,345");
    assert_eq!(format_count(999), "999");
    assert_eq!(format_count(-1000), "-1,000");
    assert_eq!(format_duration(30), "不到 1 分钟");
    assert_eq!(format_duration(45 * 60), "45 分钟");
    assert_eq!(format_duration(3 * 3600), "3 小时");
    assert_eq!(format_duration(3 * 3600 + 12 * 60 + 5), "3 小时 12 分");
    assert_eq!(format_distance(820_400), "820 m");
    assert_eq!(format_distance(1_300_000), "1.3 km");
    assert_eq!(format_distance(2_000_000), "2 km");
}

#[test]
fn hints_rotate_without_repeating_or_changing_on_refresh() {
    let d = date!(2026 - 12 - 28);
    for (pick, value, variants) in [
        (
            pick_keys as fn(i64, Date) -> String,
            1771,
            KEYS_TEMPLATES.len(),
        ),
        (pick_mouse, 1_300_000, MOUSE_TEMPLATES.len()),
        (pick_clicks, 899, CLICK_TEMPLATES.len()),
        (pick_scroll, 2000, SCROLL_TEMPLATES.len()),
        (pick_screen, 9 * 3600, 6),
    ] {
        let mut seen = std::collections::HashSet::new();
        for i in 0..variants {
            let day = d + time::Duration::days(i as i64);
            let line = pick(value, day);
            assert_eq!(line, pick(value, day));
            assert!(seen.insert(line.clone()), "提前重复：{line}");
            assert!(!line.contains("今天") && !line.contains('{'), "{line}");
            assert!(line.chars().any(|c| c.is_ascii_digit()), "{line}");
            assert!(particle_count(&line) <= 1, "{line}");
        }
        assert_eq!(
            pick(value, d),
            pick(value, d + time::Duration::days(variants as i64))
        );
    }
}

#[test]
fn hints_match_their_units_and_handle_small_values() {
    let d = date!(2026 - 12 - 11);
    for i in 0..30 {
        let day = d + time::Duration::days(i);
        for pick in [pick_keys, pick_mouse, pick_scroll, pick_clicks, pick_screen] {
            let idle = pick(0, day);
            assert!(!idle.is_empty());
            assert_eq!(pick(-1, day), idle);
            assert_ne!(pick(1, day), idle);
        }
        for line in [
            pick_keys(1, day),
            pick_keys(5, day),
            pick_keys(349, day),
            pick_mouse(1, day),
            pick_mouse(1000, day),
            pick_mouse(297_000, day),
            pick_clicks(1, day),
            pick_scroll(1, day),
            pick_screen(1, day),
        ] {
            assert!(!line.is_empty() && !line.contains('{'), "{line}");
            assert!(!line.contains(" 0 ") && !line.contains(" 0."), "{line}");
            assert!(!line.contains("今天"), "昨日回顾也会用到：{line}");
        }
        assert!(pick_scroll(113, day).contains("厘米"));
        assert!(pick_scroll(114, day).contains("层楼"));
        assert!(pick_scroll(2000, day).contains("层楼"));
        assert!(pick_clicks(321, day).contains("321"));
        assert!(pick_clicks(12345, day).contains("12,345"));
        assert!(pick_screen(240, day).contains("1 "));
    }
}

#[test]
fn recap_gives_the_conversion_context_without_assuming_today() {
    let d = date!(2026 - 12 - 11);
    assert_eq!(pick_fun(&InputCounts::default(), 0, d), None);
    let c = InputCounts {
        keys: 5000,
        ..Default::default()
    };
    assert_eq!(
        pick_fun(&c, 0, d),
        Some(format!("按键 · {}", pick_keys(c.keys, d)))
    );
}

#[test]
fn greeting_by_hour() {
    let tz = FixedOffset(8 * 3600);
    let base = time::macros::datetime!(2026-12-11 00:00 +8).unix_timestamp();
    let at = |h: i64| base + h * 3600;
    assert_eq!(greeting(at(7), &tz), "早上好");
    assert_eq!(greeting(at(12), &tz), "中午好");
    assert_eq!(greeting(at(15), &tz), "下午好");
    assert_eq!(greeting(at(20), &tz), "晚上好");
    assert_eq!(greeting(at(23), &tz), "夜深了");
    assert_eq!(greeting(at(2), &tz), "夜深了");
    assert_eq!(TimeOfDay::from_hour(5), TimeOfDay::Morning);
    assert_eq!(TimeOfDay::LateNight.bobo_illustration(), "bobo-blanket");
}

#[test]
fn daily_line_follows_tone_rules() {
    let base = DailyContext {
        day: Some(date!(2026 - 12 - 11)),
        screen_secs: 5 * 3600,
        input: InputCounts {
            keys: 20_000,
            lclick: 900,
            scroll: 3000,
            mouse_mm: 800_000,
            ..Default::default()
        },
        top_app: Some("Visual Studio Code".into()),
        days_together: 42,
    };
    let tods = [
        TimeOfDay::Morning,
        TimeOfDay::Noon,
        TimeOfDay::Afternoon,
        TimeOfDay::Evening,
        TimeOfDay::LateNight,
    ];
    for i in 0..40 {
        for tod in tods {
            let mut ctx = base.clone();
            let day = date!(2026 - 12 - 11) + time::Duration::days(i);
            ctx.day = Some(day);
            let line = bobo_daily_line(&ctx, tod);
            assert!(!line.is_empty() && !line.contains('{'));
            assert_ne!(line, pick_keys(ctx.input.keys, day));
            assert_ne!(line, pick_clicks(ctx.input.clicks(), day));
            assert_ne!(line, pick_mouse(ctx.input.mouse_mm, day));
            assert!(particle_count(&line) <= 1, "语气词太多：{line}");
            assert!(
                !line.contains('！') && !line.contains("太"),
                "不评判：{line}"
            );
            // 同一天同一时段稳定
            assert_eq!(line, bobo_daily_line(&ctx, tod));
            ctx.screen_secs = 0;
            ctx.input = InputCounts::default();
            let quiet = bobo_daily_line(&ctx, tod);
            assert!(particle_count(&quiet) <= 1 && !quiet.contains("Visual Studio Code"));
            ctx.day = day.next_day();
            assert_ne!(quiet, bobo_daily_line(&ctx, tod));
        }
    }
    let mut ctx = base;
    ctx.days_together = 200;
    assert_eq!(
        bobo_daily_line(&ctx, TimeOfDay::Afternoon),
        "我们认识 200 天啦"
    );
    assert_eq!(days_together_line(1), "今天是我们认识的第一天");
    assert_eq!(days_together_line(42), "今天是我们相处的第 42 天");
}

#[test]
fn report_summary_lines() {
    let d = date!(2026 - 12 - 07);
    let input = InputCounts {
        keys: 100_000,
        mouse_mm: 5_000_000,
        ..Default::default()
    };
    for i in 0..20 {
        let day = d + time::Duration::days(i);
        let s = report_summary_line(Period::Week, 30 * 3600, &input, Some("Code"), day);
        assert!(s.starts_with("这一周"), "{s}");
        assert!(particle_count(&s) <= 1);
    }
    let s = report_summary_line(Period::Year, 0, &InputCounts::default(), None, d);
    assert!(s.contains("没怎么见面"));
}

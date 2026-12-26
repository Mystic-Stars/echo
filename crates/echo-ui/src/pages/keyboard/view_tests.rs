use echo_core::config::KeyboardLayout;
use echo_core::daytime::FixedOffset;
use echo_core::ipc::LiveDelta;
use echo_core::model::{InputCounts, InputMinute, KeyHourCount, ShortcutCount, TimeRange};
use echo_core::stats::keyboard::to_heat;
use echo_core::stats::{KeyboardSummary, MouseSummary};
use time::macros::date;

use super::data::{merge_delta, period_days};
use super::layout::spec;
use super::view::{Period, build, percent, range_label};

fn summary(keys: &[(u16, i64)]) -> KeyboardSummary {
    let mut hourly = [0; 24];
    hourly[9] = 40;
    hourly[21] = 100;
    KeyboardSummary {
        imported: Default::default(),
        range: TimeRange {
            start: 0,
            end: 86_400,
        },
        total_keys: keys.iter().map(|k| k.1).sum(),
        keys: to_heat(keys),
        shortcuts: vec![("Ctrl+C".into(), 10), ("Ctrl+Shift+T".into(), 5)],
        hourly,
        mouse: MouseSummary {
            lclick: 1200,
            rclick: 30,
            mclick: 2,
            scroll: 400,
            mouse_mm: 1_530_000,
        },
    }
}

fn key<'a>(
    v: &'a super::view::KeyboardView,
    layout: KeyboardLayout,
    name: &str,
) -> &'a super::view::KeyView {
    let i = spec(layout)
        .keys
        .iter()
        .position(|k| k.name == name)
        .unwrap();
    &v.keys[i]
}

#[test]
fn generic_and_sided_modifiers_both_map() {
    let today = date!(2026 - 12 - 12);
    // 通用 VK_SHIFT 和 VK_LSHIFT 都算左 Shift；VK_RCONTROL 算右 Ctrl
    let s = summary(&[(0x20, 100), (0x10, 30), (0xA0, 20), (0xA3, 5)]);
    let v = build(
        Period::Today,
        KeyboardLayout::Full104,
        today,
        today,
        today,
        &s,
    );
    assert_eq!(v.keys.len(), spec(KeyboardLayout::Full104).keys.len());
    let lshift = key(&v, KeyboardLayout::Full104, "左 Shift");
    assert_eq!(lshift.tip, "左 Shift · 50 次 · 32.3%");
    assert_eq!(lshift.level, 2);
    assert_eq!(key(&v, KeyboardLayout::Full104, "空格").level, 4);
    assert_eq!(key(&v, KeyboardLayout::Full104, "右 Ctrl").level, 1);
    assert_eq!(key(&v, KeyboardLayout::Full104, "右 Shift").level, 0);
    assert_eq!(v.top_key, "最常按 空格 · 64.5%");
    assert!(v.unmapped_note.is_empty());
    assert!(v.has_data);
}

#[test]
fn compact_layout_merges_esc_grave_and_reports_unmapped_keys() {
    let today = date!(2026 - 12 - 12);
    // A(0x41)=100, Esc(0x1B)=10, `(0xC0)=15, F5(0x74)=20, 小键盘0(0x60)=5
    let s = summary(&[(0x41, 100), (0x1B, 10), (0xC0, 15), (0x74, 20), (0x60, 5)]);
    let v = build(
        Period::Today,
        KeyboardLayout::Compact60,
        today,
        today,
        today,
        &s,
    );
    assert_eq!(v.total_keys, 150);
    assert_eq!(v.board_width, 15.0);
    assert_eq!(v.board_height, 5.0);
    assert!(!v.collapsible_numpad);
    let esc = key(&v, KeyboardLayout::Compact60, "Esc / `");
    assert_eq!(esc.tip, "Esc / ` · 25 次 · 16.7%");
    assert_eq!(v.unmapped_note, "另有 25 次未在当前配列显示的按键");
}

#[test]
fn shortcut_ranking_keeps_all_rows_and_long_names() {
    let today = date!(2026 - 12 - 12);
    let mut s = summary(&[]);
    s.shortcuts = (1..=9).map(|i| (format!("Ctrl+{i}"), 10 - i)).collect();
    s.shortcuts.push(("Win+Ctrl+Shift+Right".into(), 1));
    let v = build(
        Period::Today,
        KeyboardLayout::Full104,
        today,
        today,
        today,
        &s,
    );
    assert_eq!(v.shortcuts.len(), 10);
    assert_eq!(v.shortcuts[9].keys, ["Win+Ctrl+Shift+Right"]);
}

#[test]
fn shortcuts_hours_and_mouse() {
    let today = date!(2026 - 12 - 12);
    let v = build(
        Period::Week,
        KeyboardLayout::Full104,
        today,
        date!(2026 - 12 - 07),
        date!(2026 - 12 - 13),
        &summary(&[(0x41, 3)]),
    );
    assert_eq!(v.shortcuts[0].keys, vec!["Ctrl", "C"]);
    assert_eq!(v.shortcuts[1].keys, vec!["Ctrl", "Shift", "T"]);
    assert!((v.shortcuts[1].value - 0.5).abs() < 1e-6);
    assert_eq!(v.hours.len(), 24);
    assert!((v.hours[21].value - 1.0).abs() < 1e-6);
    assert_eq!(v.hours[9].tip, "9:00–10:00 · 40 次");
    assert_eq!(v.peak_hour, "最忙 21:00–22:00");
    assert_eq!(v.mouse.clicks, 1232);
    assert_eq!(
        (v.mouse.distance_decimals, v.mouse.distance_unit),
        (1, "km")
    );
    assert!(!v.mouse.distance_line.contains("今天"));
    assert!(!v.keys_line.contains("今天"));
    assert_eq!(v.range_label, "本周 · 12月7日 – 12月13日");
}

#[test]
fn empty_period_has_no_data() {
    let today = date!(2026 - 12 - 12);
    let mut s = summary(&[]);
    s.shortcuts.clear();
    s.hourly = [0; 24];
    s.mouse = MouseSummary::default();
    let v = build(
        Period::Month,
        KeyboardLayout::Full104,
        today,
        date!(2026 - 12 - 01),
        date!(2026 - 12 - 31),
        &s,
    );
    assert!(!v.has_data);
    assert!(v.top_key.is_empty() && v.peak_hour.is_empty() && v.shortcuts.is_empty());
    assert!(v.keys.iter().all(|k| k.level == 0));
    assert_eq!(
        range_label(Period::Month, date!(2026 - 12 - 01), date!(2026 - 12 - 31)),
        "2026 年 12 月"
    );
}

#[test]
fn percent_format() {
    assert_eq!(percent(0.0), "0%");
    assert_eq!(percent(0.0004), "<0.1%");
    assert_eq!(percent(0.032), "3.2%");
    assert_eq!(percent(0.5), "50%");
}

#[test]
fn period_bounds() {
    let d = date!(2026 - 12 - 12); // 周六
    assert_eq!(period_days(Period::Today, d), (d, d));
    assert_eq!(
        period_days(Period::Week, d),
        (date!(2026 - 12 - 07), date!(2026 - 12 - 13))
    );
    assert_eq!(
        period_days(Period::Month, d),
        (date!(2026 - 12 - 01), date!(2026 - 12 - 31))
    );
}

#[test]
fn live_delta_is_merged() {
    let tz = FixedOffset(0);
    let mut s = summary(&[(0x41, 10)]);
    let d = LiveDelta {
        now: 50_000,
        paused: false,
        current_app: None,
        focus: Vec::new(),
        input: vec![InputMinute {
            minute_ts: 36_000,
            app_id: 1,
            counts: InputCounts {
                keys: 7,
                lclick: 3,
                ..Default::default()
            },
        }],
        key_hours: vec![
            KeyHourCount {
                hour_ts: 36_000,
                vk: 0x41,
                count: 5,
            },
            KeyHourCount {
                hour_ts: 36_000,
                vk: 0x42,
                count: 2,
            },
            KeyHourCount {
                hour_ts: 90_000,
                vk: 0x42,
                count: 99,
            }, // 区间外
        ],
        shortcuts: vec![
            ShortcutCount {
                day: "1970-01-01".into(),
                combo: "Ctrl+Shift+T".into(),
                count: 6,
            },
            ShortcutCount {
                day: "1970-01-02".into(),
                combo: "Ctrl+V".into(),
                count: 9,
            },
        ],
    };
    let day = date!(1970 - 01 - 01);
    merge_delta(&mut s, &d, day, day, &tz);
    assert_eq!(s.total_keys, 17);
    assert_eq!(s.mouse.lclick, 1203);
    assert_eq!(s.keys[0].vk, 0x41);
    assert_eq!(s.keys[0].count, 15);
    assert_eq!(s.keys[1].count, 2);
    assert_eq!(s.hourly[10], 7);
    assert_eq!(s.shortcuts[0], ("Ctrl+Shift+T".to_string(), 11));
    assert_eq!(s.shortcuts.len(), 2);
}

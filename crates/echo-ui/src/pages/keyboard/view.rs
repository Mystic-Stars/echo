//! 把 [`KeyboardSummary`] 整理成界面要的样子（纯函数，可单元测试）。

use echo_core::config::KeyboardLayout;
use echo_core::convert;
use echo_core::stats::{KeyboardSummary, heat_level};
use time::Date;

use super::layout::{self, Zone};

/// 分段控件的三个期间（顺序与 `KeyboardData.period` 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Today,
    Week,
    Month,
}

impl Period {
    pub fn from_index(i: i32) -> Self {
        match i {
            1 => Period::Week,
            2 => Period::Month,
            _ => Period::Today,
        }
    }

    /// 换算文案里替换「今天」的词
    fn word(self) -> &'static str {
        match self {
            Period::Today => "今天",
            Period::Week => "本周",
            Period::Month => "这个月",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyView {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub label: &'static str,
    pub level: i32,
    pub tip: String,
    pub numpad: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ShortcutView {
    pub keys: Vec<String>,
    pub count: String,
    /// 相对第一名（0–1）
    pub value: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HourView {
    /// 相对最忙那个小时（0–1）
    pub value: f32,
    pub tip: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct MouseView {
    pub clicks: i64,
    pub lclick: i64,
    pub rclick: i64,
    pub mclick: i64,
    pub scroll: i64,
    pub distance: f32,
    pub distance_decimals: i32,
    pub distance_unit: &'static str,
    pub clicks_line: String,
    pub scroll_line: String,
    pub distance_line: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyboardView {
    pub has_data: bool,
    pub range_label: String,
    pub total_keys: i64,
    pub keys_line: String,
    pub board_width: f32,
    pub board_width_compact: f32,
    pub board_height: f32,
    pub collapsible_numpad: bool,
    pub keys: Vec<KeyView>,
    /// 「最常按 空格 · 18.2%」；没有按键时为空
    pub top_key: String,
    /// 紧凑配列下未在当前键位图显示的按键说明；没有时为空
    pub unmapped_note: String,
    pub shortcuts: Vec<ShortcutView>,
    pub hours: Vec<HourView>,
    /// 「最忙 21:00–22:00」；没有按键时为空
    pub peak_hour: String,
    pub mouse: MouseView,
}

fn md(d: Date) -> String {
    format!("{}月{}日", u8::from(d.month()), d.day())
}

pub fn range_label(period: Period, first: Date, last: Date) -> String {
    match period {
        Period::Today => format!("今天 · {}", md(first)),
        Period::Week => format!("本周 · {} – {}", md(first), md(last)),
        Period::Month => format!("{} 年 {} 月", first.year(), u8::from(first.month())),
    }
}

/// 占比：一位小数（`3.2%`），太小时 `<0.1%`。
pub fn percent(share: f64) -> String {
    let p = share * 100.0;
    if p <= 0.0 {
        "0%".to_string()
    } else if p < 0.1 {
        "<0.1%".to_string()
    } else {
        let s = format!("{p:.1}");
        format!("{}%", s.strip_suffix(".0").unwrap_or(&s))
    }
}

/// 鼠标距离：< 1 km 用米（整数），否则公里（一位小数）。
fn distance(mm: i64) -> (f32, i32, &'static str) {
    let m = mm.max(0) as f64 / 1000.0;
    if m < 1000.0 {
        (m.floor() as f32, 0, "m")
    } else {
        ((m / 1000.0) as f32, 1, "km")
    }
}

/// 换算文案默认是按「今天」写的，周 / 月视图换成对应的词。
fn retime(line: String, period: Period) -> String {
    if period == Period::Today {
        line
    } else {
        line.replacen("今天", period.word(), 1)
    }
}

fn hour_range(h: usize) -> String {
    format!("{h}:00–{}:00", h + 1)
}

pub fn build(
    period: Period,
    layout_kind: KeyboardLayout,
    today: Date,
    first: Date,
    last: Date,
    s: &KeyboardSummary,
) -> KeyboardView {
    let spec = layout::spec(layout_kind);
    let key_total: i64 = s.keys.iter().map(|k| k.count).sum();
    let count_of = |vks: &[u16]| -> i64 {
        s.keys
            .iter()
            .filter(|k| vks.contains(&k.vk))
            .map(|k| k.count)
            .sum()
    };
    let counts: Vec<i64> = spec.keys.iter().map(|k| count_of(k.vks)).collect();
    let mapped_total: i64 = counts.iter().sum();
    let unmapped_keys = (key_total - mapped_total).max(0);
    let max = counts.iter().copied().max().unwrap_or(0);
    let keys = spec
        .keys
        .iter()
        .zip(&counts)
        .map(|(def, &count)| {
            let share = if key_total > 0 {
                count as f64 / key_total as f64
            } else {
                0.0
            };
            let tip = if def.vks.is_empty() {
                format!("{} · 计入主键盘 Enter", def.name)
            } else {
                format!(
                    "{} · {} 次 · {}",
                    def.name,
                    convert::format_count(count),
                    percent(share)
                )
            };
            KeyView {
                x: def.x,
                y: def.y,
                w: def.w,
                h: def.h,
                label: def.label,
                level: i32::from(heat_level(count, max)),
                tip,
                numpad: def.zone == Zone::Numpad,
            }
        })
        .collect();

    let top_key = spec
        .keys
        .iter()
        .zip(&counts)
        .filter(|(_, c)| **c > 0)
        .max_by_key(|(_, c)| **c)
        .map(|(def, &c)| {
            format!(
                "最常按 {} · {}",
                def.name,
                percent(c as f64 / key_total.max(1) as f64)
            )
        })
        .unwrap_or_default();

    let unmapped_note = if unmapped_keys > 0 {
        format!(
            "另有 {} 次未在当前配列显示的按键",
            convert::format_count(unmapped_keys)
        )
    } else {
        String::new()
    };

    let top_shortcut = s.shortcuts.first().map_or(0, |x| x.1).max(1);
    let shortcuts = s
        .shortcuts
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(combo, n)| ShortcutView {
            // 较长的组合用单个键帽，避免窄卡片内挤压次数和横条。
            keys: if combo.len() > 12 || combo.matches('+').count() > 2 {
                vec![combo.clone()]
            } else {
                combo.split('+').map(str::to_string).collect()
            },
            count: convert::format_count(*n),
            value: (*n as f64 / top_shortcut as f64) as f32,
        })
        .collect();

    let hour_max = s.hourly.iter().copied().max().unwrap_or(0);
    let hours = s
        .hourly
        .iter()
        .enumerate()
        .map(|(h, &n)| HourView {
            value: if hour_max > 0 {
                (n as f64 / hour_max as f64) as f32
            } else {
                0.0
            },
            tip: format!("{} · {} 次", hour_range(h), convert::format_count(n)),
        })
        .collect();
    let peak_hour = if hour_max > 0 {
        let h = s.hourly.iter().position(|&n| n == hour_max).unwrap_or(0);
        format!("最忙 {}", hour_range(h))
    } else {
        String::new()
    };

    let m = &s.mouse;
    let (dist, dist_dec, dist_unit) = distance(m.mouse_mm);
    let mouse = MouseView {
        clicks: m.clicks(),
        lclick: m.lclick,
        rclick: m.rclick,
        mclick: m.mclick,
        scroll: m.scroll,
        distance: dist,
        distance_decimals: dist_dec,
        distance_unit: dist_unit,
        clicks_line: retime(convert::pick_clicks(m.clicks(), today), period),
        scroll_line: retime(convert::pick_scroll(m.scroll, today), period),
        distance_line: retime(convert::pick_mouse(m.mouse_mm, today), period),
    };

    let total_keys = s.total_keys;
    KeyboardView {
        has_data: s.imported.days > 0
            || s.shortcuts.iter().any(|(_, n)| *n > 0)
            || total_keys > 0
            || key_total > 0
            || m.clicks() > 0
            || m.scroll > 0
            || m.mouse_mm > 0,
        range_label: range_label(period, first, last),
        total_keys,
        keys_line: retime(convert::pick_keys(total_keys, today), period),
        board_width: spec.width,
        board_width_compact: spec.width_without_numpad.unwrap_or(spec.width),
        board_height: spec.height,
        collapsible_numpad: spec.width_without_numpad.is_some(),
        keys,
        top_key,
        unmapped_note,
        shortcuts,
        hours,
        peak_hour,
        mouse,
    }
}

use super::*;
use crate::shortcuts::Shortcut;
use chrono::{TimeZone, Timelike};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Export {
    version: u32,
    scope: Option<String>,
    current_stats: Option<Daily>,
    history: BTreeMap<String, Daily>,
    hourly_stats: Option<Hourly>,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Daily {
    date: String,
    key_presses: Option<i64>,
    key_press_counts: BTreeMap<String, i64>,
    left_clicks: i64,
    right_clicks: i64,
    middle_clicks: i64,
    side_back_clicks: i64,
    side_forward_clicks: i64,
    mouse_distance: f64,
    scroll_distance: f64,
    app_stats: BTreeMap<String, Application>,
}
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Application {
    #[serde(alias = "AppName")]
    app_name: String,
    #[serde(alias = "DisplayName")]
    display_name: String,
    #[serde(alias = "KeyPresses")]
    key_presses: i64,
    #[serde(alias = "LeftClicks")]
    left_clicks: i64,
    #[serde(alias = "RightClicks")]
    right_clicks: i64,
    #[serde(alias = "MiddleClicks")]
    middle_clicks: i64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hourly {
    time_zone_identifier: String,
    buckets: BTreeMap<String, Hour>,
}
#[derive(Deserialize)]
struct Hour {
    keys: i64,
    clicks: i64,
}

fn vk(key: &str) -> Option<u16> {
    if let [b'A'..=b'Z' | b'0'..=b'9'] = key.as_bytes() {
        return Some(key.as_bytes()[0].into());
    }
    if let Some(s) = key.strip_prefix('F')
        && let Ok(n @ 1..=24) = s.parse::<u16>()
    {
        return Some(0x6f + n);
    }
    if let Some(s) = key.strip_prefix("Num")
        && let [b'0'..=b'9'] = s.as_bytes()
    {
        return Some(u16::from(s.as_bytes()[0] - b'0') + 96);
    }
    Some(match key {
        "Backspace" | "⌫" => 8,
        "Tab" | "⇥" => 9,
        "Enter" | "Return" | "NumEnter" | "↩" => 13,
        "Shift" | "⇧" => 16,
        "Ctrl" | "Control" | "⌃" => 17,
        "Alt" | "Option" | "⌥" => 18,
        "Pause" => 19,
        "CapsLock" | "Caps Lock" | "⇪" => 20,
        "Esc" | "Escape" | "⎋" => 27,
        "Space" | "Spacebar" | "空格" => 32,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "Left" | "←" => 37,
        "Up" | "↑" => 38,
        "Right" | "→" => 39,
        "Down" | "↓" => 40,
        "PrintScreen" => 44,
        "Insert" => 45,
        "Delete" | "⌦" => 46,
        "LWin" | "Win" => 91,
        "RWin" => 92,
        "Apps" => 93,
        "Num*" => 106,
        "Num+" => 107,
        "Num-" => 109,
        "Num." => 110,
        "Num/" => 111,
        "NumLock" => 144,
        "ScrollLock" => 145,
        "LShift" => 160,
        "RShift" => 161,
        "LCtrl" => 162,
        "RCtrl" => 163,
        "LAlt" => 164,
        "RAlt" => 165,
        "BrowserBack" => 166,
        "BrowserForward" => 167,
        "BrowserRefresh" => 168,
        "BrowserStop" => 169,
        "BrowserSearch" => 170,
        "BrowserFavorites" => 171,
        "BrowserHome" => 172,
        "VolMute" => 173,
        "VolDown" => 174,
        "VolUp" => 175,
        "NextTrack" => 176,
        "PrevTrack" => 177,
        "Stop" => 178,
        "PlayPause" => 179,
        ";" => 186,
        "=" => 187,
        "," => 188,
        "-" => 189,
        "." => 190,
        "/" => 191,
        "`" => 192,
        "[" => 219,
        "\\" => 220,
        "]" => 221,
        "'" => 222,
        _ => return None,
    })
}

fn convert(raw: Daily, windows: bool) -> Result<Day> {
    let input = InputCounts {
        keys: raw.key_presses.unwrap_or(0),
        lclick: raw.left_clicks,
        rclick: raw.right_clicks,
        mclick: raw.middle_clicks,
        ..Default::default()
    };
    check(valid_input(input), "KeyStats 计数无效")?;
    let mut d = Day {
        input,
        mouse_units: raw.mouse_distance,
        scroll_units: raw.scroll_distance,
        side_back: raw.side_back_clicks,
        side_forward: raw.side_forward_clicks,
        ..Default::default()
    };
    // Windows 的 scrollDistance 是 abs(delta) / 120。只转换整格，原数保留。
    if windows && raw.scroll_distance.fract() == 0.0 {
        d.input.scroll = raw.scroll_distance as i64
    }
    for (name, n) in raw.key_press_counts {
        check(valid_count(n), "KeyStats 键位次数异常")?;
        if n == 0 {
            continue;
        }
        let key = if name.ends_with("Num+") {
            "Num+"
        } else {
            name.rsplit('+').next().unwrap_or_default()
        };
        // 组合键只贡献主键，修饰键已有自己的物理按下计数。
        if let Some(code) = vk(key) {
            *d.keys.entry(code).or_default() += n;
            if let Some(combo) = Shortcut::parse(&name) {
                *d.shortcuts.entry(combo.name).or_default() += n
            }
        } else {
            d.unknown += n
        }
    }
    if raw.key_presses.is_none() {
        d.input.keys = d.keys.values().sum::<i64>() + d.unknown
    }
    for (id, a) in raw.app_stats {
        let name = if a.app_name.is_empty() {
            id
        } else {
            a.app_name
        };
        let counts = InputCounts {
            keys: a.key_presses,
            lclick: a.left_clicks,
            rclick: a.right_clicks,
            mclick: a.middle_clicks,
            ..Default::default()
        };
        if !name.is_empty() && !counts.is_zero() {
            d.apps.push(App {
                name: if windows { exe(&name) } else { name },
                title: a.display_name,
                counts,
                ..Default::default()
            })
        }
    }
    Ok(d)
}

pub(super) fn parse(bytes: &[u8]) -> Result<FileData> {
    let mut e: Export = serde_json::from_slice(bytes)
        .map_err(|err| invalid(format!("KeyStats 导出结构无效（第 {} 行）", err.line())))?;
    check(
        e.version == 1 && e.scope.as_deref().is_none_or(|s| s == "currentDevice"),
        "仅支持 KeyStats v1 本机设备导出",
    )?;
    let mut file = FileData::new(Source::KeyStats);
    let mac = e.hourly_stats.is_some()
        || e.current_stats
            .as_ref()
            .is_some_and(|d| d.date.ends_with('Z'));
    let zone = e
        .hourly_stats
        .as_ref()
        .and_then(|h| h.time_zone_identifier.parse::<chrono_tz::Tz>().ok());
    if let Some(d) = e.current_stats {
        // macOS 的 ISO 时间为 UTC 零点偏移，优先使用导出时已给出的本地日历键。
        let matching = e
            .history
            .iter()
            .find(|(_, v)| !v.date.is_empty() && v.date == d.date)
            .map(|(k, _)| k.clone());
        let key = matching
            .or_else(|| {
                if d.date.ends_with('Z') {
                    let date = chrono::DateTime::parse_from_rfc3339(&d.date).ok()?;
                    Some(date.with_timezone(&zone?).date_naive().to_string())
                } else {
                    d.date.get(..10).map(str::to_owned)
                }
            })
            .ok_or_else(|| invalid("无法确定 KeyStats 当天的本地日期，请重新导出"))?;
        if e.history.insert(key, d).is_some() {
            file.notes
                .push("当天同时出现在历史和当日记录中，已按当日快照计一次。".into())
        }
    }
    for (key, raw) in e.history {
        date(&key)?;
        check(
            raw.date.is_empty() || raw.date.ends_with('Z') || raw.date.get(..10) == Some(&key),
            "KeyStats 日期与历史索引不一致",
        )?;
        let windows = !mac && !raw.date.ends_with('Z');
        file.days.insert(key, convert(raw, windows)?);
    }
    if let Some(hours) = e.hourly_stats {
        if let Some(tz) = zone {
            for (ts, h) in hours.buckets {
                let t = ts
                    .parse::<i64>()
                    .ok()
                    .and_then(|t| tz.timestamp_opt(t, 0).single())
                    .ok_or_else(|| invalid("小时记录时间无效"))?;
                check(valid_count(h.keys) && valid_count(h.clicks), "小时计数无效")?;
                if let Some(d) = file.days.get_mut(&t.date_naive().to_string()) {
                    let values = d.hours.entry(t.hour() as u8).or_default();
                    values[0] += h.keys;
                    values[1] += h.clicks;
                }
            }
            file.notes.push(format!(
                "小时分布按 {tz} 读取，缺失或与总数不符的小时不会补造。"
            ));
        } else {
            file.notes
                .push("无法识别原时区，保留每日统计，跳过小时分布。".into())
        }
    }
    for d in file.days.values_mut() {
        if d.hours.values().map(|v| v[0]).sum::<i64>() != d.input.keys {
            d.hours.clear()
        }
    }
    Ok(file)
}

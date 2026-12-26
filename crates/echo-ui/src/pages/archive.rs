//! 只展示来源能够证明的粒度。Tai 在独立分区内统计。
#[path = "../../../windows_icon.rs"]
mod windows_icon;
use super::screen::period::Period;
use crate::file_dialog::{Pick, choose};
use crate::{AppWindow, ArchiveApp, ArchiveData, ArchiveDay};
use echo_core::{
    convert::format_count,
    daytime,
    migration::{App, HistoricalInput, Usage},
    stats,
};
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use std::path::Path;
use std::{cell::Cell, collections::BTreeMap};
use time::Date;
thread_local! {
    static FIRST_INPUT: Cell<Option<Date>>=const{Cell::new(None)};
    static FIRST_USAGE: Cell<Option<Date>>=const{Cell::new(None)};
}
// 文件来自外部记录。只检查固定磁盘上的普通 exe，拒绝 UNC、设备、流、目录联接及符号链接。
pub(crate) fn local_icon(path: &Path) -> Option<Vec<u8>> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::{
        Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW},
        System::WindowsProgramming::DRIVE_FIXED,
    };
    let s = path.to_str()?;
    let bytes = s.as_bytes();
    if !matches!(bytes, [b'A'..=b'Z' | b'a'..=b'z', b':', b'\\' | b'/', ..])
        || s[3..].contains([':', '\0'])
        || !s.to_ascii_lowercase().ends_with(".exe")
    {
        return None;
    }
    let drive = crate::window::wide(&format!("{}:\\", &s[..1]));
    // SAFETY: drive 是 NUL 结尾的固定盘符。
    if unsafe { GetDriveTypeW(drive.as_ptr()) } != DRIVE_FIXED {
        return None;
    }
    let pieces: Vec<_> = path.ancestors().collect();
    for ancestor in pieces.into_iter().rev() {
        if ancestor.symlink_metadata().ok()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    if !path.is_file() {
        return None;
    }
    let (w, h, rgba) = windows_icon::extract(&crate::window::wide(s))?;
    let mut bytes = Vec::new();
    let mut enc = png::Encoder::new(&mut bytes, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().ok()?.write_image_data(&rgba).ok()?;
    Some(bytes)
}

pub(super) fn fill_icons(usage: &mut Usage) {
    for app in usage.apps.iter().filter(|a| !a.path.is_empty()).take(300) {
        let key = app.identity();
        if !usage.icons.contains_key(&key)
            && let Some(icon) = local_icon(Path::new(&app.path))
        {
            usage.icons.insert(key, icon);
        }
    }
}

pub fn setup(ui: &AppWindow, ctx: &std::rc::Rc<crate::app::AppCtx>) {
    let weak = ui.as_weak();
    let ctx = ctx.clone();
    ui.global::<ArchiveData>().on_link_icon(move |app| {
        let Some(ui) = weak.upgrade() else { return };
        let a = ui.global::<ArchiveData>();
        a.set_icon_error("".into());
        let file = match choose(crate::window::hwnd(), Pick::Application) {
            Ok(Some(p)) => p,
            Ok(None) => return,
            Err(e) => {
                a.set_icon_error(e.into());
                return;
            }
        };
        let Ok(batch) = app.batch.parse::<i64>() else {
            return;
        };
        let key = app.identity.to_string();
        let weak = ui.as_weak();
        ctx.pipe.enqueue(move |_| {
            let written = local_icon(&file).is_some_and(|png| {
                echo_core::paths::db_path()
                    .ok()
                    .and_then(|p| echo_core::Db::open(&p).ok())
                    .is_some_and(|db| {
                        echo_core::migration::link_icon(db.conn(), batch, &key, &png).is_ok()
                    })
            });
            let _ = weak.upgrade_in_event_loop(move |ui| {
                if written {
                    let router = ui.global::<crate::Router>();
                    router.invoke_navigated(router.get_current());
                } else {
                    ui.global::<ArchiveData>()
                        .set_icon_error("未能关联图标，请选择本机磁盘上带图标的程序。".into())
                }
            });
        });
    });
    ui.global::<ArchiveData>().on_open_day(|keyboard, i| {
        let first = if keyboard {
            FIRST_INPUT.get()
        } else {
            FIRST_USAGE.get()
        };
        if let Some(day) = first.and_then(|d| d.checked_add(time::Duration::days(i.into()))) {
            if keyboard {
                super::keyboard::show_date(day)
            } else {
                super::screen::show_date(day)
            }
        }
    });
}
fn model<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}
fn duration(s: i64) -> String {
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}
fn days(first: Date, last: Date, map: &BTreeMap<String, i64>, keys: bool) -> ModelRc<ArchiveDay> {
    if map.is_empty() {
        return Default::default();
    }
    let max = map.values().copied().max().unwrap_or_default();
    model(
        daytime::days_between(first, last)
            .into_iter()
            .map(|d| {
                let value = map.get(&daytime::day_key(d));
                let desc = match value {
                    Some(&n) if keys => format!("{} 次按键", format_count(n)),
                    Some(&n) => format!("应用合计 {}", duration(n)),
                    None => "无导入记录".into(),
                };
                ArchiveDay {
                    label: d.day().to_string().into(),
                    detail: format!("{d}  ·  {desc}").into(),
                    level: stats::heat_level(value.copied().unwrap_or_default(), max).into(),
                }
            })
            .collect(),
    )
}
fn row(app: App, icon: Option<&Vec<u8>>, input: bool, single: bool) -> ArchiveApp {
    let identity = app.identity();
    let icon = icon
        .and_then(|p| super::home::png::decode_rgba(p))
        .map(|(w, h, rgba)| {
            Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &rgba, w, h,
            ))
        })
        .unwrap_or_default();
    let name = if app.title.is_empty() {
        &app.name
    } else {
        &app.title
    };
    let mut detail = Vec::new();
    if !app.category.is_empty() {
        detail.push(app.category)
    }
    if !app.path.is_empty() {
        detail.push(app.path)
    } else if *name != app.name {
        detail.push(app.name.clone())
    }
    if single && !app.hours.is_empty() {
        detail.push(
            app.hours
                .iter()
                .map(|(h, s)| format!("{h:02}时 {}", duration(*s)))
                .collect::<Vec<_>>()
                .join("   "),
        );
    }
    let value = if input {
        format!(
            "{} 次按键 · {} 次点击",
            format_count(app.counts.keys),
            format_count(app.counts.clicks())
        )
    } else {
        duration(app.seconds)
    };
    ArchiveApp {
        identity: identity.into(),
        batch: app.batch.to_string().into(),
        name: name.as_str().into(),
        detail: detail.join("  ·  ").into(),
        value: value.into(),
        icon,
    }
}
pub fn usage(ui: &AppWindow, h: Usage, p: Period) {
    let a = ui.global::<ArchiveData>();
    FIRST_USAGE.set(Some(p.first));
    a.set_tai_source(h.sources.first().map_or(3, |s| s.index()));
    let note = if h.daily.is_empty() {
        String::new()
    } else {
        format!(
            "{} 天 · 合计 {}（时:分:秒） · 按原日期保留，不计入 Echo 屏幕时间",
            h.daily.len(),
            duration(h.daily.values().sum())
        )
    };
    a.set_usage_note(note.into());
    a.set_usage_days(days(p.first, p.last, &h.daily, false));
    a.set_usage_apps(model(
        h.apps
            .into_iter()
            .map(|app| {
                let png = h.icons.get(&app.identity());
                row(app, png, false, p.first == p.last)
            })
            .collect(),
    ));
}
pub fn keyboard(ui: &AppWindow, h: HistoricalInput, first: Date, last: Date) {
    let a = ui.global::<ArchiveData>();
    FIRST_INPUT.set(Some(first));
    let mut note = Vec::new();
    if h.days > 0 {
        note.push(format!(
            "按原日期汇总 {} 天，已计入 {} 次按键和 {} 次点击",
            h.days,
            format_count(h.input.keys),
            format_count(h.input.clicks())
        ));
        if h.side > 0 {
            note.push(format!("侧键 {} 次（单列）", format_count(h.side)))
        }
        if h.mouse_units > 0. {
            note.push(format!("移动 {:.1} 原始单位（不计入里程）", h.mouse_units))
        }
        if h.scroll_units > 0. && h.scroll_units != h.input.scroll as f64 {
            note.push(format!("滚动 {:.1} 原始单位", h.scroll_units))
        }
        if h.unknown > 0 {
            note.push(format!("热力图未映射 {} 次", h.unknown))
        }
    }
    if h.hidden > 0 {
        note.push(format!("{} 天与本机重叠，使用本机记录", h.hidden))
    }
    a.set_input_note(note.join("  ·  ").into());
    a.set_hour_note(if h.partial > 0 {
        format!("其中 {} 天仅有每日汇总，未计入小时分布", h.partial).into()
    } else {
        Default::default()
    });
    a.set_input_days(days(first, last, &h.daily, true));
    let mut apps = h.apps.into_values().collect::<Vec<_>>();
    apps.sort_by_key(|app| std::cmp::Reverse(app.counts.keys + app.counts.clicks()));
    a.set_input_apps(model(
        apps.into_iter()
            .map(|app| {
                let icon = h.icons.get(&app.identity());
                row(app, icon, true, first == last)
            })
            .collect(),
    ));
}

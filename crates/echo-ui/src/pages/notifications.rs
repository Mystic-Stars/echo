//! 通知管理页（DESIGN 11.4）：提醒 / 仪式 / 免打扰三张卡片，右栏预览 + 最近的提醒。
//!
//! - 改动一律走 `ctx.update_config`（写 config.toml 并给 daemon 发 `ReloadConfig`），随后整页重新填充；
//! - 预览文案直接取 echo-core 的真实文案函数（见 `view::preview` 和 `crate::card::content`）。

mod fill;
mod view;

use std::cell::RefCell;
use std::rc::Rc;

use echo_core::config::{AppLimit, ClockTime, Config};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::app::AppCtx;
use crate::{AppWindow, NotificationsData, Page};

/// 当前下拉框里的选项（和界面上的顺序一致），回调用序号反查值。
#[derive(Default)]
struct State {
    sedentary: RefCell<Vec<u32>>,
    late: RefCell<Vec<ClockTime>>,
    wrapup: RefCell<Vec<ClockTime>>,
    defer: RefCell<Vec<u32>>,
    quiet: RefCell<Vec<ClockTime>>,
}

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let state = Rc::new(State::default());
    let data = ui.global::<NotificationsData>();
    data.set_limit_options(strings(
        view::LIMIT_MINUTES.iter().map(|m| view::minutes_label(*m)),
    ));

    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_select(move |_| {
        if let Some(ui) = weak.upgrade() {
            refresh_preview(&ui, &c);
        }
    });

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_set_switch(move |key, on| {
        let Some(ui) = weak.upgrade() else { return };
        c.update_config(|cfg| set_switch(cfg, &key, on));
        refresh(&ui, &c, &s);
    });

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_set_option(move |key, i| {
        let Some(ui) = weak.upgrade() else { return };
        let Ok(i) = usize::try_from(i) else { return };
        let time = |v: &RefCell<Vec<ClockTime>>| v.borrow().get(i).copied();
        let num = |v: &RefCell<Vec<u32>>| v.borrow().get(i).copied();
        match key.as_str() {
            "sedentary" => {
                if let Some(m) = num(&s.sedentary) {
                    c.update_config(|cfg| cfg.reminders.sedentary.minutes = m);
                }
            }
            "defer" => {
                if let Some(m) = num(&s.defer) {
                    c.update_config(|cfg| cfg.dnd.max_defer_minutes = m);
                }
            }
            "late" => {
                if let Some(t) = time(&s.late) {
                    c.update_config(|cfg| cfg.reminders.late_night.after = t);
                }
            }
            "wrapup" => {
                if let Some(t) = time(&s.wrapup) {
                    c.update_config(|cfg| cfg.rituals.wrap_up_after = t);
                }
            }
            "quiet-start" => {
                if let Some(t) = time(&s.quiet) {
                    c.update_config(|cfg| cfg.dnd.quiet_start = t);
                }
            }
            "quiet-end" => {
                if let Some(t) = time(&s.quiet) {
                    c.update_config(|cfg| cfg.dnd.quiet_end = t);
                }
            }
            _ => {}
        }
        refresh(&ui, &c, &s);
    });

    setup_limits(ui, ctx, &state);

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state);
    ctx.on_page_shown(move |page| {
        if page != Page::Notifications {
            return;
        }
        let Some(ui) = weak.upgrade() else { return };
        refresh(&ui, &c, &s);
        refresh_recent(&ui, &c);
        ui.global::<NotificationsData>().set_loading(false);
    });
}

fn setup_limits(ui: &AppWindow, ctx: &Rc<AppCtx>, state: &Rc<State>) {
    let data = ui.global::<NotificationsData>();

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_add_limit(move |exe| {
        let Some(ui) = weak.upgrade() else { return };
        let exe = exe.trim().to_string();
        if exe.is_empty() || has_limit(&c.config(), &exe) {
            return;
        }
        c.update_config(|cfg| {
            cfg.reminders.app_limits.push(AppLimit {
                exe_name: exe,
                ..AppLimit::default()
            });
        });
        ui.global::<NotificationsData>()
            .set_selected("limits".into());
        refresh(&ui, &c, &s);
    });

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_remove_limit(move |exe| {
        let Some(ui) = weak.upgrade() else { return };
        c.update_config(|cfg| {
            cfg.reminders
                .app_limits
                .retain(|l| !l.exe_name.eq_ignore_ascii_case(&exe));
        });
        refresh(&ui, &c, &s);
    });

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_set_limit_minutes(move |exe, i| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(&m) = usize::try_from(i)
            .ok()
            .and_then(|i| view::LIMIT_MINUTES.get(i))
        else {
            return;
        };
        c.update_config(|cfg| edit_limit(cfg, &exe, |l| l.minutes_per_day = m));
        refresh(&ui, &c, &s);
    });

    let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
    data.on_set_limit_enabled(move |exe, on| {
        let Some(ui) = weak.upgrade() else { return };
        c.update_config(|cfg| edit_limit(cfg, &exe, |l| l.enabled = on));
        refresh(&ui, &c, &s);
    });
}

pub(super) fn has_limit(cfg: &Config, exe: &str) -> bool {
    cfg.reminders
        .app_limits
        .iter()
        .any(|l| l.exe_name.eq_ignore_ascii_case(exe.trim()))
}

fn edit_limit(cfg: &mut Config, exe: &str, f: impl FnOnce(&mut AppLimit)) {
    if let Some(l) = cfg
        .reminders
        .app_limits
        .iter_mut()
        .find(|l| l.exe_name.eq_ignore_ascii_case(exe))
    {
        f(l);
    }
}

fn set_switch(cfg: &mut Config, key: &str, on: bool) {
    match key {
        "sedentary" => cfg.reminders.sedentary.enabled = on,
        "eye" => cfg.reminders.eye.enabled = on,
        "late" => cfg.reminders.late_night.enabled = on,
        "morning" => cfg.rituals.morning = on,
        "recap" => cfg.rituals.recap_missed_wrap_up = on,
        "wrapup" => cfg.rituals.wrap_up = on,
        "weekly" => cfg.rituals.weekly_report = on,
        "achievement" => cfg.rituals.achievements = on,
        "milestone" => cfg.rituals.milestones = on,
        "fullscreen" => cfg.dnd.when_fullscreen = on,
        "focus" => cfg.dnd.follow_focus_assist = on,
        "quiet" => cfg.dnd.quiet_hours = on,
        _ => {}
    }
}

fn strings(it: impl Iterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(
        it.map(SharedString::from).collect::<Vec<_>>(),
    ))
}

use fill::{refresh, refresh_preview, refresh_recent};

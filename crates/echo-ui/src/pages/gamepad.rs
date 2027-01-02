//! 手柄统计页：按键总数、手柄热力图（Xbox / PS / Switch）、高频按键排行、24 小时分布、摇杆与扳机、手柄常玩应用。

mod data;
mod layout;
mod view;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc;

use echo_core::config::GamepadMode;
use slint::{ComponentHandle, ModelRc, VecModel};

use super::input_stats::{self, Period};
use super::sync_model;
use crate::app::AppCtx;
use crate::ui_state::{self, UiState};
use crate::{
    AppWindow, GamepadAppRow, GamepadControl, GamepadData, GamepadRankRow, GamepadZoneStat,
    KeyboardHour, Page, Router,
};
use layout::LayoutPreset;

struct GamepadState {
    anchor: Cell<Option<time::Date>>,
    ui: slint::Weak<AppWindow>,
    ctx: Rc<AppCtx>,
    tx: RefCell<Option<mpsc::Sender<data::Job>>>,
    generation: Cell<u64>,
    busy: Cell<bool>,
    pending: Cell<bool>,
    controls: Rc<VecModel<GamepadControl>>,
    left_zones: Rc<VecModel<GamepadZoneStat>>,
    right_zones: Rc<VecModel<GamepadZoneStat>>,
    ranked_buttons: Rc<VecModel<GamepadRankRow>>,
    hours: Rc<VecModel<KeyboardHour>>,
    apps: Rc<VecModel<GamepadAppRow>>,
}

thread_local! {
    static STATE: RefCell<Option<Rc<GamepadState>>> = const { RefCell::new(None) };
}

fn load_preset() -> LayoutPreset {
    ui_state::path()
        .map(|p| UiState::load(&p).gamepad_layout)
        .map(LayoutPreset::from_index)
        .unwrap_or_default()
}

fn save_preset(preset: LayoutPreset) {
    if let Some(path) = ui_state::path() {
        let mut state = UiState::load(&path);
        state.gamepad_layout = preset.index();
        if let Err(e) = state.save(&path) {
            echo_core::log_warn!("保存手柄键位风格失败：{e}");
        }
    }
}

pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let state = Rc::new(GamepadState {
        anchor: Cell::new(None),
        ui: ui.as_weak(),
        ctx: ctx.clone(),
        tx: RefCell::new(None),
        generation: Cell::new(0),
        busy: Cell::new(false),
        pending: Cell::new(false),
        controls: Rc::new(VecModel::default()),
        left_zones: Rc::new(VecModel::default()),
        right_zones: Rc::new(VecModel::default()),
        ranked_buttons: Rc::new(VecModel::default()),
        hours: Rc::new(VecModel::default()),
        apps: Rc::new(VecModel::default()),
    });
    STATE.with(|s| *s.borrow_mut() = Some(state.clone()));

    let d = ui.global::<GamepadData>();
    d.set_layout_preset(load_preset().index());
    d.set_controls(ModelRc::from(state.controls.clone()));
    d.set_left_zones(ModelRc::from(state.left_zones.clone()));
    d.set_right_zones(ModelRc::from(state.right_zones.clone()));
    d.set_ranked_buttons(ModelRc::from(state.ranked_buttons.clone()));
    d.set_hours(ModelRc::from(state.hours.clone()));
    d.set_apps(ModelRc::from(state.apps.clone()));

    {
        let weak = Rc::downgrade(&state);
        d.on_period_changed(move |_| {
            if let Some(state) = weak.upgrade() {
                state.refresh(false);
            }
        });
    }
    {
        let weak = Rc::downgrade(&state);
        d.on_shift(move |delta| {
            if let Some(state) = weak.upgrade() {
                state.shift(delta);
            }
        });
    }
    {
        let weak = Rc::downgrade(&state);
        d.on_layout_changed(move |idx| {
            save_preset(LayoutPreset::from_index(idx));
            if let Some(state) = weak.upgrade() {
                state.refresh(false);
            }
        });
    }

    let weak = Rc::downgrade(&state);
    ctx.on_page_shown(move |page| {
        let Some(state) = weak.upgrade() else { return };
        if let Some(ui) = state.ui.upgrade()
            && state.ctx.config().record.gamepad == GamepadMode::Auto
            && !ui.global::<Router>().get_show_gamepad()
        {
            refresh_visibility(&ui, &state.ctx);
        }
        if page == Page::Gamepad {
            state.refresh(false);
        }
    });
    {
        let weak = Rc::downgrade(&state);
        crate::window::on_device_change(move || {
            let Some(state) = weak.upgrade() else { return };
            if state.ctx.config().record.gamepad == GamepadMode::Auto
                && let Some(ui) = state.ui.upgrade()
            {
                refresh_visibility(&ui, &state.ctx);
            }
        });
    }
    refresh_visibility(ui, ctx);
    super::live::subscribe(ui, ctx, Page::Gamepad, || {
        STATE.with(|slot| {
            if let Some(s) = slot.borrow().as_ref()
                && !s.busy.get()
                && s.anchor.get().is_none()
            {
                s.refresh(true);
            }
        });
    });
}

impl GamepadState {
    fn period(&self) -> Period {
        self.ui.upgrade().map_or(Period::Today, |ui| {
            Period::from_index(ui.global::<GamepadData>().get_period())
        })
    }

    fn preset(&self) -> LayoutPreset {
        self.ui.upgrade().map_or(LayoutPreset::Xbox, |ui| {
            LayoutPreset::from_index(ui.global::<GamepadData>().get_layout_preset())
        })
    }

    fn shift(&self, delta: i32) {
        let cfg = self.ctx.config();
        let today = echo_core::daytime::logical_day(
            crate::clock::now_unix(),
            cfg.day_start(),
            &cfg.record.time_zone(),
        );
        self.anchor.set(input_stats::shift(
            self.period(),
            self.anchor.get(),
            today,
            delta,
        ));
        self.refresh(false);
    }

    fn refresh(&self, periodic: bool) {
        if self.busy.get() {
            self.pending.set(true);
            return;
        }
        let job = data::Job {
            anchor: self.anchor.get(),
            periodic,
            period: self.period(),
            preset: self.preset(),
            day_start: self.ctx.config().day_start(),
            tz: self.ctx.config().record.time_zone(),
            pipe_name: self.ctx.pipe.name().to_string(),
        };
        let mut tx = self.tx.borrow_mut();
        let sender = tx.get_or_insert_with(|| spawn_worker(self.generation.get()));
        if sender.send(job).is_err() {
            *tx = None;
            return;
        }
        self.busy.set(true);
    }

    fn apply(&self, out: data::Output) {
        self.busy.set(false);
        let pending = self.pending.replace(false);
        let Some(ui) = self.ui.upgrade() else { return };
        if ui.global::<Router>().get_current() != Page::Gamepad {
            return;
        }
        if pending || out.period != self.period() || out.preset != self.preset() {
            self.refresh(false);
            return;
        }
        if out.defer {
            return;
        }
        let v = out.view;
        let d = ui.global::<GamepadData>();
        d.set_past(out.past);
        d.set_has_data(v.has_data);
        d.set_range_label(v.range_label.into());
        d.set_total_buttons(v.total_buttons as f32);
        d.set_top_button(v.top_button.into());
        d.set_peak_hour(v.peak_hour.into());

        d.set_lstick_distance(v.lstick.distance);
        d.set_lstick_decimals(v.lstick.decimals);
        d.set_lstick_unit(v.lstick.unit.into());
        d.set_lstick_detail(v.lstick.detail.into());

        d.set_rstick_distance(v.rstick.distance);
        d.set_rstick_decimals(v.rstick.decimals);
        d.set_rstick_unit(v.rstick.unit.into());
        d.set_rstick_detail(v.rstick.detail.into());

        d.set_triggers(v.triggers as f32);
        d.set_triggers_detail(v.triggers_detail.into());

        sync_model(
            &self.controls,
            v.controls
                .into_iter()
                .map(|c| GamepadControl {
                    x: c.x,
                    y: c.y,
                    w: c.w,
                    h: c.h,
                    label: c.label.into(),
                    level: c.level,
                    tip: c.tip.into(),
                    round: c.round,
                    stick: c.stick,
                    shoulder: c.shoulder,
                })
                .collect(),
        );
        let to_zone = |z: view::ZoneStatView| GamepadZoneStat {
            label: z.label.into(),
            value: z.value.into(),
            sub: z.sub.into(),
            level: z.level,
        };
        sync_model(
            &self.left_zones,
            v.left_zones.into_iter().map(to_zone).collect(),
        );
        sync_model(
            &self.right_zones,
            v.right_zones.into_iter().map(to_zone).collect(),
        );
        sync_model(
            &self.ranked_buttons,
            v.ranked_buttons
                .into_iter()
                .map(|r| GamepadRankRow {
                    keycap: r.keycap.into(),
                    name: r.name.into(),
                    count: r.count.into(),
                    share: r.share.into(),
                    value: r.value,
                })
                .collect(),
        );
        sync_model(
            &self.hours,
            v.hours
                .into_iter()
                .map(|h| KeyboardHour {
                    value: h.value,
                    tip: h.tip.into(),
                })
                .collect(),
        );
        sync_model(
            &self.apps,
            v.apps
                .into_iter()
                .map(|a| GamepadAppRow {
                    name: a.name.into(),
                    count: a.count.into(),
                    detail: a.detail.into(),
                    value: a.value,
                })
                .collect(),
        );
        d.set_loading(false);
    }
}

/// 根据配置模式、历史记录（`None` 表示查询失败/未知）和当前手柄连接状态，决定侧边栏是否展示手柄入口。
pub(crate) fn should_show_gamepad(
    mode: GamepadMode,
    has_history: Option<bool>,
    connected: bool,
) -> bool {
    match mode {
        GamepadMode::On => true,
        GamepadMode::Off => false,
        GamepadMode::Auto => has_history.unwrap_or(true) || connected,
    }
}

#[cfg(not(test))]
fn any_xinput_connected() -> bool {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_STATE, XInputGetState, XUSER_MAX_COUNT,
    };
    for slot in 0..XUSER_MAX_COUNT {
        let mut state = XINPUT_STATE::default();
        // SAFETY: slot 在 0..XUSER_MAX_COUNT 范围内，state 是有效输出缓冲区。
        if unsafe { XInputGetState(slot, &mut state) } == ERROR_SUCCESS {
            return true;
        }
    }
    false
}

#[cfg(test)]
fn any_xinput_connected() -> bool {
    false
}

/// 按当前配置与数据库/手柄状态同步侧边栏入口；若关闭时正停在手柄页则自动退回主页。
pub(crate) fn refresh_visibility(ui: &AppWindow, ctx: &AppCtx) {
    let mode = ctx.config().record.gamepad;
    let show = match mode {
        GamepadMode::On => true,
        GamepadMode::Off => false,
        GamepadMode::Auto => {
            let has_history =
                match ctx.with_db(|db| echo_core::stats::has_gamepad_history(db.conn())) {
                    Some(Ok(exists)) => Some(exists),
                    Some(Err(e)) => {
                        echo_core::log_warn!("手柄统计：查询历史记录失败，暂保留入口：{e}");
                        None
                    }
                    None if !ctx.db_exists() => Some(false),
                    None => None,
                };
            let connected = has_history == Some(false) && any_xinput_connected();
            should_show_gamepad(mode, has_history, connected)
        }
    };
    let router = ui.global::<Router>();
    router.set_show_gamepad(show);
    if !show && router.get_current() == Page::Gamepad {
        router.invoke_go(Page::Home);
    }
}

pub(super) fn refresh_visibility_current() {
    STATE.with(|slot| {
        if let Some(state) = slot.borrow().as_ref()
            && let Some(ui) = state.ui.upgrade()
        {
            refresh_visibility(&ui, &state.ctx);
        }
    });
}

pub(super) fn data_changed() {
    STATE.with(|slot| {
        let Some(state) = slot.borrow().clone() else {
            return;
        };
        state.generation.set(state.generation.get().wrapping_add(1));
        state.tx.borrow_mut().take();
        state.busy.set(false);
    });
}

fn spawn_worker(generation: u64) -> mpsc::Sender<data::Job> {
    let (tx, rx) = mpsc::channel::<data::Job>();
    let spawned = std::thread::Builder::new()
        .name("gamepad-data".into())
        .spawn(move || {
            let mut worker = data::Worker::default();
            while let Ok(mut job) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    job = newer;
                }
                let out = worker.run(&job);
                let sent = slint::invoke_from_event_loop(move || {
                    STATE.with(|s| {
                        if let Some(state) = s.borrow().as_ref()
                            && state.generation.get() == generation
                        {
                            state.apply(out);
                        }
                    });
                });
                if sent.is_err() {
                    break;
                }
            }
        });
    if let Err(e) = spawned {
        echo_core::log_error!("手柄统计：启动后台查询线程失败：{e}");
    }
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_matches_mode_history_and_connection() {
        assert!(!should_show_gamepad(GamepadMode::Auto, Some(false), false));
        assert!(should_show_gamepad(GamepadMode::Auto, Some(true), false));
        assert!(should_show_gamepad(GamepadMode::Auto, Some(false), true));
        assert!(should_show_gamepad(GamepadMode::Auto, Some(true), true));
        assert!(should_show_gamepad(GamepadMode::Auto, None, false));

        assert!(should_show_gamepad(GamepadMode::On, Some(false), false));
        assert!(should_show_gamepad(GamepadMode::On, None, false));
        assert!(should_show_gamepad(GamepadMode::On, Some(true), true));

        assert!(!should_show_gamepad(GamepadMode::Off, Some(false), false));
        assert!(!should_show_gamepad(GamepadMode::Off, None, true));
        assert!(!should_show_gamepad(GamepadMode::Off, Some(true), true));
    }
}

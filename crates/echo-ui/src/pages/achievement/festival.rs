//! 节日彩蛋在界面里的两处：主页问候区（节日插画 + 节日文案替换今日一句）、设置页的「生日」行。
//!
//! 判断逻辑在 `echo_core::festival`；这里只负责取生日 / 安装日期、按天缓存结果，以及生日的读写。

use std::cell::RefCell;
use std::rc::Rc;

use echo_core::daytime::local_date;
use echo_core::festival::{self, Birthday, Calendar};
use slint::ComponentHandle;
use time::Date;

use crate::app::AppCtx;
use crate::{AppWindow, BirthdayData, BoboPose};

/// 节日当天：(节日插画, 波波的节日文案)
type Festive = Option<(BoboPose, String)>;

thread_local! {
    /// 当天的结果（换天、改生日后重新算）
    static CACHE: RefCell<Option<(Date, Festive)>> = const { RefCell::new(None) };
}

use crate::clock::now_unix;

/// 插画名 → 波波姿势（与 `echo_core::festival` 的插画名一致）。
fn pose(illustration: &str) -> BoboPose {
    match illustration {
        "bobo-newyear" => BoboPose::Newyear,
        "bobo-birthday" => BoboPose::Birthday,
        "bobo-1024" => BoboPose::Coder,
        "bobo-anniversary" => BoboPose::Anniversary,
        _ => BoboPose::Celebrate,
    }
}

/// 今天是节日时返回（节日插画, 波波的节日文案）；关闭了「节日彩蛋」或不是节日返回 `None`。
pub fn today(ctx: &AppCtx) -> Festive {
    if !ctx.config().rituals.holidays {
        return None;
    }
    let date = local_date(now_unix(), &ctx.config().record.time_zone());
    if let Some(hit) = CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(d, _)| *d == date)
            .map(|(_, v)| v.clone())
    }) {
        return hit;
    }
    let birthday = ctx
        .config()
        .rituals
        .birthday
        .as_deref()
        .and_then(festival::parse_birthday);
    let installed = ctx
        .with_db(|db| db.installed_at().ok().flatten())
        .flatten()
        .map(|ts| local_date(ts, &ctx.config().record.time_zone()));
    let value = festival::festival_for(date, birthday, installed).map(|f| {
        // 同一天固定用同一句，刷新时不跳来跳去
        let seed = date.to_julian_day().unsigned_abs() as u64;
        (pose(f.illustration), f.line(seed).to_string())
    });
    CACHE.with(|c| *c.borrow_mut() = Some((date, value.clone())));
    value
}

fn invalidate() {
    CACHE.with(|c| *c.borrow_mut() = None);
}

/// 设置页「通用 → 生日」。
pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let data = ui.global::<BirthdayData>();
    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_changed(move |index, m, d| {
        let Some(ui) = weak.upgrade() else { return };
        let data = ui.global::<BirthdayData>();
        let calendar = match index {
            1 => Calendar::Lunar,
            2 => Calendar::LunarLeap,
            _ => Calendar::Solar,
        };
        let month = m.clamp(0, 12) as u8;
        let day = d.clamp(0, i32::from(calendar.max_day(month))) as u8;
        let value = Birthday {
            calendar,
            month,
            day,
        };
        if month > 0 && day > 0 {
            save(&data, &c, Some(value));
        } else {
            show(&data, &c, value);
        }
    });
    let (weak, c) = (ui.as_weak(), ctx.clone());
    data.on_clear(move || {
        if let Some(ui) = weak.upgrade() {
            save(&ui.global::<BirthdayData>(), &c, None);
        }
    });
    refresh(ui, ctx);
}

pub fn refresh(ui: &AppWindow, ctx: &AppCtx) {
    let selected = ctx
        .config()
        .rituals
        .birthday
        .as_deref()
        .and_then(festival::parse_birthday);
    show(&ui.global::<BirthdayData>(), ctx, selected.unwrap_or(EMPTY));
}

const EMPTY: Birthday = Birthday {
    calendar: Calendar::Solar,
    month: 0,
    day: 0,
};

fn save(data: &BirthdayData<'_>, ctx: &AppCtx, value: Option<Birthday>) {
    let next = value.map(Birthday::to_config);
    if ctx.config().rituals.birthday != next || data.get_failed() {
        data.set_failed(!ctx.update_config(|cfg| cfg.rituals.birthday = next));
        invalidate();
    }
    show(data, ctx, value.unwrap_or(EMPTY));
}

fn show(data: &BirthdayData<'_>, ctx: &AppCtx, value: Birthday) {
    data.set_calendar(value.calendar as i32);
    data.set_month_index(i32::from(value.month) - 1);
    data.set_day(i32::from(value.day));
    data.set_max_day(i32::from(value.calendar.max_day(value.month)));
    let today = local_date(now_unix(), &ctx.config().record.time_zone());
    let preview = if value.day == 0 || value.month == 0 {
        "只保存在本机".to_owned()
    } else if let Some(d) = value.next_on_or_after(today) {
        let label = if d == today {
            "今天过生日"
        } else {
            "下次生日"
        };
        format!(
            "{label} · {} 年 {} 月 {} 日",
            d.year(),
            d.month() as u8,
            d.day()
        )
    } else {
        "超出农历换算范围".to_owned()
    };
    data.set_preview(preview.into());
}

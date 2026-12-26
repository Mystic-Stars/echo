//! 在后台读入并预览。确认后提交这份不可变快照，不再从原路径读取。
use super::{
    AppCtx, AppWindow, ComponentHandle, Db, Page, Pick, SettingsData, choose, display_filename,
    guarded, invalidate_statistics, refresh_after_changes,
};
use crate::{MigrationData, MigrationEntry, MigrationMetric, Router};
use echo_core::{
    convert::format_count as number,
    daytime,
    import::PreparedImport,
    migration::{self, Batch, File, FileData, Preview, Source},
};
use slint::{
    ModelRc, VecModel,
    winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent},
};
use std::{cell::RefCell, path::PathBuf, rc::Rc};

#[derive(Default)]
struct State {
    native: Option<PreparedImport>,
    pending: Option<(FileData, Preview, echo_core::config::Record)>,
    history: Vec<Batch>,
    selected: Option<(i64, Preview)>,
}
thread_local! {static STATE:RefCell<State>=RefCell::new(State::default());}

pub(super) fn take_echo() -> Option<PreparedImport> {
    STATE.with_borrow_mut(|s| s.native.take())
}
fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}
fn text_time(n: i64) -> String {
    format!("{}:{:02}:{:02}", n / 3600, n / 60 % 60, n % 60)
}
fn metric(name: &str, raw: i64, added: i64, before: Option<i64>, time: bool) -> MigrationMetric {
    let fmt = if time { text_time } else { number };
    MigrationMetric {
        name: name.into(),
        original: fmt(raw).into(),
        skip: fmt(raw - added).into(),
        added: format!("+{}", fmt(added)).into(),
        total: before
            .map_or_else(
                || {
                    match name {
                        "键位次数" => "计入键位热力图",
                        "快捷键" => "计入快捷键排行",
                        "小时明细" => "保留小时分布",
                        _ => "按应用查看",
                    }
                    .to_string()
                },
                |v| format!("{} → {}", fmt(v), fmt(v + added)),
            )
            .into(),
    }
}
fn describe(p: &Preview) -> String {
    format!(
        "{}  ·  {} 至 {}  ·  {} 天",
        p.source.label(),
        p.changes.first().map_or("", |c| &c.day),
        p.changes.last().map_or("", |c| &c.day),
        p.count()
    )
}
fn render(ui: &AppWindow, p: &Preview, report: bool) {
    let m = ui.global::<MigrationData>();
    let (o, a, b) = (&p.original, &p.added, &p.existing);
    let key = p.source == Source::KeyStats;
    let mut metrics = if key {
        vec![
            metric("按键", o.keys, a.keys, Some(b.keys), false),
            metric("左中右键", o.clicks, a.clicks, Some(b.clicks), false),
        ]
    } else {
        vec![
            metric("应用用时", o.seconds, a.seconds, Some(b.seconds), true),
            MigrationMetric {
                name: "屏幕时间".into(),
                original: "无精确值".into(),
                skip: "—".into(),
                added: "0 秒".into(),
                total: "保持不变".into(),
            },
        ]
    };
    if key {
        if o.side > 0 {
            metrics.push(metric("鼠标侧键", o.side, a.side, Some(b.side), false))
        }
        if o.scroll > 0 {
            metrics.push(metric(
                "滚轮格数",
                o.scroll,
                a.scroll,
                Some(b.scroll),
                false,
            ))
        }
        if o.mapped > 0 {
            metrics.push(metric("键位次数", o.mapped, a.mapped, None, false))
        }
        if o.shortcuts > 0 {
            metrics.push(metric("快捷键", o.shortcuts, a.shortcuts, None, false))
        }
    }
    if o.apps > 0 {
        metrics.push(metric("应用明细", o.apps, a.apps, None, false))
    }
    if o.hours > 0 {
        metrics.push(metric("小时明细", o.hours, a.hours, None, false))
    }
    m.set_metrics(model(metrics));
    m.set_source(p.source.index());
    m.set_count(p.count() as i32);
    let verb = if report { "已补入" } else { "可补入" };
    m.set_headline(
        format!(
            "{verb} {} 天，跳过 {} 天",
            p.count(),
            p.changes.len() - p.count()
        )
        .into(),
    );
    let label = if report {
        describe(p)
    } else {
        format!("{}  ·  {}", describe(p), m.get_filename())
    };
    m.set_description(label.into());
    let mut notes = p.notes.clone();
    if let Some(overlap) = p.changes.iter().find(|c| c.skip) {
        let n = p
            .changes
            .iter()
            .filter(|c| c.skip && c.reason == overlap.reason)
            .count();
        let why = if n == 1 {
            format!("{} · {}", overlap.day, overlap.reason)
        } else {
            format!("{} 等 {n} 天 · {}", overlap.day, overlap.reason)
        };
        notes.insert(0, why);
    }
    if p.count() == 0 {
        notes.push("不会写入任何记录。可在导入历史查看以往批次，或重新选择文件。".into());
    } else if key {
        notes.push("键鼠汇总按原日期计入键盘统计和报告。".into());
    } else {
        notes.push("在「屏幕使用」按日期查看 Tai 应用明细。".into());
    }
    m.set_notes(notes.join("\n").into());
    m.set_days(model(
        p.changes
            .iter()
            .rev()
            .map(|c| {
                let value = if key {
                    format!(
                        "{} 次按键，{} 次点击，{} 次侧键",
                        number(c.original.keys),
                        number(c.original.clicks),
                        number(c.original.side)
                    )
                } else {
                    format!(
                        "{} 条应用记录，{} → {}",
                        c.original.apps,
                        text_time(c.original.seconds),
                        text_time(c.added.seconds)
                    )
                };
                let value = if c.original.unknown > 0 {
                    format!("{value}，未映射键位 {} 次", number(c.original.unknown))
                } else {
                    value
                };
                let action = if c.skip {
                    "跳过"
                } else if report {
                    "已导入"
                } else {
                    "将导入"
                };
                MigrationEntry {
                    source: p.source.index(),
                    title: c.day.clone().into(),
                    detail: format!("{value}  ·  {action}  {}", c.reason).into(),
                }
            })
            .collect(),
    ));
    m.set_stage(if report { 3 } else { 1 });
}

fn path() -> Result<PathBuf, String> {
    echo_core::paths::db_path().map_err(|e| e.to_string())
}
fn record() -> Result<echo_core::config::Record, String> {
    let file = echo_core::paths::config_path().map_err(|e| e.to_string())?;
    echo_core::config::Config::load(&file)
        .map(|c| c.record)
        .map_err(|_| "无法读取本机记录规则，请检查配置文件".into())
}
fn preview_db() -> Result<Db, String> {
    let p = path()?;
    if p.exists() {
        Db::open_readonly(&p)
    } else {
        Db::open_in_memory()
    }
    .map_err(|e| e.to_string())
}
fn worker<T: Send + 'static>(
    ui: &AppWindow,
    ctx: &AppCtx,
    label: &str,
    job: impl FnOnce(&str) -> Result<T, String> + Send + std::panic::UnwindSafe + 'static,
    finish: impl FnOnce(&AppWindow, T) + Send + 'static,
) {
    let m = ui.global::<MigrationData>();
    m.set_busy(label.into());
    m.set_error("".into());
    let weak = ui.as_weak();
    ctx.pipe.enqueue(move |pipe| {
        let result = guarded(|| job(pipe));
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let m = ui.global::<MigrationData>();
            m.set_busy("".into());
            match result {
                Ok(value) => finish(&ui, value),
                Err(e) => m.set_error(e.into()),
            }
        });
    });
}
pub(crate) fn inspect(ui: &AppWindow, ctx: &AppCtx, file: PathBuf) {
    let name = display_filename(&file);
    worker(
        ui,
        ctx,
        "正在识别文件并核对本机记录…",
        move |_| {
            let data = migration::read(&file).map_err(|e| e.to_string())?;
            let preview = match &data {
                File::Echo(_) => None,
                File::External(f) => {
                    let config = record()?;
                    let preview = f
                        .preview(preview_db()?.conn(), &config)
                        .map_err(|e| e.to_string())?;
                    Some((preview, config))
                }
            };
            Ok((data, preview, name))
        },
        |ui, (file, p, name)| {
            let m = ui.global::<MigrationData>();
            m.set_status("".into());
            match (file, p) {
                (File::Echo(native), _) => {
                    STATE.with_borrow_mut(|s| {
                        s.pending = None;
                        s.native = Some(*native);
                    });
                    m.set_stage(0);
                    let data = ui.global::<SettingsData>();
                    data.set_import_name(name.into());
                    data.set_confirm_import(true);
                }
                (File::External(file), Some((p, config))) => {
                    m.set_filename(name.into());
                    render(ui, &p, false);
                    STATE.with_borrow_mut(|s| s.pending = Some((file, p, config)));
                }
                _ => m.set_error("缺少预览，请重新选择文件".into()),
            }
        },
    );
}
fn batch_list(ui: &AppWindow, ctx: &AppCtx) {
    worker(
        ui,
        ctx,
        "正在读取导入历史…",
        |_| migration::history(preview_db()?.conn()).map_err(|e| e.to_string()),
        |ui, batches| {
            let m = ui.global::<MigrationData>();
            let tz = daytime::SystemTz;
            m.set_history(model(
                batches
                    .iter()
                    .map(|b| {
                        let t = daytime::local_secs_of_day(b.created, &tz);
                        MigrationEntry {
                            source: b.preview.source.index(),
                            title: describe(&b.preview).into(),
                            detail: format!(
                                "导入于 {}  {:02}:{:02}  ·  跳过 {} 天",
                                daytime::local_date(b.created, &tz),
                                t / 3600,
                                t / 60 % 60,
                                b.preview.changes.len() - b.preview.count()
                            )
                            .into(),
                        }
                    })
                    .collect(),
            ));
            STATE.with_borrow_mut(|s| {
                s.history = batches;
                s.selected = None;
            });
            m.set_stage(2);
        },
    );
}
fn changed(ui: &AppWindow, message: String, warning: Option<String>) {
    invalidate_statistics();
    let data = ui.global::<SettingsData>();
    data.set_backup_available(true);
    data.set_delete_message("".into());
    data.set_import_failed(warning.is_some());
    let status = if let Some(w) = warning {
        format!("{message}。{w}")
    } else {
        message
    };
    data.set_import_message(status.clone().into());
    ui.global::<MigrationData>().set_status(status.into());
    refresh_after_changes(ui);
}
fn commit(ui: &AppWindow, ctx: &AppCtx) {
    let Some((file, p, config)) = STATE.with_borrow_mut(|s| s.pending.take()) else {
        return;
    };
    worker(
        ui,
        ctx,
        "正在备份并写入本机数据库…",
        move |pipe| {
            crate::maintenance::run(pipe, || {
                let backups = echo_core::paths::data_dir()
                    .map_err(|e| e.to_string())?
                    .join("backups");
                let db = Db::open(&path()?).map_err(|e| e.to_string())?;
                if config != record()? {
                    return Err("记录规则已变化，请重新选择文件核对预览".to_string());
                }
                let (id, _, p) = file
                    .apply(db.conn(), &config, &p, &backups)
                    .map_err(|e| e.to_string())?;
                Ok((id, p))
            })
        },
        |ui, ((id, p), warning)| {
            changed(
                ui,
                format!(
                    "已从 {} 导入 {} 天，已保存导入前备份",
                    p.source.label(),
                    p.count()
                ),
                warning,
            );
            render(ui, &p, true);
            STATE.with_borrow_mut(|s| s.selected = Some((id, p)));
        },
    );
    // 提交已消费快照。失败时回到文件选择，防止重试陈旧的预览。
    ui.global::<MigrationData>().set_stage(0);
}
fn undo(ui: &AppWindow, ctx: &AppCtx) {
    let Some(id) = STATE.with_borrow(|s| s.selected.as_ref().map(|v| v.0)) else {
        return;
    };
    worker(
        ui,
        ctx,
        "正在撤销该批次…",
        move |pipe| {
            crate::maintenance::run(pipe, || {
                let db = Db::open(&path()?).map_err(|e| e.to_string())?;
                migration::undo(db.conn(), id).map_err(|e| e.to_string())
            })
        },
        |ui, ((), warning)| {
            changed(ui, "已撤销此批次，其他记录保持不变".into(), warning);
            STATE.with_borrow_mut(|s| *s = State::default());
            let m = ui.global::<MigrationData>();
            m.set_history(Default::default());
            m.set_stage(0);
        },
    );
}
fn action(ui: &AppWindow, ctx: &AppCtx, action: &str) {
    let m = ui.global::<MigrationData>();
    let data = ui.global::<SettingsData>();
    if !data.get_can_start() {
        return;
    }
    m.set_error("".into());
    if action != "undo" && action != "backups" {
        m.set_status("".into())
    }
    match action {
        "pick" => {
            data.set_picking(true);
            let res = choose(crate::window::hwnd(), Pick::Import);
            data.set_picking(false);
            match res {
                Ok(Some(file)) => inspect(ui, ctx, file),
                Err(e) => m.set_error(e.into()),
                _ => {}
            }
        }
        "history" => batch_list(ui, ctx),
        "back" => match m.get_stage() {
            0 => {
                m.set_open(false);
                STATE.with_borrow_mut(|s| *s = State::default());
            }
            4 => m.set_stage(3),
            3 => batch_list(ui, ctx),
            _ => {
                STATE.with_borrow_mut(|s| *s = State::default());
                m.set_stage(0);
            }
        },
        "commit" if m.get_stage() == 1 && m.get_count() > 0 => commit(ui, ctx),
        "undo" if m.get_stage() == 4 => undo(ui, ctx),
        "backups" => data.invoke_show_backup(),
        "view" => {
            let target = STATE.with_borrow(|s| {
                s.selected
                    .as_ref()
                    .and_then(|(_, p)| Some((p.source, p.last_added()?)))
            });
            if let Some((source, day)) = target {
                let router = ui.global::<Router>();
                if source == Source::KeyStats {
                    router.invoke_go(Page::Keyboard);
                    super::super::keyboard::show_date(day);
                } else {
                    router.invoke_go(Page::Screen);
                    super::super::screen::show_date(day);
                }
            }
        }
        _ => {}
    }
}
pub(super) fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    let weak = ui.as_weak();
    ui.global::<SettingsData>().on_import_json(move || {
        if let Some(ui) = weak.upgrade()
            && ui.global::<SettingsData>().get_can_start()
        {
            ui.global::<MigrationData>().set_open(true);
        }
    });
    let (weak, ctx1) = (ui.as_weak(), ctx.clone());
    let m = ui.global::<MigrationData>();
    m.on_action(move |a| {
        if let Some(ui) = weak.upgrade() {
            action(&ui, &ctx1, a.as_str())
        }
    });
    let weak = ui.as_weak();
    m.on_show_batch(move |i| {
        if let Some(ui) = weak.upgrade() {
            STATE.with_borrow_mut(|s| {
                if let Some(b) = s.history.get(i as usize) {
                    render(&ui, &b.preview, true);
                    s.selected = Some((b.id, b.preview.clone()));
                }
            });
        }
    });
    let (weak, ctx) = (ui.as_weak(), ctx.clone());
    ui.window().on_winit_window_event(move |_, event| {
        if let WindowEvent::DroppedFile(file) = event
            && let Some(ui) = weak.upgrade()
            && ui.global::<Router>().get_current() == Page::Settings
            && ui.global::<MigrationData>().get_open()
            && ui.global::<MigrationData>().get_stage() == 0
            && ui.global::<SettingsData>().get_can_start()
        {
            inspect(&ui, &ctx, file.clone());
        }
        EventResult::Propagate
    });
}

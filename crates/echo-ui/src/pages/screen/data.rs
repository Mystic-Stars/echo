//! 屏幕使用页的后台查询线程：只读数据库查期间内的前台区间（一次查询），当前期间再合并 daemon
//! 未落盘的增量，然后在内存里算出全部图表（[`view::build`] / [`detail::build`]）。
//!
//! 线程独占自己的数据库连接；界面线程只收到整理好的纯数据。

use std::collections::{HashMap, HashSet};

use echo_core::app_display::DisplayRules;
use echo_core::daytime::{self, ConfiguredTz, DayStart};
use echo_core::ipc::LiveDelta;
use echo_core::model::{AppId, FocusSpan, TimeRange};
use echo_core::{Db, stats};

use super::detail::{self, DetailInputs, DetailView};
use super::period::Period;
use super::view::{self, Inputs, ScreenView};
use crate::ipc_client;
use crate::pages::live::Stored;
use std::rc::Rc;

pub struct Job {
    pub record: echo_core::config::Record,
    pub periodic: bool,
    pub seq: u64,
    pub period: Period,
    pub detail: Option<AppId>,
    pub day_start: DayStart,
    pub tz: ConfiguredTz,
    pub pipe_name: String,
}

/// 解码好的图标（宽、高、RGBA 非预乘）；`None` 表示没有图标或解不出来。
pub type IconPixels = Option<(u32, u32, Vec<u8>)>;

pub struct Output {
    pub history: Option<echo_core::migration::Usage>,
    /// 定时刷新遇到管道超时、落盘竞争或读库失败，保留上次的完整画面。
    pub defer: bool,
    pub seq: u64,
    pub view: ScreenView,
    pub detail: Option<DetailView>,
    /// 本次新出现的应用图标（每个应用只发一次）
    pub icons: Vec<(AppId, IconPixels)>,
}

#[derive(Clone)]
struct Baseline {
    rules: DisplayRules,
    spans: Vec<FocusSpan>,
    previous: Rc<[FocusSpan]>,
    week: Option<Vec<FocusSpan>>,
    earliest: Option<i64>,
}

#[derive(Default)]
pub struct Worker {
    db: Option<Db>,
    rules: DisplayRules,
    stored: Option<Stored<Baseline>>,
    names: HashMap<AppId, String>,
    first_seen: HashMap<AppId, i64>,
    earliest: Option<i64>,
    icons_sent: HashSet<AppId>,
}

pub use crate::clock::now_unix;

/// 把 daemon 还没落盘的区间并进来（裁剪到 `range`，跳过已经在库里的同一段）。
pub fn merge_live(spans: &mut Vec<FocusSpan>, delta: &LiveDelta, range: TimeRange) {
    // 写库会延长相邻的同一应用区间，起点相等不足以判断重复。
    let stored_end = spans.iter().map(|f| f.end_ts).max().unwrap_or(range.start);
    for f in &delta.focus {
        let Some((s, e)) = range.clip(f.start_ts, f.end_ts) else {
            continue;
        };
        let s = s.max(stored_end);
        if e > s {
            spans.push(FocusSpan {
                app_id: f.app_id,
                start_ts: s,
                end_ts: e,
            });
        }
    }
    spans.sort_by_key(|s| (s.start_ts, s.end_ts));
}

impl Worker {
    fn db(&mut self) -> Option<&Db> {
        if self.db.is_none() {
            let path = echo_core::paths::db_path().ok().filter(|p| p.exists())?;
            match Db::open_readonly(&path) {
                Ok(db) => self.db = Some(db),
                Err(e) => {
                    echo_core::log_warn!("屏幕使用：打开数据库失败：{e}");
                    return None;
                }
            }
        }
        self.db.as_ref()
    }

    pub fn run(&mut self, job: &Job) -> Output {
        let tz = job.tz;
        let start = job.day_start;
        let p = job.period;
        let now = now_unix();
        let today = daytime::logical_day(now, start, &tz);
        let current = p.contains(today);

        // 增量可能跨过换日点，历史期间也要裁剪后合并。
        let mut stored = self.stored.take();
        let db = self.db();
        let (snapshot, daemon_running, delta) = ipc_client::live_snapshot(db, &job.pipe_name);
        let now = delta.as_ref().map_or(now, |d| d.now.max(now));

        let range = TimeRange::from(daytime::days_range(p.first, p.last, start, &tz));
        let prev = p.prev();
        let mut prev_range =
            TimeRange::from(daytime::days_range(prev.first, prev.last, start, &tz));
        let previous = prev_range;
        if current {
            // 同期：上一期只比到同样的进度
            let elapsed = (now - range.start).clamp(0, prev_range.len());
            prev_range = TimeRange::new(prev_range.start, prev_range.start + elapsed);
        }

        let mut spans = Vec::new();
        let mut prev_secs = 0;
        let mut detail_spans: Option<Vec<FocusSpan>> = None;
        let detail_days = job.detail.map(|_| {
            let (f, l) = detail::daily_range(p.mode, p.first, p.last);
            stats::period::day_ranges(f, l, start, &tz)
        });

        // 日详情额外查询所在周，打开详情时不能复用只含当天的缓存。
        if job.detail.is_some()
            && p.mode == super::period::Mode::Day
            && stored
                .as_ref()
                .is_some_and(|cache| cache.value.week.is_none())
        {
            stored = None;
        }
        let queried = db.and_then(|db| {
            Stored::read(&mut stored, db, range, || {
                Self::query(db, range, previous, detail_days.as_deref(), p.mode)
            })
            .map_err(|e| echo_core::log_warn!("屏幕使用：查询失败：{e}"))
            .ok()
        });
        let defer = job.periodic
            && ((daemon_running && delta.is_none())
                || (db.is_some() && (snapshot.is_none() || queried.is_none())));
        let mut history = (!job.periodic).then(|| {
            db.and_then(|db| {
                echo_core::migration::usage(db.conn(), p.first, p.last, &job.record)
                    .map_err(|e| echo_core::log_warn!("Tai 历史查询失败：{e}"))
                    .ok()
            })
            .unwrap_or_default()
        });
        drop(snapshot);
        if let Some(usage) = &mut history {
            super::super::archive::fill_icons(usage)
        }
        if let Some(base) = queried {
            if self.rules != base.rules {
                self.names.clear();
                self.first_seen.clear();
                self.rules = base.rules;
            }
            self.stored = stored;
            self.earliest = base.earliest;
            spans = base.spans;
            prev_secs = base
                .previous
                .iter()
                .map(|f| prev_range.overlap(f.start_ts, f.end_ts))
                .sum();
            detail_spans = base.week;
        } else {
            self.db = None;
        }
        if let Some(d) = &delta {
            merge_live(&mut spans, d, range);
            prev_secs += d.focus_secs_in(prev_range);
            if let (Some(ds), Some(days)) = (detail_spans.as_mut(), detail_days.as_deref())
                && let (Some(a), Some(b)) = (days.first(), days.last())
            {
                merge_live(ds, d, TimeRange::new(a.1.start, b.1.end));
            }
        }

        self.rules.project_spans(&mut spans);
        if let Some(week) = &mut detail_spans {
            self.rules.project_spans(week);
        }
        let ids: Vec<AppId> = view::usage(&spans).iter().map(|a| a.app_id).collect();
        let mut want = ids.clone();
        want.extend(job.detail);
        self.load_names(&want);

        let view = view::build(&Inputs {
            period: p,
            today,
            now,
            day_start: start,
            tz: &tz,
            spans: &spans,
            prev_secs,
            earliest: self.earliest,
            names: &self.names,
        });

        let detail = job.detail.map(|app_id| {
            let days = detail_days.as_deref().unwrap_or_default();
            let daily = detail::per_day(detail_spans.as_deref().unwrap_or(&spans), app_id, days);
            detail::build(&DetailInputs {
                app_id,
                mode: p.mode,
                today,
                day_start: start,
                tz: &tz,
                spans: &spans,
                period_total: view.total_secs,
                daily: &daily,
                first_seen: self.first_seen.get(&app_id).copied(),
                names: &self.names,
            })
        });

        let icons = self.load_icons(&want);
        Output {
            history,
            defer,
            seq: job.seq,
            view,
            detail,
            icons,
        }
    }

    /// 期间内的区间、对比期间的秒数、（日视图打开详情时）所在那一周的区间。
    fn query(
        db: &Db,
        range: TimeRange,
        prev_range: TimeRange,
        detail_days: Option<&[(time::Date, TimeRange)]>,
        mode: super::period::Mode,
    ) -> echo_core::db::Result<Baseline> {
        let conn = db.conn();
        let spans = stats::focus_spans(conn, range)?;
        let previous = stats::focus_spans(conn, prev_range)?.into();
        let week = match detail_days {
            Some(days) if mode == super::period::Mode::Day => match (days.first(), days.last()) {
                (Some(a), Some(b)) => Some(stats::focus_spans(
                    conn,
                    TimeRange::new(a.1.start, b.1.end),
                )?),
                _ => None,
            },
            _ => None,
        };
        let earliest = stats::together::earliest_record(conn)?;
        Ok(Baseline {
            rules: DisplayRules::read(conn)?,
            spans,
            previous,
            week,
            earliest,
        })
    }

    /// 有不认识的应用 id 时重新读一次应用表（不含图标，很快）。
    fn load_names(&mut self, ids: &[AppId]) {
        if ids.iter().all(|id| self.names.contains_key(id)) && !self.names.is_empty() {
            return;
        }
        let Some(db) = self.db() else { return };
        match db.apps() {
            Ok(apps) => {
                self.names = apps
                    .iter()
                    .map(|a| (a.id, self.rules.label(a).to_string()))
                    .collect();
                self.first_seen.clear();
                for app in apps.iter().filter(|a| !a.excluded) {
                    self.first_seen
                        .entry(self.rules.primary(app.id))
                        .and_modify(|first| *first = (*first).min(app.first_seen))
                        .or_insert(app.first_seen);
                }
            }
            Err(e) => echo_core::log_warn!("屏幕使用：读取应用列表失败：{e}"),
        }
    }

    fn load_icons(&mut self, ids: &[AppId]) -> Vec<(AppId, IconPixels)> {
        let ids: Vec<AppId> = ids
            .iter()
            .copied()
            .filter(|id| !self.icons_sent.contains(id))
            .collect();
        if ids.is_empty() {
            return Vec::new();
        }
        let Some(db) = self.db() else {
            return Vec::new();
        };
        let out: Vec<(AppId, IconPixels)> = ids
            .into_iter()
            .map(|id| {
                let px = db
                    .app_icon(id)
                    .ok()
                    .flatten()
                    .and_then(|png| super::png::decode_rgba(&png));
                (id, px)
            })
            .collect();
        self.icons_sent.extend(out.iter().map(|(id, _)| *id));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_history_and_live_tail_share_one_trend_and_detail() {
        use super::super::{charts, period::Mode};
        use echo_core::daytime::FixedOffset;
        use echo_core::model::NewApp;
        let db = Db::open_in_memory().unwrap();
        let register = |path: &str| {
            let id = db
                .ensure_app(
                    &NewApp {
                        exe_path: path.into(),
                        exe_name: "java.exe".into(),
                        ..Default::default()
                    },
                    1,
                )
                .unwrap();
            db.app(id).unwrap().unwrap()
        };
        let a = register("a/java.exe");
        let b = register("b/java.exe");
        let c = register("c/java.exe");
        DisplayRules::default().save(&db, &a, "MC", &[&b]).unwrap();
        let rules = DisplayRules::read(db.conn()).unwrap();
        let tz = FixedOffset(0);
        let start = DayStart::default();
        let today = time::Date::from_ordinal_date(2026, 7).unwrap();
        let p = Period::containing(Mode::Week, today);
        let days = view::day_ranges(&p, start, &tz);
        let t = days[0].1.start;
        let u = days[1].1.start;
        let span = |app_id, start_ts, end_ts| FocusSpan {
            app_id,
            start_ts,
            end_ts,
        };
        let mut spans = vec![
            span(a.id, t, t + 60),
            span(c.id, t + 60, t + 120),
            span(b.id, u, u + 60),
        ];
        let delta = LiveDelta {
            focus: vec![span(b.id, u, u + 120)],
            ..Default::default()
        };
        merge_live(&mut spans, &delta, TimeRange::new(t, u + 120));
        rules.project_spans(&mut spans);
        let names = HashMap::from([(a.id, rules.label(&a).to_string())]);
        let v = view::build(&Inputs {
            period: p,
            today,
            now: days[2].1.start,
            day_start: start,
            tz: &tz,
            spans: &spans,
            prev_secs: 0,
            earliest: Some(t),
            names: &names,
        });
        assert_eq!(v.total_secs, 240);
        assert_eq!(v.apps.len(), 2);
        let row = &v.apps[0];
        assert_eq!(row.name, "MC");
        assert_eq!(row.secs, 180);
        assert_eq!(row.share, 0.75);
        assert_eq!(row.trend, charts::trend_path(&[60, 120, 0], 7));
        let daily = detail::per_day(&spans, a.id, &days);
        assert_eq!((daily[0].1, daily[1].1), (60, 120));
    }

    #[test]
    fn merged_row_does_not_duplicate_the_live_tail() {
        let span = |start_ts, end_ts| FocusSpan {
            app_id: 1,
            start_ts,
            end_ts,
        };
        let mut rows = vec![span(0, 120)];
        let delta = LiveDelta {
            focus: vec![span(60, 135)],
            ..Default::default()
        };
        merge_live(&mut rows, &delta, TimeRange::new(0, 200));
        assert_eq!(rows, vec![span(0, 120), span(120, 135)]);
    }
}

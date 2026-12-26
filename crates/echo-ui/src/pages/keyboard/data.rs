//! 键盘统计页的后台查询线程：只读数据库查所选期间的汇总，再通过管道向 daemon 要未落盘的增量并合并。
//!
//! 跑在专用线程上（数据库连接也归它所有），界面线程不会被查询或管道超时卡住。

use std::collections::HashMap;

use echo_core::daytime::{self, ConfiguredTz, DayStart, TimeZone};
use echo_core::ipc::LiveDelta;
use echo_core::model::TimeRange;
use echo_core::stats::{self, KeyboardSummary, MouseSummary};
use echo_core::{Db, stats::keyboard::to_heat};
use time::Date;

use super::view::{self, KeyboardView, Period};
use crate::ipc_client;
use crate::pages::live::Stored;

/// 一次刷新请求（界面线程发出）。
pub struct Job {
    pub anchor: Option<Date>,
    pub record: echo_core::config::Record,
    pub layout: echo_core::config::KeyboardLayout,
    pub periodic: bool,
    pub period: Period,
    pub day_start: DayStart,
    pub tz: ConfiguredTz,
    pub pipe_name: String,
}

pub struct Output {
    pub past: bool,
    pub archive: Option<(Date, Date, echo_core::migration::HistoricalInput)>,
    /// 定时刷新遇到管道超时、落盘竞争或读库失败，保留上次的完整画面。
    pub defer: bool,
    pub period: Period,
    pub layout: echo_core::config::KeyboardLayout,
    pub view: KeyboardView,
}

#[derive(Default)]
pub struct Worker {
    db: Option<Db>,
    stored: Option<Stored<KeyboardSummary>>,
}

use crate::clock::now_unix;

/// 期间的首尾逻辑日（周从周一开始；周、月包含今天之后的日子，没有数据而已）。
pub fn period_days(period: Period, today: Date) -> (Date, Date) {
    match period {
        Period::Today => (today, today),
        Period::Week => {
            let days = daytime::week_days(today);
            (days[0], days[6])
        }
        Period::Month => daytime::month_bounds(today),
    }
}

fn empty_summary(range: TimeRange) -> KeyboardSummary {
    KeyboardSummary {
        imported: Default::default(),
        range,
        total_keys: 0,
        keys: Vec::new(),
        shortcuts: Vec::new(),
        hourly: [0; 24],
        mouse: MouseSummary::default(),
    }
}

/// 把 daemon 内存里还没落盘的部分合并进汇总。
pub fn merge_delta(
    s: &mut KeyboardSummary,
    d: &LiveDelta,
    first: Date,
    last: Date,
    tz: &dyn TimeZone,
) {
    let range = s.range;
    let input = d.input_in(range);
    s.total_keys += input.keys;
    s.mouse.lclick += input.lclick;
    s.mouse.rclick += input.rclick;
    s.mouse.mclick += input.mclick;
    s.mouse.scroll += input.scroll;
    s.mouse.mouse_mm += input.mouse_mm;

    let in_range: Vec<_> = d
        .key_hours
        .iter()
        .filter(|k| range.contains(k.hour_ts) && k.count > 0)
        .collect();
    if !in_range.is_empty() {
        let mut counts: HashMap<u16, i64> = s.keys.iter().map(|k| (k.vk, k.count)).collect();
        for k in &in_range {
            *counts.entry(k.vk).or_default() += k.count;
            s.hourly[usize::from(daytime::local_hour(k.hour_ts, tz))] += k.count;
        }
        let mut list: Vec<(u16, i64)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        s.keys = to_heat(&list);
    }

    let mut added = false;
    for sc in &d.shortcuts {
        let Some(day) = daytime::parse_day_key(&sc.day) else {
            continue;
        };
        if day < first || day > last || sc.count <= 0 {
            continue;
        }
        added = true;
        match s.shortcuts.iter_mut().find(|(c, _)| *c == sc.combo) {
            Some(row) => row.1 += sc.count,
            None => s.shortcuts.push((sc.combo.clone(), sc.count)),
        }
    }
    if added {
        s.shortcuts
            .sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    }
}

impl Worker {
    fn db(&mut self) -> Option<&Db> {
        if self.db.is_none() {
            let path = echo_core::paths::db_path().ok().filter(|p| p.exists())?;
            match Db::open_readonly(&path) {
                Ok(db) => self.db = Some(db),
                Err(e) => {
                    echo_core::log_warn!("键盘统计：打开数据库失败：{e}");
                    return None;
                }
            }
        }
        self.db.as_ref()
    }

    pub fn run(&mut self, job: &Job) -> Output {
        let tz = job.tz;
        let start = job.day_start;

        let mut stored = self.stored.take();
        let db = self.db();
        let (snapshot, daemon_running, delta) = ipc_client::live_snapshot(db, &job.pipe_name);
        let now = delta.as_ref().map_or_else(now_unix, |d| {
            // 模拟日期时不用 daemon 的实时时间顶替
            if crate::clock::simulated() {
                now_unix()
            } else {
                d.now.max(now_unix())
            }
        });
        let today = daytime::logical_day(now, start, &tz);
        let (first, last) = period_days(job.period, job.anchor.unwrap_or(today));

        let range = TimeRange::from(daytime::days_range(first, last, start, &tz));
        let queried = db.and_then(|db| {
            Stored::read(&mut stored, db, range, || {
                stats::keyboard_summary(db.conn(), first, last, start, &tz)
            })
            .map_err(|e| echo_core::log_warn!("键盘统计：查询失败：{e}"))
            .ok()
        });
        let defer = job.periodic
            && ((daemon_running && delta.is_none())
                || (db.is_some() && (snapshot.is_none() || queried.is_none())));
        let icons = if !job.periodic
            && let (Some(db), Some(k)) = (db, &queried)
        {
            echo_core::migration::app_icons(db.conn(), &k.imported.apps).unwrap_or_default()
        } else {
            Default::default()
        };
        drop(snapshot);
        self.stored = stored;
        let mut summary = queried.unwrap_or_else(|| empty_summary(range));
        if let Some(d) = &delta {
            merge_delta(&mut summary, d, first, last, &tz);
        }

        summary.imported.icons = icons;
        let mut view = view::build(job.period, job.layout, today, first, last, &summary);
        let past = last < today;
        if past {
            view.range_label = if first == last {
                first.to_string()
            } else {
                format!("{first} – {last}")
            };
            for text in [
                &mut view.keys_line,
                &mut view.mouse.clicks_line,
                &mut view.mouse.scroll_line,
                &mut view.mouse.distance_line,
            ] {
                *text = text
                    .replace("今天", "这天")
                    .replace("本周", "这周")
                    .replace("这个月", "该月");
            }
        }
        summary
            .imported
            .apps
            .retain(|_, a| !job.record.is_excluded(&a.name));
        Output {
            past,
            archive: (!job.periodic).then_some((first, last, summary.imported)),
            defer,
            period: job.period,
            layout: job.layout,
            view,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::daytime::FixedOffset;
    use echo_core::model::{
        FlushBatch, InputCounts, InputMinute, KeyHourCount, NewApp, ShortcutCount,
    };
    use time::macros::date;

    #[test]
    fn cached_counts_are_replaced_exactly_once_on_flush() {
        let path =
            std::env::temp_dir().join(format!("echo-live-keyboard-{}.db", std::process::id()));
        let mut writer = Db::open(&path).unwrap();
        let app_id = writer
            .ensure_app(
                &NewApp {
                    exe_path: r"C:\Example.exe".into(),
                    exe_name: "Example.exe".into(),
                    display_name: None,
                    icon: None,
                },
                0,
            )
            .unwrap();
        let reader = Db::open_readonly(&path).unwrap();
        let batch = FlushBatch {
            input: vec![InputMinute {
                minute_ts: 36_000,
                app_id,
                counts: InputCounts {
                    keys: 7,
                    lclick: 2,
                    scroll: 3,
                    mouse_mm: 100,
                    ..Default::default()
                },
            }],
            key_hours: vec![KeyHourCount {
                hour_ts: 36_000,
                vk: 65,
                count: 7,
            }],
            shortcuts: vec![ShortcutCount {
                day: "1970-01-01".into(),
                combo: "Ctrl+A".into(),
                count: 2,
            }],
            ..Default::default()
        };
        let live = LiveDelta {
            input: batch.input.clone(),
            key_hours: batch.key_hours.clone(),
            shortcuts: batch.shortcuts.clone(),
            ..Default::default()
        };
        let day = date!(1970 - 01 - 01);
        let start = DayStart { hour: 0, minute: 0 };
        let tz = FixedOffset(0);
        let range = TimeRange::from(daytime::day_range(day, start, &tz));
        let mut stored = None;
        let mut queries = 0;
        let mut read = |delta: &LiveDelta| {
            let (_tx, _) = reader.snapshot_with(|| ()).unwrap();
            let mut summary = Stored::read(&mut stored, &reader, range, || {
                queries += 1;
                stats::keyboard_summary(reader.conn(), day, day, start, &tz)
            })
            .unwrap();
            merge_delta(&mut summary, delta, day, day, &tz);
            summary
        };
        let initial = read(&live);
        assert_eq!(initial.total_keys, 7);
        assert_eq!(initial.keys[0].count, 7);
        assert_eq!(initial.hourly[10], 7);
        assert_eq!(initial.shortcuts[0].1, 2);
        assert_eq!(initial.mouse.lclick, 2);
        assert_eq!(read(&live), initial);
        writer.write_batch(&batch).unwrap();
        assert_eq!(read(&LiveDelta::default()), initial);
        assert_eq!(read(&live).total_keys, 14);
        assert_eq!(queries, 2);
        drop(reader);
        drop(writer);
        std::fs::remove_file(path).unwrap();
    }
}

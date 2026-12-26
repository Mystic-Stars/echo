use super::*;
use crate::db::Result as DbResult;
use crate::{
    daytime::{DayStart, TimeZone, day_key},
    model::TimeRange,
};
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeMap;

// 旧库只读打开时不做写入迁移。
pub(super) fn available(c: &Connection) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='import_day')",
        [],
        |r| r.get(0),
    )
}
fn decode(s: String) -> rusqlite::Result<Day> {
    serde_json::from_str(&s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}
pub(super) fn stored(c: &Connection, kind: &str, date: &str) -> rusqlite::Result<Option<Day>> {
    c.prepare_cached("SELECT payload FROM import_day WHERE kind=?1 AND day=?2")?
        .query_row([kind, date], |r| decode(r.get(0)?))
        .optional()
}
pub(super) fn native_input(c: &Connection, range: TimeRange, day: &str) -> rusqlite::Result<bool> {
    c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM input_minute WHERE minute_ts>=?1 AND minute_ts<?2)
        OR EXISTS(SELECT 1 FROM key_hour WHERE hour_ts>=?1 AND hour_ts<?2)
        OR EXISTS(SELECT 1 FROM shortcut_day WHERE day=?3)",
    )?
    .query_row(rusqlite::params![range.start, range.end, day], |r| r.get(0))
}
fn visit(
    c: &Connection,
    kind: &str,
    first: Date,
    last: Date,
    mut each: impl FnMut(String, i64, Day) -> DbResult<()>,
) -> DbResult<()> {
    if !available(c)? {
        return Ok(());
    }
    let mut stmt=c.prepare_cached("SELECT day,batch,payload FROM import_day WHERE kind=?1 AND day BETWEEN ?2 AND ?3 ORDER BY day")?;
    let mut rows = stmt.query(rusqlite::params![kind, day_key(first), day_key(last)])?;
    while let Some(r) = rows.next()? {
        each(r.get(0)?, r.get(1)?, decode(r.get(2)?)?)?
    }
    Ok(())
}
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HistoricalInput {
    pub icons: BTreeMap<String, Vec<u8>>,
    pub days: usize,
    pub partial: usize,
    pub hidden: usize,
    pub input: InputCounts,
    pub side: i64,
    pub mouse_units: f64,
    pub scroll_units: f64,
    pub unknown: i64,
    pub hours: [i64; 24],
    pub keys: BTreeMap<u16, i64>,
    pub shortcuts: BTreeMap<String, i64>,
    pub apps: BTreeMap<String, App>,
    pub daily: BTreeMap<String, i64>,
}
impl HistoricalInput {
    pub fn merged_keys(&self, counts: Vec<(u16, i64)>) -> Vec<(u16, i64)> {
        combine(counts, &self.keys)
    }
    pub fn merged_shortcuts(&self, counts: Vec<(String, i64)>) -> Vec<(String, i64)> {
        combine(counts, &self.shortcuts)
    }
}
fn combine<T: Ord + Clone>(counts: Vec<(T, i64)>, extra: &BTreeMap<T, i64>) -> Vec<(T, i64)> {
    if extra.is_empty() {
        return counts;
    }
    let mut m = extra.clone();
    for (k, n) in counts {
        *m.entry(k).or_default() += n
    }
    let mut v: Vec<_> = m.into_iter().collect();
    v.sort_by_key(|r| std::cmp::Reverse(r.1));
    v
}
pub fn keyboard(
    c: &Connection,
    first: Date,
    last: Date,
    start: DayStart,
    tz: &dyn TimeZone,
) -> DbResult<HistoricalInput> {
    let mut out = HistoricalInput::default();
    visit(c, "input", first, last, |key, batch, d| {
        let Some(date) = daytime::parse_day_key(&key) else {
            return Ok(());
        };
        // 之后采集或恢复了原生数据时仍保持本机优先。
        if native_input(c, daytime::day_range(date, start, tz).into(), &key)? {
            out.hidden += 1;
            return Ok(());
        }
        out.days += 1;
        out.daily.insert(key, d.input.keys);
        out.input.add(&d.input);
        out.side += d.side_back + d.side_forward;
        out.mouse_units += d.mouse_units;
        out.scroll_units += d.scroll_units;
        out.unknown += d.unknown;
        if d.hours.is_empty() && d.input.keys > 0 {
            out.partial += 1
        }
        for (h, v) in d.hours {
            out.hours[h as usize] += v[0]
        }
        for (k, n) in d.keys {
            *out.keys.entry(k).or_default() += n
        }
        for (k, n) in d.shortcuts {
            *out.shortcuts.entry(k).or_default() += n
        }
        for mut a in d.apps {
            a.batch = batch;
            out.apps
                .entry(a.identity())
                .and_modify(|old| old.counts.add(&a.counts))
                .or_insert(a);
        }
        Ok(())
    })?;
    Ok(out)
}
#[derive(Default, Debug, Clone)]
pub struct Usage {
    pub apps: Vec<App>,
    pub daily: BTreeMap<String, i64>,
    pub sources: Vec<Source>,
    pub icons: BTreeMap<String, Vec<u8>>,
}
pub fn usage(c: &Connection, first: Date, last: Date, record: &Record) -> DbResult<Usage> {
    let mut out = Usage::default();
    let mut apps = BTreeMap::<String, App>::new();
    let mut batches = std::collections::BTreeSet::new();
    visit(c, "usage", first, last, |key, batch, d| {
        batches.insert(batch);
        for mut a in d.apps.into_iter().filter(|a| !a.excluded(record)) {
            a.batch = batch;
            *out.daily.entry(key.clone()).or_default() += a.seconds;
            apps.entry(a.identity())
                .and_modify(|old| {
                    old.seconds += a.seconds;
                    for (&h, &s) in &a.hours {
                        *old.hours.entry(h).or_default() += s
                    }
                })
                .or_insert(a);
        }
        Ok(())
    })?;
    if apps.is_empty() {
        return Ok(out);
    }
    for id in batches {
        let source: String =
            c.query_row("SELECT source FROM import_batch WHERE id=?1", [id], |r| {
                r.get(0)
            })?;
        if let Some(s) = Source::from_code(&source)
            && !out.sources.contains(&s)
        {
            out.sources.push(s)
        }
    }
    out.icons.extend(app_icons(c, &apps)?);
    out.apps = apps.into_values().collect();
    out.apps.sort_by_key(|a| std::cmp::Reverse(a.seconds));
    Ok(out)
}
pub fn calendar(c: &Connection) -> DbResult<Option<Date>> {
    if !available(c)? {
        return Ok(None);
    }
    let first: Option<String> = c.query_row(
        "SELECT min(day) FROM import_day WHERE kind='input'",
        [],
        |r| r.get(0),
    )?;
    Ok(first.as_deref().and_then(daytime::parse_day_key))
}

/// Exact path first. A bare process name is safe to associate only when unique on this machine.
pub fn app_icons(
    c: &Connection,
    apps: &BTreeMap<String, App>,
) -> DbResult<BTreeMap<String, Vec<u8>>> {
    let mut icons = BTreeMap::new();
    if apps.is_empty() {
        return Ok(icons);
    }
    let mut stmt =
        c.prepare("SELECT exe_path,exe_name,icon FROM app WHERE excluded=0 AND icon IS NOT NULL")?;
    let mut rows = stmt.query([])?;
    let mut by_name = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let path = row.get::<_, String>(0)?.replace('/', "\\").to_lowercase();
        let name = row.get::<_, String>(1)?.to_lowercase();
        if !apps.contains_key(&path) && !apps.contains_key(&name) {
            continue;
        }
        let png = row.get::<_, Option<Vec<u8>>>(2)?;
        if apps.contains_key(&path)
            && let Some(bytes) = &png
        {
            icons.insert(path, bytes.clone());
        }
        if apps.contains_key(&name) {
            by_name.entry(name).and_modify(|v| *v = None).or_insert(png);
        }
    }
    for (name, png) in by_name {
        if let Some(png) = png {
            icons.insert(name, png);
        }
    }
    let mut icon = c.prepare_cached("SELECT png FROM import_icon WHERE batch=?1 AND app=?2")?;
    for (key, app) in apps {
        if !icons.contains_key(key)
            && let Some(png) = icon
                .query_row(rusqlite::params![app.batch, key], |row| row.get(0))
                .optional()?
        {
            icons.insert(key.clone(), png);
        }
    }
    Ok(icons)
}

/// 仅缓存用户所选本机程序的图标，随导入批次一起撤销。
pub fn link_icon(c: &Connection, batch: i64, key: &str, png: &[u8]) -> DbResult<()> {
    c.execute(
        "INSERT OR REPLACE INTO import_icon(batch,app,png) VALUES(?1,?2,?3)",
        rusqlite::params![batch, key, png],
    )?;
    Ok(())
}

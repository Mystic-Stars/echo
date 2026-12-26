use super::*;
use crate::{model::TimeRange, stats};
use rusqlite::{Connection, Transaction, params};
use std::path::PathBuf;

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub keys: i64,
    pub clicks: i64,
    pub side: i64,
    pub seconds: i64,
    pub scroll: i64,
    pub shortcuts: i64,
    pub mapped: i64,
    pub apps: i64,
    pub hours: i64,
    pub unknown: i64,
}
impl Summary {
    fn from(d: &Day) -> Self {
        Self {
            unknown: d.unknown,
            keys: d.input.keys,
            clicks: d.input.clicks(),
            side: d.side_forward + d.side_back,
            scroll: d.input.scroll,
            seconds: d.apps.iter().map(|a| a.seconds).sum(),
            shortcuts: d.shortcuts.values().sum(),
            mapped: d.keys.values().sum(),
            apps: d.apps.len() as i64,
            hours: (d.hours.len() + d.apps.iter().map(|a| a.hours.len()).sum::<usize>()) as i64,
        }
    }
    fn add(&mut self, s: &Self) {
        self.unknown += s.unknown;
        self.keys += s.keys;
        self.clicks += s.clicks;
        self.side += s.side;
        self.seconds += s.seconds;
        self.scroll += s.scroll;
        self.shortcuts += s.shortcuts;
        self.mapped += s.mapped;
        self.apps += s.apps;
        self.hours += s.hours;
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub day: String,
    pub original: Summary,
    pub added: Summary,
    pub reason: String,
    pub skip: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    pub source: Source,
    pub original: Summary,
    pub added: Summary,
    pub existing: Summary,
    pub changes: Vec<Change>,
    pub notes: Vec<String>,
}
impl Preview {
    pub fn count(&self) -> usize {
        self.changes.iter().filter(|c| !c.skip).count()
    }
    pub fn last_added(&self) -> Option<Date> {
        self.changes
            .iter()
            .rev()
            .find(|c| !c.skip)
            .and_then(|c| daytime::parse_day_key(&c.day))
    }
}

pub struct Batch {
    pub id: i64,
    pub created: i64,
    pub preview: Preview,
}
fn decode<T: serde::de::DeserializeOwned>(data: String) -> rusqlite::Result<T> {
    serde_json::from_str(&data).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}
pub fn history(c: &Connection) -> Result<Vec<Batch>> {
    if !super::query::available(c)? {
        return Ok(vec![]);
    }
    let mut stmt = c.prepare("SELECT id,created,report FROM import_batch ORDER BY id DESC")?;
    let batches = stmt.query_map([], |r| {
        Ok(Batch {
            id: r.get(0)?,
            created: r.get(1)?,
            preview: decode(r.get(2)?)?,
        })
    })?;
    Ok(batches.collect::<rusqlite::Result<_>>()?)
}

fn filtered(d: &mut Day, r: &Record) {
    d.apps.retain(|a| !a.excluded(r));
    d.shortcuts.retain(|k, _| r.shortcuts.contains(k));
}

impl FileData {
    pub fn preview(&self, c: &Connection, record: &Record) -> Result<Preview> {
        let tx = c.unchecked_transaction()?;
        let preview = self.compare(&tx, record)?;
        tx.commit()?;
        Ok(preview)
    }
    fn compare(&self, c: &Connection, r: &Record) -> Result<Preview> {
        let mut p = Preview {
            source: self.source,
            original: Summary::default(),
            added: Summary::default(),
            existing: Summary::default(),
            changes: vec![],
            notes: self.notes.clone(),
        };
        let input = self.source == Source::KeyStats;
        let start = r.day_start();
        let tz = r.time_zone();
        let available = super::query::available(c)?;
        let mut incomplete_hours = 0;
        let mut incomplete_keys = 0;
        let mut movement = 0.0;
        let mut scroll = 0.0;
        let mut filtered_apps = 0;
        let mut filtered_combos = 0;
        for (key, d) in &self.days {
            let day = date(key)?;
            let range = TimeRange::from(daytime::day_range(day, start, &tz));
            let mut original = Summary::from(d);
            let clipped = self.clipped.get(key).copied().unwrap_or_default();
            original.seconds += clipped;
            p.original.add(&original);
            let mut clean = d.clone();
            filtered(&mut clean, r);
            let removed = d.apps.len() - clean.apps.len();
            let combos = d.shortcuts.len() - clean.shortcuts.len();
            filtered_apps += removed;
            filtered_combos += combos;
            let mut reason = String::new();
            let previous = if available {
                super::query::stored(c, self.source.kind(), key)?
            } else {
                None
            };
            let native = if input {
                let n = stats::input_totals(c, range)?;
                p.existing.keys += n.keys;
                p.existing.clicks += n.clicks();
                p.existing.scroll += n.scroll;
                super::query::native_input(c, range, key)?
            } else {
                let mut stmt = c.prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM focus_span WHERE start_ts < ?2 AND end_ts > ?1)",
                )?;
                stmt.query_row([range.start, range.end], |r| r.get::<_, bool>(0))?
            };
            if let Some(old) = previous {
                if !input || !native {
                    p.existing.add(&Summary::from(&old))
                }
                reason = if old == clean {
                    "已导入相同记录"
                } else {
                    "已有同类导入记录，保留原批次"
                }
                .into();
            } else if native {
                reason = "保留 Echo 本机记录".into()
            } else if clean.all_empty() {
                reason = "均在记录范围外".into()
            }
            let skip = !reason.is_empty();
            let added = if skip {
                Summary::default()
            } else {
                Summary::from(&clean)
            };
            if !skip {
                if input && d.input.keys > 0 && d.hours.is_empty() {
                    incomplete_hours += 1;
                }
                if input && original.mapped + original.unknown != original.keys {
                    incomplete_keys += 1;
                }
                movement += clean.mouse_units;
                scroll += clean.scroll_units;
            }
            if !skip && (removed > 0 || combos > 0) {
                reason = format!("按名单跳过 {removed} 个应用、{combos} 种快捷键")
            }
            if !skip {
                let mut reasons = Vec::new();
                if !reason.is_empty() {
                    reasons.push(reason);
                }
                if clipped > 0 {
                    reasons.push(format!("重复汇总超限，扣除 {clipped} 秒"))
                }
                if let Some(n) = self.incomplete.get(key) {
                    reasons.push(format!("{n} 个应用的小时合计不符，保留日汇总"))
                }
                if input && d.input.keys > 0 && d.hours.is_empty() {
                    reasons.push("仅有每日汇总".to_owned())
                }
                reason = reasons.join("，");
            }
            p.added.add(&added);
            p.changes.push(Change {
                day: key.clone(),
                original,
                added,
                reason,
                skip,
            });
        }
        if input && p.count() > 0 {
            if incomplete_hours > 0 {
                p.notes.insert(
                    0,
                    format!("新增记录中有 {incomplete_hours} 天缺少完整小时数据，按日汇总。"),
                );
            }
            if start.secs() != 0 {
                p.notes.push(format!(
                    "保留 KeyStats 的原始日期，不按 Echo 的 {:02}:{:02} 换日时间拆分。",
                    start.hour, start.minute
                ));
            }
            if p.added.unknown > 0 {
                p.notes.push(format!(
                    "{} 次按键无法映射到键位，仍保留在来源总数里。",
                    p.added.unknown
                ));
            }
            if incomplete_keys > 0 {
                p.notes.push(format!(
                    "{incomplete_keys} 天的键位明细与按键总数不符，总数按原文件保留。"
                ));
            }
            if p.added.side > 0 {
                p.notes
                    .push("鼠标侧键单独显示，不计入左、中、右键点击。".into());
            }
            if movement > 0.0 {
                p.notes.push(format!(
                    "鼠标移动量 {movement:.1} 保留原始单位，不计入实际里程。"
                ));
            }
            if scroll > 0.0 {
                p.notes.push(format!(
                    "源滚动量 {scroll:.1}，仅 Windows 的整数滚轮格数计入 Echo。"
                ));
            }
            if r.allowlist_enabled || !r.excluded_apps.is_empty() {
                p.notes.push(
                    "名单仅筛选应用明细。全局按键和点击合计无法按应用拆分，包含原文件的全部应用。"
                        .into(),
                );
            }
        }
        if filtered_apps + filtered_combos > 0 {
            p.notes.push(format!(
                "按本机规则排除 {filtered_apps} 条应用明细、{filtered_combos} 条快捷键明细。"
            ))
        }
        Ok(p)
    }
    pub fn apply(
        self,
        c: &Connection,
        r: &Record,
        preview: &Preview,
        dir: &Path,
    ) -> Result<(i64, PathBuf, Preview)> {
        check(preview.count() > 0, "没有可新增的记录")?;
        let (tx, path) = crate::import::backup_transaction(c, dir)?;
        let mut actual = self.compare(&tx, r)?;
        // 后台落盘可能使已跳过的本机计数增长。只要逐日决策和新增量完全不变，
        // 就按提交快照更新对照列，避免每次点击确认都与正在采集的当天冲突。
        check(
            actual.source == preview.source
                && actual.changes == preview.changes
                && actual.notes == preview.notes,
            "本机统计或记录规则已变化，请重新预览后再导入",
        )?;
        if actual.existing != preview.existing {
            actual.notes.push(
                "预览期间本机统计已更新，报告采用写入前的最新数值。新增范围与数量保持不变。".into(),
            );
        }
        let id = self.write(&tx, r, &actual)?;
        tx.commit()?;
        Ok((id, path, actual))
    }
    fn write(mut self, tx: &Transaction, r: &Record, p: &Preview) -> Result<i64> {
        tx.execute(
            "INSERT INTO import_batch(source,created,report) VALUES (?1,?2,?3)",
            params![
                self.source.code(),
                time::OffsetDateTime::now_utc().unix_timestamp(),
                serde_json::to_string(p)?
            ],
        )?;
        let batch = tx.last_insert_rowid();
        let mut insert =
            tx.prepare("INSERT INTO import_day(kind,day,batch,payload) VALUES (?1,?2,?3,?4)")?;
        for change in p.changes.iter().filter(|c| !c.skip) {
            let mut d = self
                .days
                .remove(&change.day)
                .ok_or_else(|| invalid("预览已失效"))?;
            filtered(&mut d, r);
            for a in &d.apps {
                let key = a.identity();
                if let Some(png) = self.icons.remove(&key) {
                    tx.execute(
                        "INSERT INTO import_icon(batch,app,png) VALUES (?1,?2,?3)",
                        params![batch, key, png],
                    )?;
                }
            }
            insert.execute(params![
                self.source.kind(),
                change.day,
                batch,
                serde_json::to_string(&d)?
            ])?;
        }
        Ok(batch)
    }
}

pub fn undo(c: &Connection, id: i64) -> Result<()> {
    let tx = c.unchecked_transaction()?;
    check(
        tx.execute("DELETE FROM import_batch WHERE id=?1", [id])? == 1,
        "该批次已撤销，请刷新导入历史",
    )?;
    tx.commit()?;
    Ok(())
}

// Echo JSON 跨设备导入时重算本机冲突，不信任备份中旧的预览、主键或图片。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivedDay {
    batch: i64,
    kind: String,
    day: String,
    payload: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchivedBatch {
    id: i64,
    source: String,
    created: i64,
    report: serde::de::IgnoredAny,
}

pub(crate) fn restore(
    tx: &Transaction,
    r: &Record,
    batches: Vec<ArchivedBatch>,
    days: Vec<ArchivedDay>,
) -> Result<(usize, usize)> {
    let mut files = BTreeMap::new();
    for b in batches {
        let _ = (b.created, b.report);
        let source = Source::from_code(&b.source).ok_or_else(|| invalid("不支持的历史记录来源"))?;
        check(
            b.id > 0 && files.insert(b.id, FileData::new(source)).is_none(),
            "重复的历史批次",
        )?;
    }
    let total = days.len();
    for row in days {
        let f = files
            .get_mut(&row.batch)
            .ok_or_else(|| invalid("缺少历史批次"))?;
        let day: Day = serde_json::from_str(&row.payload)?;
        check(
            row.kind == f.source.kind() && f.days.insert(row.day, day).is_none(),
            "历史日期重复或类型不匹配",
        )?;
    }
    let mut added = 0;
    for f in files.into_values() {
        let f = f.validate()?;
        let p = f.compare(tx, r)?;
        if p.count() > 0 {
            added += p.count();
            f.write(tx, r, &p)?;
        }
    }
    Ok((added, total - added))
}

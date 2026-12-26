//! Echo 的可移植同步快照。
//!
//! 同步的 key 与内容：
//! - `cfg|<section>.<field>`：`{"v": ...}`，只同步外观 / 提醒 / 仪式 / 免打扰设置；
//! - `ach|<id>`：`{"progress": n, "unlocked_at": ms|null}`；
//! - `day|<actor>|YYYY-MM-DD`：某台设备某个逻辑日的汇总（前台区间、按应用的键鼠计数、
//!   小时 × 键码计数、快捷键计数）。不上传应用路径、窗口标题和按键顺序。
//!
//! 其他设备的 `day|` 记录会写进本机 `sync_*` 表，统计查询自动把它们和本机数据合并；
//! 本机自己的 `day|` 记录只上传、不写 `sync_*`，避免重复计算。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use echo_core::achievements;
use echo_core::config::Config;
use echo_core::daytime::{self, TimeZone};
use echo_core::model::InputCounts;
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::{Map, Value, json};
use time::Date;

use crate::document::{SyncDocument, is_actor};
use crate::error::{Result, SyncError};
use crate::json::{canonical_string, sha256_hex};

/// 单个快照 / 公开文件的大小上限。
pub const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const MAX_DAY_SPANS: usize = 4096;
const MAX_DAY_APPS: usize = 1024;
const MAX_DAY_INPUTS: usize = 1024;
const MAX_DAY_KEYS: usize = 20_000;
const MAX_DAY_SHORTCUTS: usize = 512;
const MAX_APP_KEY_LEN: usize = 128;
const MAX_APP_NAME_LEN: usize = 260;
const MAX_TIME_TS: i64 = 253_402_300_799; // 9999-12-31 23:59:59 UTC

/// 参与同步的配置字段（只含用户偏好；记录规则、时区和自动更新保持每台设备独立）。
pub const CFG_PATHS: &[&str] = &[
    "appearance.accent",
    "appearance.theme",
    "reminders.sedentary",
    "reminders.eye",
    "reminders.late_night",
    "reminders.app_limits",
    "rituals.morning",
    "rituals.wrap_up",
    "rituals.wrap_up_after",
    "rituals.weekly_report",
    "rituals.milestones",
    "rituals.holidays",
    "rituals.birthday",
    "rituals.recap_missed_wrap_up",
    "dnd.when_fullscreen",
    "dnd.follow_focus_assist",
    "dnd.quiet_hours",
    "dnd.quiet_start",
    "dnd.quiet_end",
    "dnd.max_defer_minutes",
];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    pub values: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub config_changed: bool,
    pub achievements_applied: usize,
    pub days_applied: usize,
}

impl Snapshot {
    pub fn new(values: BTreeMap<String, Value>) -> Self {
        Snapshot { values }
    }

    pub fn to_json(&self) -> Value {
        Value::Object(
            self.values
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    }

    /// 从 JSON 对象构造并全面校验（用于云端公开文件 / 新闻日志）。
    pub fn from_json(raw: &Value) -> Result<Self> {
        let map = raw
            .as_object()
            .ok_or_else(|| SyncError::new("同步快照格式无效"))?;
        let mut values = BTreeMap::new();
        for (key, value) in map {
            if !value.is_object() {
                return Err(SyncError::new("同步记录内容无效"));
            }
            validate_key(key, Some(value))?;
            values.insert(key.clone(), value.clone());
        }
        let snapshot = Snapshot { values };
        if canonical_string(&snapshot.to_json()).len() > MAX_SNAPSHOT_BYTES {
            return Err(SyncError::new("同步快照超过大小限制"));
        }
        Ok(snapshot)
    }

    /// 从合并文档构造：先校验所有前沿版本（包括墓碑），再取可见值。
    pub fn from_document(doc: &SyncDocument) -> Result<Self> {
        for (key, versions) in &doc.records {
            for version in versions {
                validate_key(key, version.value.as_ref())?;
            }
        }
        let mut values = BTreeMap::new();
        for (key, value) in doc.visible() {
            if !value.is_object() {
                return Err(SyncError::new("同步记录内容无效"));
            }
            validate_key(&key, Some(&value))?;
            values.insert(key, value);
        }
        let snapshot = Snapshot { values };
        if canonical_string(&snapshot.to_json()).len() > MAX_SNAPSHOT_BYTES {
            return Err(SyncError::new("同步快照超过大小限制"));
        }
        Ok(snapshot)
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    pub fn same_values(&self, other: &Snapshot) -> bool {
        self.values == other.values
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

// ---------------------------------------------------------------- 校验

pub fn is_local_key(key: &str, actor: &str) -> bool {
    key.starts_with("cfg|") || key.starts_with("ach|") || key.starts_with(&format!("day|{actor}|"))
}

pub fn day_key_parts(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix("day|")?;
    let (actor, day) = rest.split_once('|')?;
    if day.contains('|') {
        return None;
    }
    Some((actor, day))
}

pub fn validate_key(key: &str, value: Option<&Value>) -> Result<()> {
    if key.is_empty() || key.len() > crate::document::MAX_KEY_LEN {
        return Err(SyncError::new("同步记录标识无效"));
    }
    if let Some(path) = key.strip_prefix("cfg|") {
        validate_cfg_key(path, value)?;
        return Ok(());
    }
    if let Some(id) = key.strip_prefix("ach|") {
        if achievements::find(id).is_none() {
            return Err(SyncError::new("成就同步标识无效"));
        }
        if let Some(value) = value {
            validate_ach_value(id, value)?;
        }
        return Ok(());
    }
    if let Some((actor, day)) = day_key_parts(key) {
        if !is_actor(actor) || daytime::parse_day_key(day).is_none() {
            return Err(SyncError::new("每日记录标识无效"));
        }
        if let Some(value) = value {
            validate_day_value(day, value)?;
        }
        return Ok(());
    }
    Err(SyncError::new("同步记录标识无效"))
}

fn validate_cfg_key(path: &str, value: Option<&Value>) -> Result<()> {
    if !CFG_PATHS.contains(&path) {
        return Err(SyncError::new("设置项同步标识无效"));
    }
    let Some(value) = value else {
        return Ok(());
    };
    let obj = value
        .as_object()
        .filter(|o| o.len() == 1 && o.contains_key("v"))
        .ok_or_else(|| SyncError::new("设置项同步内容无效"))?;
    let v = obj.get("v").unwrap();
    let mut cfg = Config::default();
    apply_cfg_field(&mut cfg, path, v.clone())?;
    Ok(())
}

fn validate_ach_value(_id: &str, value: &Value) -> Result<()> {
    let obj = value
        .as_object()
        .ok_or_else(|| SyncError::new("成就同步内容无效"))?;
    if obj.keys().any(|k| k != "progress" && k != "unlocked_at") {
        return Err(SyncError::new("成就同步内容无效"));
    }
    let progress = obj
        .get("progress")
        .and_then(Value::as_i64)
        .filter(|p| (0..=crate::document::MAX_WALL).contains(p))
        .ok_or_else(|| SyncError::new("成就同步进度无效"))?;
    let _ = progress;
    match obj.get("unlocked_at") {
        None | Some(Value::Null) => Ok(()),
        Some(v) => v
            .as_i64()
            .filter(|t| (0..=crate::document::MAX_WALL).contains(t))
            .map(|_| ())
            .ok_or_else(|| SyncError::new("成就解锁时间无效")),
    }
}

fn validate_day_value(_day: &str, value: &Value) -> Result<()> {
    let obj = value
        .as_object()
        .ok_or_else(|| SyncError::new("每日同步内容无效"))?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "apps" | "spans" | "inputs" | "keys" | "shortcuts" | "updated_at"
        ) {
            return Err(SyncError::new("每日同步内容无效"));
        }
    }
    let apps = obj
        .get("apps")
        .and_then(Value::as_object)
        .filter(|m| m.len() <= MAX_DAY_APPS)
        .ok_or_else(|| SyncError::new("每日同步应用无效"))?;
    for (key, app) in apps {
        validate_app_key(key)?;
        let app_obj = app
            .as_object()
            .ok_or_else(|| SyncError::new("每日同步应用无效"))?;
        if app_obj.keys().any(|k| k != "exe" && k != "label") {
            return Err(SyncError::new("每日同步应用无效"));
        }
        for field in ["exe", "label"] {
            let s = app_obj
                .get(field)
                .and_then(Value::as_str)
                .ok_or_else(|| SyncError::new("每日同步应用无效"))?;
            if s.chars().count() > MAX_APP_NAME_LEN || s.contains('\0') {
                return Err(SyncError::new("每日同步应用无效"));
            }
        }
        if app_obj
            .get("exe")
            .and_then(Value::as_str)
            .is_some_and(str::is_empty)
        {
            return Err(SyncError::new("每日同步应用无效"));
        }
    }
    let spans = obj
        .get("spans")
        .and_then(Value::as_array)
        .filter(|a| a.len() <= MAX_DAY_SPANS)
        .ok_or_else(|| SyncError::new("每日同步区间无效"))?;
    for span in spans {
        let arr = span
            .as_array()
            .filter(|a| a.len() == 3)
            .ok_or_else(|| SyncError::new("每日同步区间无效"))?;
        let key = arr[0]
            .as_str()
            .ok_or_else(|| SyncError::new("每日同步区间无效"))?;
        if !apps.contains_key(key) {
            return Err(SyncError::new("每日同步区间引用了未知应用"));
        }
        let start = arr[1]
            .as_i64()
            .filter(|t| (0..=MAX_TIME_TS).contains(t))
            .ok_or_else(|| SyncError::new("每日同步区间无效"))?;
        let end = arr[2]
            .as_i64()
            .filter(|t| (0..=MAX_TIME_TS).contains(t))
            .ok_or_else(|| SyncError::new("每日同步区间无效"))?;
        if end <= start {
            return Err(SyncError::new("每日同步区间无效"));
        }
    }
    let inputs = obj
        .get("inputs")
        .and_then(Value::as_object)
        .filter(|m| m.len() <= MAX_DAY_INPUTS)
        .ok_or_else(|| SyncError::new("每日同步键鼠数据无效"))?;
    for (key, counts) in inputs {
        if !apps.contains_key(key) {
            return Err(SyncError::new("每日同步键鼠数据无效"));
        }
        let arr = counts
            .as_array()
            .filter(|a| a.len() == 6)
            .ok_or_else(|| SyncError::new("每日同步键鼠数据无效"))?;
        for v in arr {
            v.as_i64()
                .filter(|n| (0..=crate::document::MAX_WALL).contains(n))
                .ok_or_else(|| SyncError::new("每日同步键鼠数据无效"))?;
        }
    }
    let keys = obj
        .get("keys")
        .and_then(Value::as_array)
        .filter(|a| a.len() <= MAX_DAY_KEYS)
        .ok_or_else(|| SyncError::new("每日同步键位数据无效"))?;
    for row in keys {
        let arr = row
            .as_array()
            .filter(|a| a.len() == 3)
            .ok_or_else(|| SyncError::new("每日同步键位数据无效"))?;
        let hour = arr[0]
            .as_i64()
            .filter(|t| (0..=MAX_TIME_TS).contains(t))
            .ok_or_else(|| SyncError::new("每日同步键位数据无效"))?;
        let _ = hour;
        let vk = arr[1]
            .as_i64()
            .filter(|v| (0..=u16::MAX as i64).contains(v))
            .ok_or_else(|| SyncError::new("每日同步键位数据无效"))?;
        let _ = vk;
        arr[2]
            .as_i64()
            .filter(|n| (1..=crate::document::MAX_WALL).contains(n))
            .ok_or_else(|| SyncError::new("每日同步键位数据无效"))?;
    }
    let shortcuts = obj
        .get("shortcuts")
        .and_then(Value::as_object)
        .filter(|m| m.len() <= MAX_DAY_SHORTCUTS)
        .ok_or_else(|| SyncError::new("每日同步快捷键数据无效"))?;
    for (combo, count) in shortcuts {
        if combo.is_empty() || combo.chars().count() > 64 {
            return Err(SyncError::new("每日同步快捷键数据无效"));
        }
        count
            .as_i64()
            .filter(|n| (1..=crate::document::MAX_WALL).contains(n))
            .ok_or_else(|| SyncError::new("每日同步快捷键数据无效"))?;
    }
    match obj.get("updated_at") {
        None => {}
        Some(v) => {
            v.as_i64()
                .filter(|t| (0..=crate::document::MAX_WALL).contains(t))
                .ok_or_else(|| SyncError::new("每日同步时间无效"))?;
        }
    }
    Ok(())
}

fn validate_app_key(key: &str) -> Result<()> {
    if key.is_empty()
        || key.chars().count() > MAX_APP_KEY_LEN
        || key != key.to_lowercase()
        || key.chars().any(|c| c.is_control())
    {
        return Err(SyncError::new("每日同步应用标识无效"));
    }
    Ok(())
}

// ---------------------------------------------------------------- 配置

fn get_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = root;
    for part in path.split('.') {
        cur = cur.as_object()?.get(part)?;
    }
    Some(cur)
}

fn set_path(root: &mut Value, path: &str, value: Value) -> Result<()> {
    let mut cur = root;
    let parts: Vec<&str> = path.split('.').collect();
    for (i, part) in parts.iter().enumerate() {
        let obj = cur
            .as_object_mut()
            .ok_or_else(|| SyncError::new("设置项同步内容无效"))?;
        if i + 1 == parts.len() {
            obj.insert((*part).to_owned(), value);
            return Ok(());
        }
        cur = obj
            .entry((*part).to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    Ok(())
}

fn apply_cfg_field(cfg: &mut Config, path: &str, value: Value) -> Result<()> {
    if !CFG_PATHS.contains(&path) {
        return Err(SyncError::new("设置项同步标识无效"));
    }
    let mut root = serde_json::to_value(&*cfg).map_err(|_| SyncError::new("设置项同步内容无效"))?;
    set_path(&mut root, path, value)?;
    let next: Config =
        serde_json::from_value(root).map_err(|_| SyncError::new("设置项同步内容无效"))?;
    *cfg = next;
    Ok(())
}

pub fn capture_config(cfg: &Config) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let Ok(root) = serde_json::to_value(cfg) else {
        return out;
    };
    for path in CFG_PATHS {
        if let Some(value) = get_path(&root, path) {
            out.insert(format!("cfg|{path}"), json!({ "v": value.clone() }));
        }
    }
    out
}

/// 把快照里的设置合并进 `cfg`。只覆盖快照里出现的字段，返回是否有变化。
pub fn apply_config_snapshot(cfg: &mut Config, snapshot: &Snapshot) -> Result<bool> {
    let before = cfg.clone();
    let mut next = cfg.clone();
    for (key, value) in &snapshot.values {
        let Some(path) = key.strip_prefix("cfg|") else {
            continue;
        };
        let v = value
            .as_object()
            .and_then(|o| o.get("v"))
            .ok_or_else(|| SyncError::new("设置项同步内容无效"))?;
        apply_cfg_field(&mut next, path, v.clone())?;
    }
    let changed = next != before;
    *cfg = next;
    Ok(changed)
}

// ---------------------------------------------------------------- 成就

pub fn capture_achievements(conn: &Connection) -> Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    let mut stmt = conn
        .prepare("SELECT id, COALESCE(progress, 0), unlocked_at FROM achievement ORDER BY id")
        .map_err(|e| SyncError::new(format!("读取成就失败：{e}")))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })
        .map_err(|e| SyncError::new(format!("读取成就失败：{e}")))?;
    for row in rows {
        let (id, progress, unlocked_at) =
            row.map_err(|e| SyncError::new(format!("读取成就失败：{e}")))?;
        if achievements::find(&id).is_none() {
            continue;
        }
        let progress = progress.clamp(0, crate::document::MAX_WALL);
        let unlocked_at = unlocked_at.filter(|t| (0..=crate::document::MAX_WALL).contains(t));
        out.insert(
            format!("ach|{id}"),
            json!({ "progress": progress, "unlocked_at": unlocked_at }),
        );
    }
    Ok(out)
}

pub fn apply_achievements(conn: &Connection, snapshot: &Snapshot, now: i64) -> Result<usize> {
    let mut applied = 0;
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| SyncError::new(format!("合并成就失败：{e}")))?;
    for (key, value) in &snapshot.values {
        let Some(id) = key.strip_prefix("ach|") else {
            continue;
        };
        if achievements::find(id).is_none() {
            continue;
        }
        let obj = value
            .as_object()
            .ok_or_else(|| SyncError::new("成就同步内容无效"))?;
        let progress = obj.get("progress").and_then(Value::as_i64).unwrap_or(0);
        let unlocked = obj.get("unlocked_at").and_then(Value::as_i64);
        let current: Option<(i64, Option<i64>)> = tx
            .query_row(
                "SELECT COALESCE(progress, 0), unlocked_at FROM achievement WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let (old_progress, old_unlocked) = current.unwrap_or((0, None));
        let next_progress = old_progress.max(progress);
        let next_unlocked = match (old_unlocked, unlocked) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if current != Some((next_progress, next_unlocked)) {
            tx.execute(
                "INSERT INTO achievement(id, progress, unlocked_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET progress = excluded.progress,
                   unlocked_at = excluded.unlocked_at",
                params![id, next_progress, next_unlocked],
            )
            .map_err(|e| SyncError::new(format!("合并成就失败：{e}")))?;
            applied += 1;
        }
    }
    let _ = now;
    tx.commit()
        .map_err(|e| SyncError::new(format!("合并成就失败：{e}")))?;
    Ok(applied)
}

// ---------------------------------------------------------------- 每日汇总

#[derive(Debug, Clone)]
struct AppMeta {
    exe: String,
    label: String,
    excluded: bool,
}

fn clean_label(display_name: Option<&str>, exe_name: &str) -> String {
    match display_name.map(str::trim) {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => exe_name
            .strip_suffix(".exe")
            .or_else(|| exe_name.strip_suffix(".EXE"))
            .unwrap_or(exe_name)
            .to_owned(),
    }
}

#[derive(Default)]
struct DayAccum {
    spans: Vec<(i64, i64, i64)>,
    inputs: BTreeMap<i64, InputCounts>,
    keys: Vec<(i64, i64, i64)>,
    shortcuts: BTreeMap<String, i64>,
    max_ts: i64,
}

fn day_map_entry(map: &mut BTreeMap<String, DayAccum>, day: Date) -> &mut DayAccum {
    map.entry(daytime::day_key(day)).or_default()
}

/// 从本机数据库和配置生成快照（设置 + 成就 + 本机自己的每日汇总）。
pub fn capture_local(conn: &Connection, cfg: &Config, actor: &str, now: i64) -> Result<Snapshot> {
    if !is_actor(actor) {
        return Err(SyncError::new("同步设备身份无效"));
    }
    let mut values = capture_config(cfg);
    values.extend(capture_achievements(conn)?);

    let ds = cfg.day_start();
    let tz = cfg.record.time_zone();
    let today = daytime::logical_day(now, ds, &tz);

    // 应用表
    let mut apps: HashMap<i64, AppMeta> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, exe_name, display_name, excluded FROM app")
            .map_err(|e| SyncError::new(format!("读取应用失败：{e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| SyncError::new(format!("读取应用失败：{e}")))?;
        for row in rows {
            let (id, exe, display, excluded) =
                row.map_err(|e| SyncError::new(format!("读取应用失败：{e}")))?;
            let label = clean_label(display.as_deref(), &exe);
            apps.insert(
                id,
                AppMeta {
                    exe,
                    label,
                    excluded: excluded != 0,
                },
            );
        }
    }

    let mut days: BTreeMap<String, DayAccum> = BTreeMap::new();

    // 前台区间：按逻辑日切开
    {
        let mut stmt = conn
            .prepare("SELECT app_id, start_ts, end_ts FROM focus_span WHERE end_ts > start_ts ORDER BY start_ts, end_ts")
            .map_err(|e| SyncError::new(format!("读取前台记录失败：{e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| SyncError::new(format!("读取前台记录失败：{e}")))?;
        for row in rows {
            let (app_id, start, end) =
                row.map_err(|e| SyncError::new(format!("读取前台记录失败：{e}")))?;
            if apps.get(&app_id).is_none_or(|a| a.excluded) {
                continue;
            }
            let mut t = start.max(0);
            let end = end.min(MAX_TIME_TS);
            let mut guard = 0;
            while t < end && guard < 100_000 {
                guard += 1;
                let day = daytime::logical_day(t, ds, &tz);
                let (_, day_end) = daytime::day_range(day, ds, &tz);
                let seg_end = end.min(day_end);
                if seg_end <= t {
                    break;
                }
                let acc = day_map_entry(&mut days, day);
                acc.spans.push((app_id, t, seg_end));
                acc.max_ts = acc.max_ts.max(seg_end);
                t = seg_end;
            }
        }
    }

    // 分钟 × 应用 → 每日 × 应用合计
    {
        let mut stmt = conn
            .prepare(
                "SELECT minute_ts, app_id, keys, lclick, rclick, mclick, scroll, mouse_mm
                 FROM input_minute",
            )
            .map_err(|e| SyncError::new(format!("读取键鼠记录失败：{e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    InputCounts {
                        keys: r.get(2)?,
                        lclick: r.get(3)?,
                        rclick: r.get(4)?,
                        mclick: r.get(5)?,
                        scroll: r.get(6)?,
                        mouse_mm: r.get(7)?,
                    },
                ))
            })
            .map_err(|e| SyncError::new(format!("读取键鼠记录失败：{e}")))?;
        for row in rows {
            let (minute_ts, app_id, counts) =
                row.map_err(|e| SyncError::new(format!("读取键鼠记录失败：{e}")))?;
            if counts.is_zero() || apps.get(&app_id).is_none_or(|a| a.excluded) {
                continue;
            }
            let day = daytime::logical_day(minute_ts, ds, &tz);
            let acc = day_map_entry(&mut days, day);
            let slot = acc.inputs.entry(app_id).or_default();
            slot.keys = slot.keys.saturating_add(counts.keys);
            slot.lclick = slot.lclick.saturating_add(counts.lclick);
            slot.rclick = slot.rclick.saturating_add(counts.rclick);
            slot.mclick = slot.mclick.saturating_add(counts.mclick);
            slot.scroll = slot.scroll.saturating_add(counts.scroll);
            slot.mouse_mm = slot.mouse_mm.saturating_add(counts.mouse_mm);
            acc.max_ts = acc.max_ts.max(minute_ts + 60);
        }
    }

    // 小时 × 键码
    {
        let mut stmt = conn
            .prepare(
                "SELECT hour_ts, vk, SUM(count) FROM key_hour WHERE count > 0 GROUP BY hour_ts, vk",
            )
            .map_err(|e| SyncError::new(format!("读取键位记录失败：{e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| SyncError::new(format!("读取键位记录失败：{e}")))?;
        for row in rows {
            let (hour_ts, vk, count) =
                row.map_err(|e| SyncError::new(format!("读取键位记录失败：{e}")))?;
            if count <= 0 {
                continue;
            }
            let day = daytime::logical_day(hour_ts, ds, &tz);
            let acc = day_map_entry(&mut days, day);
            acc.keys.push((hour_ts, vk, count));
            acc.max_ts = acc.max_ts.max(hour_ts + 3600);
        }
    }

    // 快捷键（按日）
    {
        let mut stmt = conn
            .prepare("SELECT day, combo, SUM(count) FROM shortcut_day WHERE count > 0 GROUP BY day, combo")
            .map_err(|e| SyncError::new(format!("读取快捷键记录失败：{e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| SyncError::new(format!("读取快捷键记录失败：{e}")))?;
        for row in rows {
            let (day_text, combo, count) =
                row.map_err(|e| SyncError::new(format!("读取快捷键记录失败：{e}")))?;
            let Some(day) = daytime::parse_day_key(&day_text) else {
                continue;
            };
            if count <= 0 {
                continue;
            }
            let acc = day_map_entry(&mut days, day);
            *acc.shortcuts.entry(combo).or_insert(0) += count;
            let (_, end) = daytime::day_range(day, ds, &tz);
            acc.max_ts = acc.max_ts.max(end - 1);
        }
    }

    for (day_text, acc) in days {
        let Some(day) = daytime::parse_day_key(&day_text) else {
            continue;
        };
        let payload = build_day_payload(day, &acc, &apps, today, now)?;
        values.insert(format!("day|{actor}|{day_text}"), payload);
    }

    let snapshot = Snapshot::new(values);
    if canonical_string(&snapshot.to_json()).len() > MAX_SNAPSHOT_BYTES {
        return Err(SyncError::new("同步快照超过大小限制"));
    }
    Ok(snapshot)
}

fn app_key_for(meta: &AppMeta) -> Option<String> {
    let key = meta.exe.trim().to_lowercase();
    if key.is_empty() || key.chars().count() > MAX_APP_KEY_LEN || key.chars().any(char::is_control)
    {
        return None;
    }
    Some(key)
}

fn build_day_payload(
    day: Date,
    acc: &DayAccum,
    apps: &HashMap<i64, AppMeta>,
    today: Date,
    now: i64,
) -> Result<Value> {
    let mut used_ids: BTreeSet<i64> = BTreeSet::new();
    for &(app_id, _, _) in &acc.spans {
        used_ids.insert(app_id);
    }
    for &app_id in acc.inputs.keys() {
        used_ids.insert(app_id);
    }

    // app_id -> 对外 key（小写 exe 名）
    let mut key_by_id: HashMap<i64, String> = HashMap::new();
    let mut app_entries: Map<String, Value> = Map::new();
    let mut used_keys: BTreeSet<String> = BTreeSet::new();
    for app_id in used_ids {
        let Some(meta) = apps.get(&app_id) else {
            continue;
        };
        let Some(key) = app_key_for(meta) else {
            continue;
        };
        key_by_id.insert(app_id, key.clone());
        if used_keys.insert(key.clone()) {
            let exe = meta.exe.chars().take(MAX_APP_NAME_LEN).collect::<String>();
            let label = meta
                .label
                .chars()
                .take(MAX_APP_NAME_LEN)
                .collect::<String>();
            app_entries.insert(key, json!({ "exe": exe, "label": label }));
        }
    }

    let mut spans: Vec<(String, i64, i64)> = acc
        .spans
        .iter()
        .filter_map(|&(app_id, start, end)| {
            key_by_id
                .get(&app_id)
                .map(|k| (k.clone(), start.max(0), end.min(MAX_TIME_TS)))
        })
        .filter(|(_, s, e)| e > s)
        .collect();
    spans.sort();
    spans.dedup();

    let mut inputs: Map<String, Value> = Map::new();
    for (&app_id, counts) in &acc.inputs {
        let Some(key) = key_by_id.get(&app_id) else {
            continue;
        };
        let entry = inputs
            .entry(key.clone())
            .or_insert_with(|| json!([0, 0, 0, 0, 0, 0]));
        if let Some(arr) = entry.as_array_mut() {
            let values = [
                counts.keys,
                counts.lclick,
                counts.rclick,
                counts.mclick,
                counts.scroll,
                counts.mouse_mm,
            ];
            for (slot, value) in arr.iter_mut().zip(values) {
                let old = slot.as_i64().unwrap_or(0);
                *slot = Value::from(old.saturating_add(value.max(0)));
            }
        }
    }

    let mut keys = acc.keys.clone();
    keys.sort();
    keys.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1); // capture 已按 (hour,vk) 聚合，这里保持确定顺序

    let shortcuts: Map<String, Value> = acc
        .shortcuts
        .iter()
        .map(|(k, v)| (k.clone(), Value::from((*v).max(0))))
        .collect();

    let wall_secs = acc.max_ts.max(if day == today { now } else { 0 }).max(0);
    let updated_at = wall_secs
        .saturating_mul(1000)
        .min(crate::document::MAX_WALL);

    let payload = json!({
        "apps": Value::Object(app_entries),
        "spans": spans
            .into_iter()
            .map(|(k, s, e)| json!([k, s, e]))
            .collect::<Vec<_>>(),
        "inputs": Value::Object(inputs),
        "keys": keys
            .into_iter()
            .map(|(hour, vk, count)| json!([hour, vk, count.max(1)]))
            .collect::<Vec<_>>(),
        "shortcuts": Value::Object(shortcuts),
        "updated_at": updated_at,
    });
    validate_day_value(&daytime::day_key(day), &payload)?;
    Ok(payload)
}

/// 把并入文档后 `day|` 之外的字段应用到本机。
pub fn apply_snapshot(
    conn: &Connection,
    config_path: &std::path::Path,
    cfg: &mut Config,
    snapshot: &Snapshot,
    own_actor: &str,
    now: i64,
) -> Result<ApplyReport> {
    apply_snapshot_guarded(
        conn,
        config_path,
        cfg,
        snapshot,
        own_actor,
        now,
        &BTreeMap::new(),
    )
}

/// 与 [`apply_snapshot`] 相同，但跳过回滚保护里被压制的云端设备日（避免刚回滚的数据立即回来）。
pub fn apply_snapshot_guarded(
    conn: &Connection,
    config_path: &std::path::Path,
    cfg: &mut Config,
    snapshot: &Snapshot,
    own_actor: &str,
    now: i64,
    suppressed: &BTreeMap<String, String>,
) -> Result<ApplyReport> {
    let config_changed = apply_config_snapshot(cfg, snapshot)?;
    if config_changed {
        cfg.save(config_path)
            .map_err(|e| SyncError::new(format!("写入配置失败：{e}")))?;
    }
    let achievements_applied = apply_achievements(conn, snapshot, now)?;
    let days_applied = apply_remote_days_guarded(conn, snapshot, own_actor, cfg, now, suppressed)?;
    Ok(ApplyReport {
        config_changed,
        achievements_applied,
        days_applied,
    })
}

#[derive(Debug, Clone)]
struct RemoteDay {
    device: String,
    day: String,
    payload: Value,
    hash: String,
}

fn collect_remote_days(snapshot: &Snapshot, own_actor: &str) -> Result<Vec<RemoteDay>> {
    let mut out = Vec::new();
    for (key, value) in &snapshot.values {
        let Some((actor, day)) = day_key_parts(key) else {
            continue;
        };
        if actor == own_actor {
            continue;
        }
        validate_key(key, Some(value))?;
        out.push(RemoteDay {
            device: actor.to_owned(),
            day: day.to_owned(),
            hash: sha256_hex(canonical_string(value).as_bytes()),
            payload: value.clone(),
        });
    }
    out.sort_by(|a, b| (&a.device, &a.day).cmp(&(&b.device, &b.day)));
    Ok(out)
}

fn layout_key(cfg: &Config, now: i64) -> String {
    let ds = cfg.day_start();
    let tz = cfg.record.time_zone();
    format!(
        "{}|{}|{}",
        ds.hour * 60 + ds.minute,
        tz.offset_at(now),
        tz.fixed.map_or("sys", |_| "fixed")
    )
}

/// 用地其他设备的每日汇总重建本机 `sync_*` 表。返回有变化的设备日数量。
pub fn apply_remote_days(
    conn: &Connection,
    snapshot: &Snapshot,
    own_actor: &str,
    cfg: &Config,
    now: i64,
) -> Result<usize> {
    apply_remote_days_guarded(conn, snapshot, own_actor, cfg, now, &BTreeMap::new())
}

fn apply_remote_days_guarded(
    conn: &Connection,
    snapshot: &Snapshot,
    own_actor: &str,
    cfg: &Config,
    now: i64,
    suppressed: &BTreeMap<String, String>,
) -> Result<usize> {
    let all = collect_remote_days(snapshot, own_actor)?;
    let mut desired = Vec::new();
    let mut suppressed_keys: BTreeSet<(String, String)> = BTreeSet::new();
    for day in all {
        let key = format!("day|{}|{}", day.device, day.day);
        if suppressed.get(&key) == Some(&day.hash) {
            suppressed_keys.insert((day.device.clone(), day.day.clone()));
        } else {
            desired.push(day);
        }
    }
    let layout = layout_key(cfg, now);
    let ds = cfg.day_start();
    let tz = cfg.record.time_zone();

    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|e| SyncError::new(format!("合并多端数据失败：{e}")))?;

    let existing: BTreeMap<(String, String), (String, String)> = {
        let mut stmt = tx
            .prepare("SELECT device, day, hash, layout FROM sync_day")
            .map_err(|e| SyncError::new(format!("读取多端数据失败：{e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                    (r.get::<_, String>(2)?, r.get::<_, String>(3)?),
                ))
            })
            .map_err(|e| SyncError::new(format!("读取多端数据失败：{e}")))?;
        rows.collect::<rusqlite::Result<_>>()
            .map_err(|e| SyncError::new(format!("读取多端数据失败：{e}")))?
    };

    let desired_map: BTreeMap<(String, String), &RemoteDay> = desired
        .iter()
        .map(|d| ((d.device.clone(), d.day.clone()), d))
        .collect();

    let mut changed = 0usize;
    // 删除消失或内容/布局变化的日子；回滚保护中的云端变化保留本机已恢复的旧副本。
    for (key, (hash, old_layout)) in &existing {
        if suppressed_keys.contains(key) {
            continue;
        }
        let Some(day) = desired_map.get(key) else {
            delete_day_rows(&tx, &key.0, &key.1)?;
            changed += 1;
            continue;
        };
        if hash != &day.hash || old_layout != &layout {
            delete_day_rows(&tx, &key.0, &key.1)?;
            changed += 1;
        }
    }

    // 应用映射：同名 exe（大小写不敏感）优先复用本机 app 行，否则建 sync:// 虚拟应用。
    let mut app_by_exe: HashMap<String, i64> = HashMap::new();
    {
        let mut stmt = tx
            .prepare("SELECT id, exe_name FROM app ORDER BY id")
            .map_err(|e| SyncError::new(format!("读取应用失败：{e}")))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| SyncError::new(format!("读取应用失败：{e}")))?;
        for row in rows {
            let (id, exe) = row.map_err(|e| SyncError::new(format!("读取应用失败：{e}")))?;
            app_by_exe.entry(exe.trim().to_lowercase()).or_insert(id);
        }
    }

    let today = daytime::logical_day(now, ds, &tz);
    for day in &desired {
        let key = (day.device.clone(), day.day.clone());
        let already_done = existing
            .get(&key)
            .is_some_and(|(hash, old_layout)| hash == &day.hash && old_layout == &layout);
        if already_done {
            continue;
        }
        let Some(date) = daytime::parse_day_key(&day.day) else {
            return Err(SyncError::new("每日记录标识无效"));
        };
        let (day_start_ts, _) = daytime::day_range(date, ds, &tz);
        let payload = day
            .payload
            .as_object()
            .ok_or_else(|| SyncError::new("每日同步内容无效"))?;
        let apps_obj = payload
            .get("apps")
            .and_then(Value::as_object)
            .ok_or_else(|| SyncError::new("每日同步应用无效"))?;

        let mut local_ids: HashMap<String, i64> = HashMap::new();
        for (app_key, app) in apps_obj {
            validate_app_key(app_key)?;
            let exe = app
                .get("exe")
                .and_then(Value::as_str)
                .ok_or_else(|| SyncError::new("每日同步应用无效"))?;
            let label = app.get("label").and_then(Value::as_str).unwrap_or(exe);
            let lower = exe.trim().to_lowercase();
            let id = if let Some(&id) = app_by_exe.get(&lower) {
                id
            } else {
                let virtual_path = format!("sync://{app_key}");
                let found: Option<i64> = tx
                    .query_row(
                        "SELECT id FROM app WHERE exe_path = ?1",
                        [&virtual_path],
                        |r| r.get(0),
                    )
                    .ok();
                let id = match found {
                    Some(id) => id,
                    None => {
                        let first_seen = if date > today {
                            now
                        } else {
                            day_start_ts.max(0)
                        };
                        tx.execute(
                            "INSERT INTO app(exe_path, exe_name, display_name, icon, excluded, first_seen)
                             VALUES (?1, ?2, ?3, NULL, 0, ?4)",
                            params![virtual_path, exe, label, first_seen],
                        )
                        .map_err(|e| SyncError::new(format!("登记同步应用失败：{e}")))?;
                        tx.last_insert_rowid()
                    }
                };
                app_by_exe.insert(lower, id);
                id
            };
            local_ids.insert(app_key.clone(), id);
        }

        let app_id_for = |key: &str| -> Result<i64> {
            local_ids
                .get(key)
                .copied()
                .ok_or_else(|| SyncError::new("每日同步应用无效"))
        };

        if let Some(spans) = payload.get("spans").and_then(Value::as_array) {
            for span in spans {
                let arr = span
                    .as_array()
                    .filter(|a| a.len() == 3)
                    .ok_or_else(|| SyncError::new("每日同步区间无效"))?;
                let key = arr[0].as_str().unwrap_or_default();
                let app_id = app_id_for(key)?;
                let start = arr[1].as_i64().unwrap_or(0);
                let end = arr[2].as_i64().unwrap_or(0);
                tx.execute(
                    "INSERT INTO sync_focus(device, day, app_id, start_ts, end_ts)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![day.device, day.day, app_id, start, end],
                )
                .map_err(|e| SyncError::new(format!("写入多端区间失败：{e}")))?;
            }
        }
        if let Some(inputs) = payload.get("inputs").and_then(Value::as_object) {
            for (key, counts) in inputs {
                let app_id = app_id_for(key)?;
                let arr = counts
                    .as_array()
                    .filter(|a| a.len() == 6)
                    .ok_or_else(|| SyncError::new("每日同步键鼠数据无效"))?;
                let n = |i: usize| arr[i].as_i64().unwrap_or(0);
                tx.execute(
                    "INSERT INTO sync_input(device, day, app_id, minute_ts, keys, lclick, rclick, mclick, scroll, mouse_mm)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     ON CONFLICT(device, day, app_id) DO UPDATE SET
                       minute_ts = excluded.minute_ts,
                       keys = sync_input.keys + excluded.keys,
                       lclick = sync_input.lclick + excluded.lclick,
                       rclick = sync_input.rclick + excluded.rclick,
                       mclick = sync_input.mclick + excluded.mclick,
                       scroll = sync_input.scroll + excluded.scroll,
                       mouse_mm = sync_input.mouse_mm + excluded.mouse_mm",
                    params![
                        day.device,
                        day.day,
                        app_id,
                        day_start_ts,
                        n(0),
                        n(1),
                        n(2),
                        n(3),
                        n(4),
                        n(5)
                    ],
                )
                .map_err(|e| SyncError::new(format!("写入多端键鼠数据失败：{e}")))?;
            }
        }
        if let Some(keys) = payload.get("keys").and_then(Value::as_array) {
            for row in keys {
                let arr = row
                    .as_array()
                    .filter(|a| a.len() == 3)
                    .ok_or_else(|| SyncError::new("每日同步键位数据无效"))?;
                let hour = arr[0].as_i64().unwrap_or(0);
                let vk = arr[1].as_i64().unwrap_or(0);
                let count = arr[2].as_i64().unwrap_or(0);
                tx.execute(
                    "INSERT INTO sync_key_hour(device, day, hour_ts, vk, count)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(device, day, hour_ts, vk) DO UPDATE SET
                       count = sync_key_hour.count + excluded.count",
                    params![day.device, day.day, hour, vk, count],
                )
                .map_err(|e| SyncError::new(format!("写入多端键位数据失败：{e}")))?;
            }
        }
        if let Some(shortcuts) = payload.get("shortcuts").and_then(Value::as_object) {
            for (combo, count) in shortcuts {
                tx.execute(
                    "INSERT INTO sync_shortcut(device, day, combo, count)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(device, day, combo) DO UPDATE SET
                       count = sync_shortcut.count + excluded.count",
                    params![day.device, day.day, combo, count.as_i64().unwrap_or(0)],
                )
                .map_err(|e| SyncError::new(format!("写入多端快捷键数据失败：{e}")))?;
            }
        }
        tx.execute(
            "INSERT INTO sync_device(device, last_seen) VALUES (?1, ?2)
             ON CONFLICT(device) DO UPDATE SET last_seen = excluded.last_seen",
            params![day.device, now],
        )
        .map_err(|e| SyncError::new(format!("写入多端设备失败：{e}")))?;
        tx.execute(
            "INSERT INTO sync_day(device, day, hash, layout) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(device, day) DO UPDATE SET
               hash = excluded.hash, layout = excluded.layout",
            params![day.device, day.day, day.hash, layout],
        )
        .map_err(|e| SyncError::new(format!("写入多端状态失败：{e}")))?;
        changed += 1;
    }

    // 清理没有记录的设备与不再被引用的虚拟应用
    tx.execute(
        "DELETE FROM sync_device WHERE device NOT IN (SELECT DISTINCT device FROM sync_day)",
        [],
    )
    .map_err(|e| SyncError::new(format!("清理多端设备失败：{e}")))?;
    tx.execute(
        "DELETE FROM app WHERE exe_path LIKE 'sync://%'
         AND id NOT IN (SELECT app_id FROM sync_focus UNION SELECT app_id FROM sync_input)",
        [],
    )
    .map_err(|e| SyncError::new(format!("清理同步应用失败：{e}")))?;

    tx.commit()
        .map_err(|e| SyncError::new(format!("合并多端数据失败：{e}")))?;
    Ok(changed)
}

fn delete_day_rows(tx: &rusqlite::Transaction<'_>, device: &str, day: &str) -> Result<()> {
    for table in ["sync_focus", "sync_input", "sync_key_hour", "sync_shortcut"] {
        tx.execute(
            &format!("DELETE FROM {table} WHERE device = ?1 AND day = ?2"),
            params![device, day],
        )
        .map_err(|e| SyncError::new(format!("清理多端数据失败：{e}")))?;
    }
    tx.execute(
        "DELETE FROM sync_day WHERE device = ?1 AND day = ?2",
        params![device, day],
    )
    .map_err(|e| SyncError::new(format!("清理多端数据失败：{e}")))?;
    Ok(())
}

fn default_cfg_value(path: &str) -> Option<Value> {
    let root = serde_json::to_value(Config::default()).ok()?;
    get_path(&root, path).cloned()
}

/// 计算本机视角下相对基线的变化，写入文档。返回变更条数。
pub fn apply_local_changes(
    document: &mut SyncDocument,
    local: &Snapshot,
    baseline: &Snapshot,
    actor: &str,
    now_ms: i64,
    first_capture: bool,
) -> Result<usize> {
    let mut keys: BTreeSet<String> = local.values.keys().cloned().collect();
    for key in baseline.values.keys() {
        if is_local_key(key, actor) {
            keys.insert(key.clone());
        }
    }
    let mut changed = 0;
    for key in keys {
        let local_value = local.values.get(&key);
        let base_value = baseline.values.get(&key);
        if local_value == base_value {
            continue;
        }
        if first_capture
            && let Some(path) = key.strip_prefix("cfg|")
            && let Some(v) = local_value.and_then(|v| v.get("v"))
            && default_cfg_value(path).as_ref() == Some(v)
        {
            // 首次建立同步时，没改过的设置默认值不参与合并：否则新设备的默认主题 / 提醒
            // 会和云端已有设置并发，谁覆盖谁要看设备身份排序。
            continue;
        }
        // 新设备首次建立同步日志时，没有更新时间戳的设置 / 成就排在最旧（wall = 0），
        // 这样云端已有的设置不会被新设备的默认值压下去。
        let wall = local_value
            .and_then(|v| v.get("updated_at"))
            .and_then(Value::as_i64)
            .unwrap_or(if first_capture { 0 } else { now_ms })
            .clamp(0, crate::document::MAX_WALL);
        document.change(&key, local_value.cloned(), actor, wall)?;
        changed += 1;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::Db;
    use echo_core::config::Sync as SyncConfig;
    use echo_core::model::{
        FlushBatch, FocusSpan, InputMinute, KeyHourCount, NewApp, ShortcutCount,
    };
    use time::macros::datetime;

    fn actor(c: char) -> String {
        c.to_string().repeat(32)
    }

    fn local(ts: time::PrimitiveDateTime) -> i64 {
        ts.assume_offset(time::UtcOffset::from_hms(8, 0, 0).unwrap())
            .unix_timestamp()
    }

    fn config() -> Config {
        let mut c = Config::default();
        c.record.utc_offset_minutes = Some(480);
        c
    }

    fn seed(db: &mut Db) -> (i64, i64) {
        let a = db
            .ensure_app(
                &NewApp {
                    exe_path: "C:\\Apps\\Code.exe".into(),
                    exe_name: "Code.exe".into(),
                    display_name: Some("Visual Studio Code".into()),
                    icon: None,
                },
                0,
            )
            .unwrap();
        let b = db
            .ensure_app(
                &NewApp {
                    exe_path: "C:\\Apps\\Browser.exe".into(),
                    exe_name: "Browser.exe".into(),
                    display_name: None,
                    icon: None,
                },
                0,
            )
            .unwrap();
        db.write_batch(&FlushBatch {
            focus: vec![
                FocusSpan {
                    app_id: a,
                    start_ts: local(datetime!(2026-12-11 09:00)),
                    end_ts: local(datetime!(2026-12-11 10:00)),
                },
                FocusSpan {
                    app_id: b,
                    start_ts: local(datetime!(2026-12-11 23:30)),
                    end_ts: local(datetime!(2026-12-12 01:00)),
                },
            ],
            input: vec![InputMinute {
                minute_ts: local(datetime!(2026-12-11 09:05)),
                app_id: a,
                counts: InputCounts {
                    keys: 10,
                    lclick: 2,
                    mouse_mm: 500,
                    ..Default::default()
                },
            }],
            key_hours: vec![KeyHourCount {
                hour_ts: local(datetime!(2026-12-11 09:00)),
                vk: 0x41,
                count: 7,
            }],
            shortcuts: vec![ShortcutCount {
                day: "2026-12-11".into(),
                combo: "Ctrl+C".into(),
                count: 3,
            }],
            ..Default::default()
        })
        .unwrap();
        (a, b)
    }

    #[test]
    fn capture_and_validate_local_snapshot() {
        let mut db = Db::open_in_memory().unwrap();
        seed(&mut db);
        let cfg = config();
        let snap = capture_local(
            db.conn(),
            &cfg,
            &actor('a'),
            local(datetime!(2026-12-12 12:00)),
        )
        .unwrap();
        let day = snap
            .get(&format!("day|{}|2026-12-11", actor('a')))
            .expect("day record");
        validate_day_value("2026-12-11", day).unwrap();
        let apps = day["apps"].as_object().unwrap();
        assert_eq!(apps["code.exe"]["label"], "Visual Studio Code");
        // 两条区间都落在逻辑日 12-11（Browser 的 23:30–01:00 还没到 04:00 换日点）
        let spans = day["spans"].as_array().unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(day["inputs"]["code.exe"], json!([10, 2, 0, 0, 0, 500]));
        assert_eq!(
            day["keys"],
            json!([[local(datetime!(2026-12-11 09:00)), 0x41, 7]])
        );
        assert_eq!(day["shortcuts"]["Ctrl+C"], 3);
    }

    #[test]
    fn remote_days_merge_into_sync_tables_and_stats() {
        // 设备 A 捕获
        let mut db_a = Db::open_in_memory().unwrap();
        seed(&mut db_a);
        let cfg = config();
        let now = local(datetime!(2026-12-12 12:00));
        let snap_a = capture_local(db_a.conn(), &cfg, &actor('a'), now).unwrap();

        // 设备 B 空库应用 A 的快照
        let db_b = Db::open_in_memory().unwrap();
        let report = apply_snapshot(
            db_b.conn(),
            &std::env::temp_dir().join("echo-sync-unused.toml"),
            &mut cfg.clone(),
            &snap_a,
            &actor('b'),
            now,
        )
        .unwrap();
        assert_eq!(report.days_applied, 1);
        let day = local(datetime!(2026-12-11 04:00));
        let range = echo_core::model::TimeRange::new(
            local(datetime!(2026-12-11 04:00)),
            local(datetime!(2026-12-12 04:00)),
        );
        let _ = day;
        // 与设备 A 本地统计一致
        assert_eq!(
            echo_core::stats::screen_secs(db_b.conn(), range).unwrap(),
            echo_core::stats::screen_secs(db_a.conn(), range).unwrap()
        );
        assert_eq!(
            echo_core::stats::input_totals(db_b.conn(), range).unwrap(),
            echo_core::stats::input_totals(db_a.conn(), range).unwrap()
        );
        assert_eq!(
            echo_core::stats::key_counts(db_b.conn(), range).unwrap(),
            echo_core::stats::key_counts(db_a.conn(), range).unwrap()
        );
        let d = time::macros::date!(2026 - 12 - 11);
        assert_eq!(
            echo_core::stats::shortcut_counts(db_b.conn(), d, d).unwrap(),
            echo_core::stats::shortcut_counts(db_a.conn(), d, d).unwrap()
        );
        // 重复应用不重复计数
        let report2 = apply_snapshot(
            db_b.conn(),
            &std::env::temp_dir().join("echo-sync-unused.toml"),
            &mut cfg.clone(),
            &snap_a,
            &actor('b'),
            now,
        )
        .unwrap();
        assert_eq!(report2.days_applied, 0);
        assert_eq!(
            echo_core::stats::screen_secs(db_b.conn(), range).unwrap(),
            echo_core::stats::screen_secs(db_a.conn(), range).unwrap()
        );
    }

    #[test]
    fn config_and_achievement_roundtrip() {
        let mut cfg = config();
        cfg.appearance.accent = echo_core::config::AccentPreset::Mint;
        cfg.reminders.eye.enabled = true;
        cfg.reminders.app_limits.push(echo_core::config::AppLimit {
            exe_name: "Game.exe".into(),
            minutes_per_day: 30,
            enabled: true,
        });
        let mut map = capture_config(&cfg);
        map.insert(
            "ach|keys_1m".into(),
            json!({"progress": 12345, "unlocked_at": 1700000000000i64}),
        );
        let snap = Snapshot::new(map);

        let mut target = config();
        let changed = apply_config_snapshot(&mut target, &snap).unwrap();
        assert!(changed);
        assert_eq!(
            target.appearance.accent,
            echo_core::config::AccentPreset::Mint
        );
        assert!(target.reminders.eye.enabled);
        assert_eq!(target.reminders.app_limits.len(), 1);
        // 不参与同步的字段不变
        assert_eq!(target.record.utc_offset_minutes, Some(480));

        let db = Db::open_in_memory().unwrap();
        assert_eq!(apply_achievements(db.conn(), &snap, 1).unwrap(), 1);
        let row: (i64, Option<i64>) = db
            .conn()
            .query_row(
                "SELECT progress, unlocked_at FROM achievement WHERE id = 'keys_1m'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, (12345, Some(1700000000000)));
        // 本机评估的更高进度不会被同步的小进度覆盖
        db.conn()
            .execute(
                "UPDATE achievement SET progress = 999999 WHERE id = 'keys_1m'",
                [],
            )
            .unwrap();
        apply_achievements(db.conn(), &snap, 1).unwrap();
        let p: i64 = db
            .conn()
            .query_row(
                "SELECT progress FROM achievement WHERE id='keys_1m'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(p, 999999);
    }

    #[test]
    fn validates_bad_keys_and_payloads() {
        assert!(validate_key("bogus|1", Some(&json!({}))).is_err());
        assert!(validate_key("cfg|record.day_start_hour", Some(&json!({"v": 2}))).is_err());
        assert!(validate_key("cfg|appearance.accent", Some(&json!({"v": "mint"}))).is_ok());
        assert!(validate_key("cfg|appearance.accent", Some(&json!({"v": 1}))).is_err());
        assert!(validate_key("ach|nope", Some(&json!({"progress": 1}))).is_err());
        assert!(validate_key("ach|keys_1m", Some(&json!({"progress": -1}))).is_err());
        assert!(validate_key(&format!("day|{}|2026-12-11", actor('a')), None).is_ok());
        assert!(validate_key(&format!("day|{}|bad", actor('a')), None).is_err());
        let bad_day = json!({
            "apps": {"code.exe": {"exe": "Code.exe", "label": "Code"}},
            "spans": [["code.exe", 10, 5]],
            "inputs": {},
            "keys": [],
            "shortcuts": {},
            "updated_at": 1,
        });
        assert!(validate_key(&format!("day|{}|2026-12-11", actor('a')), Some(&bad_day)).is_err());
        let unknown_app = json!({
            "apps": {},
            "spans": [["code.exe", 5, 10]],
            "inputs": {},
            "keys": [],
            "shortcuts": {},
            "updated_at": 1,
        });
        assert!(
            validate_key(
                &format!("day|{}|2026-12-11", actor('a')),
                Some(&unknown_app)
            )
            .is_err()
        );
    }

    #[test]
    fn local_changes_diff_against_baseline_and_tombstone_missing_days() {
        let a = actor('a');
        let mut base = Snapshot::new(BTreeMap::new());
        base.values.insert(
            format!("day|{a}|2026-12-10"),
            json!({"apps": {}, "spans": [], "inputs": {}, "keys": [], "shortcuts": {}, "updated_at": 1}),
        );
        let mut local = Snapshot::new(BTreeMap::new());
        local
            .values
            .insert("cfg|appearance.theme".into(), json!({"v": "dark"}));
        let mut doc = SyncDocument::new();
        let n = apply_local_changes(&mut doc, &local, &base, &a, 1000, false).unwrap();
        assert_eq!(n, 2);
        assert!(doc.visible().contains_key("cfg|appearance.theme"));
        assert!(!doc.visible().contains_key(&format!("day|{a}|2026-12-10")));
        // 删除墓碑在文档里保留，后续合并不会复活
        let versions = &doc.records[&format!("day|{a}|2026-12-10")];
        assert!(versions.iter().any(|v| v.value.is_none()));
        // 其他设备的 day 键不参与本机 diff
        let mut other = base.clone();
        other.values.insert(
            format!("day|{}|2026-12-10", actor('b')),
            json!({"apps": {}, "spans": [], "inputs": {}, "keys": [], "shortcuts": {}, "updated_at": 1}),
        );
        let n2 = apply_local_changes(&mut doc, &local, &other, &a, 1000, false).unwrap();
        // local 的 cfg 不在 other 基线里 → 1；own day 在 other 基线里、local 没有 → 1；
        // 其他设备的 day 键不参与本机 diff → 不被删除。
        assert_eq!(n2, 2);
        assert!(
            !doc.records
                .contains_key(&format!("day|{}|2026-12-10", actor('b')))
        );
        let _ = SyncConfig::default();
    }
}

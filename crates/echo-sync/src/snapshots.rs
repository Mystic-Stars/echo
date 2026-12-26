//! 同步前本机快照与回滚。
//!
//! 每次云端合并应用到本机前，把可能在合并中被改动的本机状态保存成一个 JSON 快照：
//! - `config.toml` 原文；
//! - `achievement` 全表；
//! - 其他设备的同步副本（`sync_*` 表）与 `sync://` 虚拟应用行。
//!
//! 本机自己的原始记录（`focus_span` / `input_minute` 等）不会被云端合并修改，因此不需要备份。
//! 回滚会恢复上述数据，并在 `rollback_guard.json` 里记下回滚前云端合并进来的设备日哈希，
//! 避免下一次同步立刻把刚回滚掉的数据重新写回（云端该日数据再次变化时自动恢复合并）。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, SyncError};
use crate::json::new_id;

/// 最多保留最近多少个同步前快照。
pub const MAX_SNAPSHOTS: usize = 20;
const SNAPSHOT_VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotMeta {
    pub id: String,
    pub created_at: i64,
    pub reason: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AchievementRow {
    id: String,
    progress: i64,
    unlocked_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SyncAppRow {
    id: i64,
    exe_path: String,
    exe_name: String,
    display_name: Option<String>,
    first_seen: i64,
    excluded: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SyncDeviceRow {
    device: String,
    last_seen: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SyncDayRow {
    device: String,
    day: String,
    hash: String,
    layout: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SyncFocusRow {
    device: String,
    day: String,
    app_id: i64,
    start_ts: i64,
    end_ts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SyncInputRow {
    device: String,
    day: String,
    app_id: i64,
    minute_ts: i64,
    keys: i64,
    lclick: i64,
    rclick: i64,
    mclick: i64,
    scroll: i64,
    mouse_mm: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SyncKeyHourRow {
    device: String,
    day: String,
    hour_ts: i64,
    vk: i64,
    count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SyncShortcutRow {
    device: String,
    day: String,
    combo: String,
    count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct LocalSnapshot {
    version: u64,
    meta: SnapshotMeta,
    config_toml: String,
    achievements: Vec<AchievementRow>,
    apps: Vec<SyncAppRow>,
    sync_device: Vec<SyncDeviceRow>,
    sync_day: Vec<SyncDayRow>,
    sync_focus: Vec<SyncFocusRow>,
    sync_input: Vec<SyncInputRow>,
    sync_key_hour: Vec<SyncKeyHourRow>,
    sync_shortcut: Vec<SyncShortcutRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackReport {
    pub id: String,
    pub created_at: i64,
    pub achievements: usize,
    pub days: usize,
    pub apps: usize,
}

/// 回滚保护：键是 `day|<device>|<yyyy-mm-dd>`，值是回滚时被忽略的云端内容哈希。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackGuard {
    #[serde(default)]
    pub suppressed_days: BTreeMap<String, String>,
}

pub fn guard_path(state_path: &Path) -> PathBuf {
    state_path.with_file_name("rollback_guard.json")
}

pub fn load_guard(path: &Path) -> RollbackGuard {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_guard(path: &Path, guard: &RollbackGuard) -> Result<()> {
    let text = serde_json::to_string(guard)
        .map_err(|e| SyncError::new(format!("保存回滚保护失败：{e}")))?;
    write_atomic(path, text.as_bytes())
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| SyncError::new(format!("创建快照目录失败：{e}")))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| SyncError::new(format!("写入快照失败：{e}")))?;
    std::fs::rename(&tmp, path).map_err(|e| SyncError::new(format!("写入快照失败：{e}")))?;
    Ok(())
}

fn snapshot_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn collect_snapshot(
    conn: &Connection,
    config_path: &Path,
    meta: SnapshotMeta,
) -> Result<LocalSnapshot> {
    let config_toml = match std::fs::read_to_string(config_path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(SyncError::new(format!("读取配置失败：{e}"))),
    };
    let db_err = |e: rusqlite::Error| SyncError::new(format!("保存同步快照失败：{e}"));

    let achievements = {
        let mut stmt = conn
            .prepare("SELECT id, COALESCE(progress, 0), unlocked_at FROM achievement ORDER BY id")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(AchievementRow {
                    id: r.get(0)?,
                    progress: r.get(1)?,
                    unlocked_at: r.get(2)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    let apps = {
        let mut stmt = conn
            .prepare(
                "SELECT id, exe_path, exe_name, display_name, first_seen, excluded
                 FROM app WHERE exe_path LIKE 'sync://%' ORDER BY id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SyncAppRow {
                    id: r.get(0)?,
                    exe_path: r.get(1)?,
                    exe_name: r.get(2)?,
                    display_name: r.get(3)?,
                    first_seen: r.get(4)?,
                    excluded: r.get(5)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    let sync_device = {
        let mut stmt = conn
            .prepare("SELECT device, last_seen FROM sync_device ORDER BY device")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SyncDeviceRow {
                    device: r.get(0)?,
                    last_seen: r.get(1)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    let sync_day = {
        let mut stmt = conn
            .prepare("SELECT device, day, hash, layout FROM sync_day ORDER BY device, day")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SyncDayRow {
                    device: r.get(0)?,
                    day: r.get(1)?,
                    hash: r.get(2)?,
                    layout: r.get(3)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    let sync_focus = {
        let mut stmt = conn
            .prepare(
                "SELECT device, day, app_id, start_ts, end_ts FROM sync_focus
                 ORDER BY device, day, start_ts, end_ts, app_id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SyncFocusRow {
                    device: r.get(0)?,
                    day: r.get(1)?,
                    app_id: r.get(2)?,
                    start_ts: r.get(3)?,
                    end_ts: r.get(4)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    let sync_input = {
        let mut stmt = conn
            .prepare(
                "SELECT device, day, app_id, minute_ts, keys, lclick, rclick, mclick, scroll, mouse_mm
                 FROM sync_input ORDER BY device, day, app_id",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SyncInputRow {
                    device: r.get(0)?,
                    day: r.get(1)?,
                    app_id: r.get(2)?,
                    minute_ts: r.get(3)?,
                    keys: r.get(4)?,
                    lclick: r.get(5)?,
                    rclick: r.get(6)?,
                    mclick: r.get(7)?,
                    scroll: r.get(8)?,
                    mouse_mm: r.get(9)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    let sync_key_hour = {
        let mut stmt = conn
            .prepare(
                "SELECT device, day, hour_ts, vk, count FROM sync_key_hour
                 ORDER BY device, day, hour_ts, vk",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SyncKeyHourRow {
                    device: r.get(0)?,
                    day: r.get(1)?,
                    hour_ts: r.get(2)?,
                    vk: r.get(3)?,
                    count: r.get(4)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    let sync_shortcut = {
        let mut stmt = conn
            .prepare(
                "SELECT device, day, combo, count FROM sync_shortcut ORDER BY device, day, combo",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SyncShortcutRow {
                    device: r.get(0)?,
                    day: r.get(1)?,
                    combo: r.get(2)?,
                    count: r.get(3)?,
                })
            })
            .map_err(db_err)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?
    };
    Ok(LocalSnapshot {
        version: SNAPSHOT_VERSION,
        meta,
        config_toml,
        achievements,
        apps,
        sync_device,
        sync_day,
        sync_focus,
        sync_input,
        sync_key_hour,
        sync_shortcut,
    })
}

/// 保存一份同步前快照，返回元信息。自动裁剪只保留最近 [`MAX_SNAPSHOTS`] 份。
pub fn capture(
    conn: &Connection,
    config_path: &Path,
    dir: &Path,
    now_ms: i64,
    reason: &str,
) -> Result<SnapshotMeta> {
    let id = format!("{now_ms}-{}", &new_id()[..8]);
    let meta = SnapshotMeta {
        id: id.clone(),
        created_at: now_ms,
        reason: reason.to_owned(),
        summary: String::new(),
    };
    let snapshot = collect_snapshot(conn, config_path, meta.clone())?;
    let text = serde_json::to_string(&snapshot)
        .map_err(|e| SyncError::new(format!("保存同步快照失败：{e}")))?;
    write_atomic(&snapshot_path(dir, &id), text.as_bytes())?;
    prune(dir, MAX_SNAPSHOTS)?;
    Ok(meta)
}

pub fn update_summary(dir: &Path, id: &str, summary: &str) -> Result<()> {
    if !valid_id(id) {
        return Err(SyncError::new("同步快照标识无效"));
    }
    let path = snapshot_path(dir, id);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(());
    };
    let mut snapshot: LocalSnapshot =
        serde_json::from_str(&text).map_err(|_| SyncError::new("同步快照损坏"))?;
    snapshot.meta.summary = summary.to_owned();
    let text = serde_json::to_string(&snapshot)
        .map_err(|e| SyncError::new(format!("保存同步快照失败：{e}")))?;
    write_atomic(&path, text.as_bytes())
}

pub fn discard(dir: &Path, id: &str) {
    if valid_id(id) {
        let _ = std::fs::remove_file(snapshot_path(dir, id));
    }
}

fn parse_snapshot(text: &str) -> Result<LocalSnapshot> {
    let snapshot: LocalSnapshot =
        serde_json::from_str(text).map_err(|_| SyncError::new("同步快照损坏"))?;
    if snapshot.version != SNAPSHOT_VERSION {
        return Err(SyncError::new("同步快照版本不兼容"));
    }
    if !valid_id(&snapshot.meta.id) {
        return Err(SyncError::new("同步快照标识无效"));
    }
    Ok(snapshot)
}

pub fn load(dir: &Path, id: &str) -> Result<LocalSnapshotMetaOnly> {
    Ok(load_snapshot(dir, id)?.meta)
}

/// 读取完整快照（内部类型），供回滚使用。
fn load_snapshot(dir: &Path, id: &str) -> Result<LocalSnapshot> {
    if !valid_id(id) {
        return Err(SyncError::new("同步快照标识无效"));
    }
    let text = std::fs::read_to_string(snapshot_path(dir, id))
        .map_err(|_| SyncError::new("同步快照不存在或已过期"))?;
    parse_snapshot(&text)
}

pub type LocalSnapshotMetaOnly = SnapshotMeta;

pub fn list(dir: &Path) -> Result<Vec<SnapshotMeta>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(SyncError::new(format!("读取同步快照失败：{e}"))),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(snapshot) = parse_snapshot(&text) {
            out.push(snapshot.meta);
        }
    }
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
    Ok(out)
}

fn prune(dir: &Path, keep: usize) -> Result<()> {
    let mut metas = list(dir)?;
    if metas.len() <= keep {
        return Ok(());
    }
    metas.truncate(keep);
    let keep_ids: BTreeSet<&str> = metas.iter().map(|m| m.id.as_str()).collect();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && !keep_ids.contains(stem)
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    Ok(())
}

/// 当前数据库里 `sync_day` 的哈希表：`day|device|day` → 内容哈希。
pub fn current_remote_day_hashes(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let mut stmt = conn
        .prepare("SELECT device, day, hash FROM sync_day")
        .map_err(|e| SyncError::new(format!("读取同步副本失败：{e}")))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| SyncError::new(format!("读取同步副本失败：{e}")))?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (device, day, hash) =
            row.map_err(|e| SyncError::new(format!("读取同步副本失败：{e}")))?;
        out.insert(format!("day|{device}|{day}"), hash);
    }
    Ok(out)
}

/// 从快照与当前副本状态计算回滚保护（只覆盖会被回滚掉的云端设备日变化）。
pub fn guard_from_rollback(
    current: &BTreeMap<String, String>,
    snapshot_id: &str,
    dir: &Path,
) -> Result<RollbackGuard> {
    let snapshot = load_snapshot(dir, snapshot_id)?;
    let saved: BTreeMap<String, String> = snapshot
        .sync_day
        .iter()
        .map(|d| (format!("day|{}|{}", d.device, d.day), d.hash.clone()))
        .collect();
    let mut guard = RollbackGuard::default();
    for (key, hash) in current {
        if saved.get(key) != Some(hash) {
            guard.suppressed_days.insert(key.clone(), hash.clone());
        }
    }
    Ok(guard)
}

/// 回滚到指定快照：恢复 `achievement`、`sync_*` 副本和 `sync://` 虚拟应用，并写回 `config.toml`。
pub fn rollback(
    conn: &Connection,
    config_path: &Path,
    dir: &Path,
    id: &str,
) -> Result<RollbackReport> {
    let snapshot = load_snapshot(dir, id)?;
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .map_err(|e| SyncError::new(format!("回滚同步快照失败：{e}")))?;
    let db_err = |e: rusqlite::Error| SyncError::new(format!("回滚同步快照失败：{e}"));

    for table in [
        "sync_shortcut",
        "sync_key_hour",
        "sync_input",
        "sync_focus",
        "sync_day",
        "sync_device",
    ] {
        tx.execute(&format!("DELETE FROM {table}"), [])
            .map_err(db_err)?;
    }
    tx.execute("DELETE FROM app WHERE exe_path LIKE 'sync://%'", [])
        .map_err(db_err)?;
    tx.execute("DELETE FROM achievement", []).map_err(db_err)?;

    for row in &snapshot.achievements {
        tx.execute(
            "INSERT INTO achievement(id, progress, unlocked_at) VALUES (?1, ?2, ?3)",
            params![row.id, row.progress, row.unlocked_at],
        )
        .map_err(db_err)?;
    }

    // 恢复虚拟应用，并处理旧 id 已被其他应用占用的情况。
    let mut used_ids: BTreeSet<i64> = {
        let mut stmt = tx.prepare("SELECT id FROM app").map_err(db_err)?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0)).map_err(db_err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(db_err)?
    };
    let mut app_map: BTreeMap<i64, i64> = BTreeMap::new();
    for app in &snapshot.apps {
        let new_id = if used_ids.contains(&app.id) {
            tx.execute(
                "INSERT INTO app(exe_path, exe_name, display_name, icon, excluded, first_seen)
                 VALUES (?1, ?2, ?3, NULL, ?4, ?5)",
                params![
                    app.exe_path,
                    app.exe_name,
                    app.display_name,
                    app.excluded,
                    app.first_seen
                ],
            )
            .map_err(db_err)?;
            tx.last_insert_rowid()
        } else {
            tx.execute(
                "INSERT INTO app(id, exe_path, exe_name, display_name, icon, excluded, first_seen)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6)",
                params![
                    app.id,
                    app.exe_path,
                    app.exe_name,
                    app.display_name,
                    app.excluded,
                    app.first_seen
                ],
            )
            .map_err(db_err)?;
            app.id
        };
        used_ids.insert(new_id);
        app_map.insert(app.id, new_id);
    }
    let mapped = |old: i64| app_map.get(&old).copied().unwrap_or(old);

    for row in &snapshot.sync_device {
        tx.execute(
            "INSERT INTO sync_device(device, last_seen) VALUES (?1, ?2)",
            params![row.device, row.last_seen],
        )
        .map_err(db_err)?;
    }
    for row in &snapshot.sync_day {
        tx.execute(
            "INSERT INTO sync_day(device, day, hash, layout) VALUES (?1, ?2, ?3, ?4)",
            params![row.device, row.day, row.hash, row.layout],
        )
        .map_err(db_err)?;
    }
    for row in &snapshot.sync_focus {
        tx.execute(
            "INSERT INTO sync_focus(device, day, app_id, start_ts, end_ts) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![row.device, row.day, mapped(row.app_id), row.start_ts, row.end_ts],
        )
        .map_err(db_err)?;
    }
    for row in &snapshot.sync_input {
        tx.execute(
            "INSERT INTO sync_input(device, day, app_id, minute_ts, keys, lclick, rclick, mclick, scroll, mouse_mm)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.device,
                row.day,
                mapped(row.app_id),
                row.minute_ts,
                row.keys,
                row.lclick,
                row.rclick,
                row.mclick,
                row.scroll,
                row.mouse_mm
            ],
        )
        .map_err(db_err)?;
    }
    for row in &snapshot.sync_key_hour {
        tx.execute(
            "INSERT INTO sync_key_hour(device, day, hour_ts, vk, count) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![row.device, row.day, row.hour_ts, row.vk, row.count],
        )
        .map_err(db_err)?;
    }
    for row in &snapshot.sync_shortcut {
        tx.execute(
            "INSERT INTO sync_shortcut(device, day, combo, count) VALUES (?1, ?2, ?3, ?4)",
            params![row.device, row.day, row.combo, row.count],
        )
        .map_err(db_err)?;
    }
    tx.commit().map_err(db_err)?;

    // 配置原文写回（与 Config::save 一样使用临时文件 + 改名）。
    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| SyncError::new(format!("写入配置失败：{e}")))?;
    }
    let tmp = config_path.with_extension("toml.tmp");
    std::fs::write(&tmp, snapshot.config_toml.as_bytes())
        .map_err(|e| SyncError::new(format!("写入配置失败：{e}")))?;
    std::fs::rename(&tmp, config_path).map_err(|e| SyncError::new(format!("写入配置失败：{e}")))?;

    Ok(RollbackReport {
        id: snapshot.meta.id,
        created_at: snapshot.meta.created_at,
        achievements: snapshot.achievements.len(),
        days: snapshot.sync_day.len(),
        apps: snapshot.apps.len(),
    })
}

/// 供预览 / 调试：把快照对象渲染为 JSON（不包含用户路径）。
#[allow(dead_code)]
pub fn debug_json(meta: &SnapshotMeta) -> Value {
    serde_json::json!({
        "id": meta.id,
        "created_at": meta.created_at,
        "reason": meta.reason,
        "summary": meta.summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_core::Db;
    use echo_core::config::Config;
    use echo_core::model::NewApp;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "echo-sync-snap-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn capture_and_rollback_restores_config_achievements_and_remote_days() {
        let root = temp_dir("basic");
        let cfg_path = root.join("config.toml");
        let dir = root.join("snapshots");
        let mut cfg = Config::default();
        cfg.appearance.theme = echo_core::config::ThemeMode::Light;
        cfg.save(&cfg_path).unwrap();

        let db = Db::open_in_memory().unwrap();
        let local_app = db
            .ensure_app(
                &NewApp {
                    exe_path: "C:\\Apps\\Code.exe".into(),
                    exe_name: "Code.exe".into(),
                    display_name: None,
                    icon: None,
                },
                0,
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO achievement(id, progress, unlocked_at) VALUES ('keys_1m', 10, NULL)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO app(id, exe_path, exe_name, display_name, icon, excluded, first_seen)
                 VALUES (100, 'sync://game.exe', 'Game.exe', 'Game', NULL, 0, 5)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO sync_device(device, last_seen) VALUES ('b', 100)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO sync_day(device, day, hash, layout) VALUES ('b', '2026-01-01', 'h1', 'l')",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO sync_focus(device, day, app_id, start_ts, end_ts)
                 VALUES ('b', '2026-01-01', 100, 10, 20)",
                [],
            )
            .unwrap();
        let _ = local_app;

        let meta = capture(db.conn(), &cfg_path, &dir, 1000, "同步前自动快照").unwrap();
        assert_eq!(list(&dir).unwrap().len(), 1);

        // 模拟合并改写
        cfg.appearance.theme = echo_core::config::ThemeMode::Dark;
        cfg.save(&cfg_path).unwrap();
        db.conn()
            .execute(
                "UPDATE achievement SET progress = 999, unlocked_at = 123 WHERE id = 'keys_1m'",
                [],
            )
            .unwrap();
        db.conn().execute("DELETE FROM sync_focus", []).unwrap();
        db.conn()
            .execute(
                "INSERT INTO achievement(id, progress) VALUES ('first_echo', 1)",
                [],
            )
            .unwrap();
        db.conn()
            .execute("DELETE FROM app WHERE id = 100", [])
            .unwrap();
        db.conn()
            .execute("INSERT INTO sync_focus(device, day, app_id, start_ts, end_ts) VALUES ('b','2026-01-02', ?, 30, 40)", [local_app])
            .unwrap();

        let report = rollback(db.conn(), &cfg_path, &dir, &meta.id).unwrap();
        assert_eq!(report.achievements, 1);
        assert_eq!(report.days, 1);
        assert_eq!(report.apps, 1);
        assert_eq!(
            Config::load(&cfg_path).unwrap().appearance.theme,
            echo_core::config::ThemeMode::Light
        );
        let (progress, unlocked): (i64, Option<i64>) = db
            .conn()
            .query_row(
                "SELECT progress, unlocked_at FROM achievement WHERE id='keys_1m'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((progress, unlocked), (10, None));
        let count: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM achievement", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let focus: (i64, i64, i64) = db
            .conn()
            .query_row("SELECT app_id, start_ts, end_ts FROM sync_focus", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(focus, (100, 10, 20));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn guard_marks_only_changed_remote_days() {
        let root = temp_dir("guard");
        let cfg_path = root.join("config.toml");
        let dir = root.join("snapshots");
        Config::default().save(&cfg_path).unwrap();
        let db = Db::open_in_memory().unwrap();
        db.conn()
            .execute(
                "INSERT INTO sync_day(device, day, hash, layout) VALUES ('b','2026-01-01','h1','l')",
                [],
            )
            .unwrap();
        let meta = capture(db.conn(), &cfg_path, &dir, 1000, "快照").unwrap();
        db.conn()
            .execute(
                "UPDATE sync_day SET hash='h2' WHERE device='b' AND day='2026-01-01'",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO sync_day(device, day, hash, layout) VALUES ('b','2026-01-02','h3','l')",
                [],
            )
            .unwrap();
        let current = current_remote_day_hashes(db.conn()).unwrap();
        let guard = guard_from_rollback(&current, &meta.id, &dir).unwrap();
        assert_eq!(
            guard
                .suppressed_days
                .get("day|b|2026-01-01")
                .map(String::as_str),
            Some("h2")
        );
        assert_eq!(
            guard
                .suppressed_days
                .get("day|b|2026-01-02")
                .map(String::as_str),
            Some("h3")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_keeps_latest_snapshots() {
        let root = temp_dir("prune");
        let cfg_path = root.join("config.toml");
        let dir = root.join("snapshots");
        Config::default().save(&cfg_path).unwrap();
        let db = Db::open_in_memory().unwrap();
        for i in 0..25 {
            capture(db.conn(), &cfg_path, &dir, 1000 + i, "快照").unwrap();
        }
        let metas = list(&dir).unwrap();
        assert_eq!(metas.len(), MAX_SNAPSHOTS);
        assert_eq!(metas[0].created_at, 1024);
    }
}

//! 多端同步服务：连接设置、预览合并结果，以及 daemon 后台线程调用的同步入口。
//!
//! 同步由 daemon 的后台线程执行（见 `echo-daemon::sync`）；界面进程只在「预览 / 保存」时
//! 直接调用 [`preview`]（走同一把跨进程互斥锁）。两边共用本模块，不复制合并逻辑。

use std::collections::BTreeSet;
use std::path::Path;

use echo_core::Db;
use echo_core::config::{Config, Sync as SyncSettings, SyncProvider};
use echo_core::paths;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::document::{SyncDocument, SyncSlot};
use crate::error::{Result, SyncError};
use crate::exchange::{PreviewResult, SyncExchange, UpstreamWebDavExchange};
use crate::json::{canonical_string, json_sha256, sha256_hex};
use crate::snapshot::{
    ApplyReport, Snapshot, apply_local_changes, apply_snapshot_guarded, capture_local,
    day_key_parts, is_local_key,
};
use crate::snapshots::{self, RollbackReport, SnapshotMeta};
use crate::store::{
    self, Credentials, StateFile, SyncStatus, acquire_lock, load_credentials, save_credentials,
    save_status,
};
use crate::webdav::RemoteStore;

const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPreview {
    pub revision: String,
    pub endpoint: String,
    pub mode: String,
    pub local_days: usize,
    pub cloud_days: usize,
    pub cloud_devices: usize,
    pub merged_days: usize,
    /// 云端将更新到本机的设置 / 成就项数
    pub merged_changes: usize,
    /// 合并后将从本机移除的项数（本机删除会传播到其他设备）
    pub local_removals: usize,
    pub summary: String,
    /// 预览过程中云盘轮换后的新凭据（界面收到后替换内存中的凭据，不直接写入磁盘）。
    #[serde(skip)]
    pub updated_credentials: Option<Credentials>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub status: SyncStatus,
    pub config_changed: bool,
    pub uploaded: bool,
}

fn now_status(
    phase: &str,
    message: impl Into<String>,
    last_success: Option<i64>,
    now: i64,
) -> SyncStatus {
    SyncStatus {
        phase: phase.into(),
        message: message.into(),
        last_success,
        updated_at: now,
    }
}

fn prev_last_success(state_path: &Path, profile: &str) -> Option<i64> {
    StateFile::load(state_path)
        .ok()
        .and_then(|s| s.profiles.get(profile).and_then(|p| p.last_success))
        .or_else(|| store::load_status(&store::status_path().unwrap_or_default()).last_success)
}

fn open_db_for_capture(db_path: &Path) -> Result<Db> {
    if db_path.exists() {
        Db::open_readonly(db_path).map_err(|e| SyncError::new(format!("打开数据库失败：{e}")))
    } else {
        Db::open_in_memory().map_err(|e| SyncError::new(format!("打开数据库失败：{e}")))
    }
}

/// 生成包含本地改动的合并前文档（预览用；不写入本机状态）。
fn local_document_for_preview(
    state: &StateFile,
    profile_id: &str,
    local: &Snapshot,
    now_ms: i64,
) -> Result<(SyncDocument, bool)> {
    let saved = state.profiles.get(profile_id);
    let actor = saved.map_or(state.device_id.as_str(), |p| p.actor.as_str());
    let mut doc = saved.map(|p| p.document.clone()).unwrap_or_default();
    let baseline = saved.map(|p| &p.baseline).cloned().unwrap_or_default();
    apply_local_changes(&mut doc, local, &baseline, actor, now_ms, saved.is_none())?;
    Ok((doc, saved.is_some_and(|p| p.upstream_established)))
}

fn count_days(snapshot: &Snapshot, actor: Option<&str>, own_actor: &str) -> usize {
    snapshot
        .values
        .keys()
        .filter_map(|key| day_key_parts(key))
        .filter(|(dev, _)| match actor {
            Some(want) => *dev == want,
            None => *dev != own_actor,
        })
        .count()
}

fn summarize(preview: &SyncPreview, has_remote: bool) -> String {
    if !has_remote {
        return format!(
            "云端还没有同步记录。保存后将上传本地 {} 天的使用汇总和设置。",
            preview.local_days
        );
    }
    let mut text = format!(
        "本地 {} 天 · 云端 {} 天（{} 台其他设备）· 合并后 {} 天",
        preview.local_days, preview.cloud_days, preview.cloud_devices, preview.merged_days
    );
    if preview.merged_changes > 0 {
        text.push_str(&format!(
            " · 将更新本机设置 / 成就 {} 项",
            preview.merged_changes
        ));
    }
    if preview.local_removals > 0 {
        text.push_str(&format!(" · 移除本机 {} 项", preview.local_removals));
    }
    text.push('。');
    text
}

// ---------------------------------------------------------------- 预览

/// 界面进程用：读取本机配置 / 数据库 / DPAPI 凭据，连接 draft 里的 WebDAV 做一次只读预览。
pub fn preview(
    cfg: &Config,
    settings: &SyncSettings,
    credentials: &Credentials,
    now: i64,
) -> Result<SyncPreview> {
    let db_path = paths::db_path().map_err(|e| SyncError::new(format!("无法定位数据目录：{e}")))?;
    let state_path = store::state_path()?;
    let remote = crate::providers::create_store(settings, credentials)?;
    let mut preview = preview_with_store(
        cfg,
        settings,
        &credentials.username,
        &db_path,
        &state_path,
        remote.as_ref(),
        now,
    )?;
    preview.updated_credentials = remote.updated_credentials();
    Ok(preview)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn preview_with_store<R: RemoteStore + ?Sized>(
    cfg: &Config,
    settings: &SyncSettings,
    username: &str,
    db_path: &Path,
    state_path: &Path,
    store: &R,
    now: i64,
) -> Result<SyncPreview> {
    let _lock = acquire_lock(LOCK_TIMEOUT)?;
    let db = open_db_for_capture(db_path)?;
    let mut state = StateFile::load(state_path)?;
    if !crate::document::is_actor(&state.device_id) {
        state.device_id = crate::new_id();
    }
    let profile_id = if settings.profile.is_empty() {
        crate::new_id()
    } else {
        settings.profile.clone()
    };
    let actor = state
        .profiles
        .get(&profile_id)
        .map_or(state.device_id.as_str(), |p| p.actor.as_str());
    let local = capture_local(db.conn(), cfg, actor, now)?;
    let (doc, require_journal) =
        local_document_for_preview(&state, &profile_id, &local, now * 1000)?;

    let (merged, remote_snapshot, exchange_revision) = match settings.provider {
        SyncProvider::WebDav => {
            let ex = UpstreamWebDavExchange::new(store);
            let PreviewResult {
                document,
                remote,
                revision,
            } = ex.preview(&doc, require_journal)?;
            (document, remote.map(|p| p.snapshot), revision)
        }
        _ => {
            let ex = SyncExchange::new(store);
            let slots = ex.read_all(false)?;
            let mut merged = doc.clone();
            let mut remote_doc = SyncDocument::new();
            for slot in slots.values() {
                merged.merge(&slot.document)?;
                remote_doc.merge(&slot.document)?;
            }
            let remote_snapshot = Snapshot::from_document(&remote_doc)?;
            let slot_list: Vec<Value> = slots
                .values()
                .map(|s| json!([s.device, s.sequence, json_sha256(&s.document.to_json())]))
                .collect();
            (
                merged,
                Some(remote_snapshot),
                json_sha256(&Value::Array(slot_list)),
            )
        }
    };
    let desired = Snapshot::from_document(&merged)?;

    let own_actor = actor.to_owned();
    let local_days = count_days(&local, Some(&own_actor), &own_actor);
    let cloud_days = remote_snapshot
        .as_ref()
        .map_or(0, |s| count_days(s, None, &own_actor));
    let merged_days = count_days(&desired, None, ""); // 所有设备（包括本机）
    let devices: BTreeSet<&str> = desired
        .values
        .keys()
        .filter_map(|k| day_key_parts(k))
        .filter(|(dev, _)| *dev != own_actor)
        .map(|(dev, _)| dev)
        .collect();
    let merged_changes = desired
        .values
        .iter()
        .filter(|(key, value)| {
            (key.starts_with("cfg|") || key.starts_with("ach|"))
                && local.values.get(*key) != Some(*value)
        })
        .count();
    let local_removals = local
        .values
        .keys()
        .filter(|key| is_local_key(key, &own_actor) && !desired.values.contains_key(*key))
        .count();

    let revision = sha256_hex(
        canonical_string(&json!([
            settings.endpoint.trim(),
            username,
            settings.provider.as_str(),
            settings.allow_insecure_tls,
            profile_id,
            exchange_revision,
            local.to_json(),
        ]))
        .as_bytes(),
    );
    let mut preview = SyncPreview {
        revision,
        endpoint: settings.endpoint.trim().to_owned(),
        mode: settings.provider.as_str().to_owned(),
        local_days,
        cloud_days,
        cloud_devices: devices.len(),
        merged_days,
        merged_changes,
        local_removals,
        summary: String::new(),
        updated_credentials: None,
    };
    let has_remote = remote_snapshot
        .as_ref()
        .is_some_and(|s| !s.values.is_empty());
    preview.summary = summarize(&preview, has_remote);
    Ok(preview)
}

// ---------------------------------------------------------------- 同步

fn read_config(config_path: &Path) -> Result<Config> {
    match Config::load(config_path) {
        Ok(cfg) => Ok(cfg),
        Err(e) => Err(SyncError::new(format!("读取配置失败：{e}"))),
    }
}

/// daemon 后台线程调用的同步入口（读取 `config.toml` 与 DPAPI 凭据）。
pub fn sync_now(config_path: &Path, db_path: &Path, now: i64) -> Result<SyncOutcome> {
    let cfg = read_config(config_path)?;
    let state_path = store::state_path()?;
    let status_path = store::status_path()?;

    if !cfg.sync.enabled || !cfg.sync.is_configured() {
        let status = SyncStatus::default();
        let _ = save_status(&status);
        return Ok(SyncOutcome {
            status,
            config_changed: false,
            uploaded: false,
        });
    }

    let profile = cfg.sync.profile.clone();
    let creds = match load_credentials() {
        Ok(Some(c)) => c,
        Ok(None) => {
            let msg = "尚未保存同步凭据，请先在设置里填写并保存";
            let status = SyncStatus::error(msg, prev_last_success(&state_path, &profile), now);
            let _ = save_status(&status);
            return Err(SyncError::new(msg));
        }
        Err(e) => {
            let status =
                SyncStatus::error(e.to_string(), prev_last_success(&state_path, &profile), now);
            let _ = save_status(&status);
            return Err(e);
        }
    };

    let result = (|| -> Result<SyncOutcome> {
        let _lock = acquire_lock(LOCK_TIMEOUT)?;
        let last = prev_last_success(&state_path, &profile);
        save_status(&now_status("syncing", "正在合并多端记录…", last, now))?;
        let remote = crate::providers::create_store(&cfg.sync, &creds)?;
        let outcome = sync_with_store(
            config_path,
            db_path,
            &state_path,
            &status_path,
            remote.as_ref(),
            now,
        );
        if let Some(updated) = remote.updated_credentials() {
            let _ = save_credentials(&updated);
        }
        outcome
    })();

    if let Err(e) = &result {
        let last = prev_last_success(&state_path, &profile);
        let _ = save_status(&SyncStatus::error(e.to_string(), last, now));
    }
    result
}

/// 云端合并应用到本机前先保存快照；没有实际变化就丢弃，避免产生空快照。
fn apply_merged_with_snapshot(
    db: &Db,
    config_path: &Path,
    cfg: &mut Config,
    desired: &Snapshot,
    actor: &str,
    now: i64,
    state_path: &Path,
) -> Result<ApplyReport> {
    let dir = state_path.with_file_name("snapshots");
    let guard = snapshots::load_guard(&snapshots::guard_path(state_path));
    let meta = snapshots::capture(
        db.conn(),
        config_path,
        &dir,
        now * 1000,
        "云端同步合并前自动快照",
    )?;
    let report = apply_snapshot_guarded(
        db.conn(),
        config_path,
        cfg,
        desired,
        actor,
        now,
        &guard.suppressed_days,
    )?;
    let changed =
        report.config_changed || report.achievements_applied > 0 || report.days_applied > 0;
    if changed {
        let mut parts = Vec::new();
        if report.config_changed {
            parts.push("设置已更新".to_owned());
        }
        if report.achievements_applied > 0 {
            parts.push(format!("成就 {} 项", report.achievements_applied));
        }
        if report.days_applied > 0 {
            parts.push(format!("其他设备数据 {} 天", report.days_applied));
        }
        let _ = snapshots::update_summary(&dir, &meta.id, &parts.join(" · "));
    } else {
        snapshots::discard(&dir, &meta.id);
    }
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn sync_with_store<R: RemoteStore + ?Sized>(
    config_path: &Path,
    db_path: &Path,
    state_path: &Path,
    status_path: &Path,
    store: &R,
    now: i64,
) -> Result<SyncOutcome> {
    // 每次同步都从磁盘重新读取配置：云端可能刚合并改写了 config.toml，或用户在设置里改过。
    let mut cfg = read_config(config_path)?;
    let profile_id = cfg.sync.profile.clone();
    if profile_id.is_empty() {
        return Err(SyncError::new("同步配置尚未完成，请重新保存同步设置"));
    }
    let db = Db::open(db_path).map_err(|e| SyncError::new(format!("打开数据库失败：{e}")))?;
    let mut state = StateFile::load(state_path)?;
    if !crate::document::is_actor(&state.device_id) {
        state.device_id = crate::new_id();
    }

    // 先把本地变化写进文档并保存，即使网络失败也不会丢。
    let first_capture = state
        .profiles
        .get(&profile_id)
        .is_none_or(|p| p.baseline.is_empty() && p.document.records.is_empty());
    let changes = {
        let profile = state.profile_mut(&profile_id);
        let local = capture_local(db.conn(), &cfg, &profile.actor, now)?;
        let changes = apply_local_changes(
            &mut profile.document,
            &local,
            &profile.baseline,
            &profile.actor,
            now * 1000,
            first_capture,
        )?;
        profile.baseline = local;
        changes
    };
    state.save(state_path)?;

    let actor = state.profiles[&profile_id].actor.clone();
    let local_doc = state.profiles[&profile_id].document.clone();
    let upstream_established = state.profiles[&profile_id].upstream_established;
    let mut sequence = state.profiles[&profile_id].sequence;
    let mut published = state.profiles[&profile_id].published.clone();

    let mut uploaded = false;
    let config_changed: bool;
    let merged_doc: SyncDocument;
    match cfg.sync.provider {
        SyncProvider::WebDav => {
            let ex = UpstreamWebDavExchange::new(store);
            let mut merged = ex.sync(&local_doc, upstream_established, now * 1000)?;
            merged.merge(&local_doc)?;
            let desired = Snapshot::from_document(&merged)?;
            state.profile_mut(&profile_id).pending = Some(desired.clone());
            state.save(state_path)?;
            let report = apply_merged_with_snapshot(
                &db,
                config_path,
                &mut cfg,
                &desired,
                &actor,
                now,
                state_path,
            )?;
            config_changed = report.config_changed;
            let profile = state.profile_mut(&profile_id);
            profile.document = merged.clone();
            profile.baseline = desired;
            profile.pending = None;
            profile.upstream_established = true;
            profile.last_success = Some(now);
            merged_doc = merged;
            uploaded = true;
        }
        provider => {
            let ex = SyncExchange::new(store);
            let slots = ex.read_all(provider != SyncProvider::WebDavCompat)?;
            let mut merged = local_doc.clone();
            for slot in slots.values() {
                merged.merge(&slot.document)?;
            }
            let desired = Snapshot::from_document(&merged)?;
            state.profile_mut(&profile_id).pending = Some(desired.clone());
            state.save(state_path)?;
            let report = apply_merged_with_snapshot(
                &db,
                config_path,
                &mut cfg,
                &desired,
                &actor,
                now,
                state_path,
            )?;
            config_changed = report.config_changed;
            if let Some(own) = slots.get(&actor)
                && own.sequence > sequence
            {
                sequence = own.sequence;
            }
            let fingerprint = json_sha256(&merged.to_json());
            let did_publish = fingerprint != published || !slots.contains_key(&actor);
            if did_publish {
                let outgoing = SyncSlot {
                    device: actor.clone(),
                    sequence: sequence + 1,
                    document: merged.clone(),
                };
                ex.publish(&outgoing)?;
                sequence = outgoing.sequence;
                published = fingerprint;
                uploaded = true;
            }
            let profile = state.profile_mut(&profile_id);
            profile.sequence = sequence;
            profile.published = published;
            profile.document = merged.clone();
            profile.baseline = desired;
            profile.pending = None;
            profile.last_success = Some(now);
            merged_doc = merged;
        }
    }
    state.current = profile_id;
    state.save(state_path)?;
    let merged_visible = merged_doc.visible().len();
    let message = format!("同步完成 · 合并 {merged_visible} 条记录（本地改动 {changes} 条）");
    let status = SyncStatus::ok(message, now, now);
    store::write_status_at(status_path, &status)?;
    Ok(SyncOutcome {
        status,
        config_changed,
        uploaded,
    })
}

/// 列出可用的同步前快照（新的在前）。
pub fn list_snapshots() -> Result<Vec<SnapshotMeta>> {
    snapshots::list(&store::snapshots_dir()?)
}

/// 回滚到指定快照；调用方负责重新加载配置并通知后台重载。
pub fn rollback_snapshot(id: &str) -> Result<RollbackReport> {
    let _lock = acquire_lock(LOCK_TIMEOUT)?;
    let config_path =
        paths::config_path().map_err(|e| SyncError::new(format!("无法定位配置目录：{e}")))?;
    let db_path = paths::db_path().map_err(|e| SyncError::new(format!("无法定位数据目录：{e}")))?;
    let state_path = store::state_path()?;
    rollback_snapshot_at(&config_path, &db_path, &state_path, id)
}

pub(crate) fn rollback_snapshot_at(
    config_path: &Path,
    db_path: &Path,
    state_path: &Path,
    id: &str,
) -> Result<RollbackReport> {
    let dir = state_path.with_file_name("snapshots");
    let db = Db::open(db_path).map_err(|e| SyncError::new(format!("打开数据库失败：{e}")))?;
    let current = snapshots::current_remote_day_hashes(db.conn())?;
    let guard = snapshots::guard_from_rollback(&current, id, &dir)?;
    let report = snapshots::rollback(db.conn(), config_path, &dir, id)?;
    snapshots::save_guard(&snapshots::guard_path(state_path), &guard)?;
    Ok(report)
}

/// 供设置页「立即同步」后的状态显示：读取状态文件（没有就返回未启用）。
pub fn current_status() -> SyncStatus {
    store::status_path()
        .map(|p| store::load_status(&p))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use echo_core::config::SyncProvider;
    use echo_core::model::{FlushBatch, FocusSpan, NewApp};

    use crate::webdav::{RemoteFile, WriteCondition};

    fn actor(c: char) -> String {
        c.to_string().repeat(32)
    }

    #[derive(Default)]
    struct MemoryStore {
        files: RefCell<BTreeMap<String, (Vec<u8>, String)>>,
        seq: RefCell<u64>,
    }

    impl RemoteStore for MemoryStore {
        fn prepare(&self) -> Result<()> {
            Ok(())
        }
        fn list(&self) -> Result<Vec<String>> {
            Ok(self.files.borrow().keys().cloned().collect())
        }
        fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
            match self.files.borrow().get(name) {
                None => Ok(RemoteFile::default()),
                Some((bytes, etag)) => {
                    if bytes.len() > limit {
                        return Err(SyncError::new("WebDAV 同步文件超过大小限制"));
                    }
                    Ok(RemoteFile {
                        bytes: Some(bytes.clone()),
                        etag: Some(etag.clone()),
                    })
                }
            }
        }
        fn write(
            &self,
            name: &str,
            bytes: &[u8],
            condition: WriteCondition<'_>,
            limit: usize,
        ) -> Result<bool> {
            if bytes.len() > limit {
                return Err(SyncError::new("WebDAV 同步文件超过大小限制"));
            }
            let mut files = self.files.borrow_mut();
            match condition {
                WriteCondition::Create if files.contains_key(name) => return Ok(false),
                WriteCondition::Match(etag) => match files.get(name) {
                    Some((_, current)) if current == etag => {}
                    _ => return Ok(false),
                },
                _ => {}
            }
            let mut seq = self.seq.borrow_mut();
            *seq += 1;
            files.insert(name.to_owned(), (bytes.to_vec(), format!("\"{}\"", *seq)));
            Ok(true)
        }
    }

    fn temp_paths(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "echo-sync-service-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (
            dir.join("config.toml"),
            dir.join("echo.db"),
            dir.join("state.json"),
        )
    }

    fn seed_db(db_path: &Path, app: &str, start_ts: i64, end_ts: i64) {
        let mut db = Db::open(db_path).unwrap();
        let a = db
            .ensure_app(
                &NewApp {
                    exe_path: format!("C:\\Apps\\{app}"),
                    exe_name: app.into(),
                    display_name: Some(format!("App {app}")),
                    icon: None,
                },
                0,
            )
            .unwrap();
        db.write_batch(&FlushBatch {
            focus: vec![FocusSpan {
                app_id: a,
                start_ts,
                end_ts,
            }],
            ..Default::default()
        })
        .unwrap();
    }

    fn cfg_with_sync(profile: &str, mode: SyncProvider, enabled: bool) -> Config {
        let mut cfg = Config::default();
        cfg.record.utc_offset_minutes = Some(480);
        cfg.sync.enabled = enabled;
        cfg.sync.endpoint = "https://dav.example.com/echo".into();
        cfg.sync.provider = mode;
        cfg.sync.profile = profile.into();
        cfg
    }

    /// 2026-01-01 09:00 +08:00
    const T1: i64 = 1_767_232_800 + 3600;
    const T2: i64 = T1 + 1800;

    #[test]
    fn two_devices_sync_days_through_compat_slots() {
        let (cfg_a_path, db_a, state_a) = temp_paths("compat-a");
        let (cfg_b_path, db_b, state_b) = temp_paths("compat-b");
        let store = MemoryStore::default();
        seed_db(&db_a, "Code.exe", T1, T2);
        seed_db(&db_b, "Browser.exe", T1 + 7200, T1 + 9000);

        let ca = cfg_with_sync("p", SyncProvider::WebDavCompat, true);
        ca.save(&cfg_a_path).unwrap();
        let cb = cfg_with_sync("p", SyncProvider::WebDavCompat, true);
        cb.save(&cfg_b_path).unwrap();

        let out_a = sync_with_store(
            &cfg_a_path,
            &db_a,
            &state_a,
            &state_a.with_file_name("status.json"),
            &store,
            T2 + 3600,
        )
        .unwrap();
        assert!(out_a.uploaded);
        assert_eq!(out_a.status.phase, "ok");

        let out_b = sync_with_store(
            &cfg_b_path,
            &db_b,
            &state_b,
            &state_b.with_file_name("status.json"),
            &store,
            T2 + 3660,
        )
        .unwrap();
        assert_eq!(out_b.status.phase, "ok");
        let apps = Db::open_readonly(&db_b).unwrap().apps().unwrap();
        assert!(apps.iter().any(|a| a.exe_name == "Code.exe"));

        sync_with_store(
            &cfg_a_path,
            &db_a,
            &state_a,
            &state_a.with_file_name("status.json"),
            &store,
            T2 + 3720,
        )
        .unwrap();
        let apps = Db::open_readonly(&db_a).unwrap().apps().unwrap();
        assert!(apps.iter().any(|a| a.exe_name == "Browser.exe"));

        // 清除 A 的全部数据后同步：A 的当日记录变成墓碑，B 本地的 A 数据也被移除
        {
            let db = Db::open(&db_a).unwrap();
            echo_core::export::delete_all_data(&db).unwrap();
        }
        sync_with_store(
            &cfg_a_path,
            &db_a,
            &state_a,
            &state_a.with_file_name("status.json"),
            &store,
            T2 + 3780,
        )
        .unwrap();
        sync_with_store(
            &cfg_b_path,
            &db_b,
            &state_b,
            &state_b.with_file_name("status.json"),
            &store,
            T2 + 3840,
        )
        .unwrap();
        let db_b_ro = Db::open_readonly(&db_b).unwrap();
        let n: i64 = db_b_ro
            .conn()
            .query_row("SELECT COUNT(*) FROM sync_focus", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn two_devices_sync_through_upstream_journal() {
        let (cfg_a_path, db_a, state_a) = temp_paths("up-a");
        let (cfg_b_path, db_b, state_b) = temp_paths("up-b");
        let store = MemoryStore::default();
        seed_db(&db_a, "Code.exe", T1, T2);
        seed_db(&db_b, "Browser.exe", T1 + 7200, T1 + 9000);

        let ca = cfg_with_sync("p", SyncProvider::WebDav, true);
        ca.save(&cfg_a_path).unwrap();
        let cb = cfg_with_sync("p", SyncProvider::WebDav, true);
        cb.save(&cfg_b_path).unwrap();

        let out_a = sync_with_store(
            &cfg_a_path,
            &db_a,
            &state_a,
            &state_a.with_file_name("status.json"),
            &store,
            T2 + 3600,
        )
        .unwrap();
        assert!(out_a.uploaded);
        let out_b = sync_with_store(
            &cfg_b_path,
            &db_b,
            &state_b,
            &state_b.with_file_name("status.json"),
            &store,
            T2 + 3660,
        )
        .unwrap();
        assert!(out_b.uploaded);
        sync_with_store(
            &cfg_a_path,
            &db_a,
            &state_a,
            &state_a.with_file_name("status.json"),
            &store,
            T2 + 3720,
        )
        .unwrap();
        let apps = Db::open_readonly(&db_a).unwrap().apps().unwrap();
        assert!(apps.iter().any(|a| a.exe_name == "Browser.exe"));
    }

    #[test]
    fn config_and_achievement_changes_sync_both_ways() {
        let (cfg_a_path, db_a, state_a) = temp_paths("cfg-a");
        let (cfg_b_path, db_b, state_b) = temp_paths("cfg-b");
        let store = MemoryStore::default();
        seed_db(&db_a, "Code.exe", T1, T2);
        seed_db(&db_b, "Code.exe", T1, T2);

        let mut ca = cfg_with_sync("p", SyncProvider::WebDav, true);
        ca.appearance.theme = echo_core::config::ThemeMode::Dark;
        ca.reminders.eye.enabled = true;
        ca.save(&cfg_a_path).unwrap();
        let cb = cfg_with_sync("p", SyncProvider::WebDav, true);
        cb.save(&cfg_b_path).unwrap();

        sync_with_store(
            &cfg_a_path,
            &db_a,
            &state_a,
            &state_a.with_file_name("status.json"),
            &store,
            T2 + 3600,
        )
        .unwrap();
        sync_with_store(
            &cfg_b_path,
            &db_b,
            &state_b,
            &state_b.with_file_name("status.json"),
            &store,
            T2 + 3660,
        )
        .unwrap();
        let b_disk = Config::load(&cfg_b_path).unwrap();
        assert_eq!(b_disk.appearance.theme, echo_core::config::ThemeMode::Dark);
        assert!(b_disk.reminders.eye.enabled);
        // 不参与同步的记录规则没有被改掉
        assert_eq!(b_disk.record.day_start_hour, 4);
        assert_eq!(b_disk.sync.provider, SyncProvider::WebDav);

        // B 解锁成就后再同步给 A
        {
            let db = Db::open(&db_b).unwrap();
            db.conn()
                .execute(
                    "INSERT INTO achievement(id, progress, unlocked_at) VALUES ('keys_1m', 1000000, 12345)",
                    [],
                )
                .unwrap();
        }
        sync_with_store(
            &cfg_b_path,
            &db_b,
            &state_b,
            &state_b.with_file_name("status.json"),
            &store,
            T2 + 3720,
        )
        .unwrap();
        sync_with_store(
            &cfg_a_path,
            &db_a,
            &state_a,
            &state_a.with_file_name("status.json"),
            &store,
            T2 + 3780,
        )
        .unwrap();
        let p: i64 = Db::open_readonly(&db_a)
            .unwrap()
            .conn()
            .query_row(
                "SELECT progress FROM achievement WHERE id='keys_1m'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(p, 1_000_000);
    }

    #[test]
    fn preview_reports_counts_and_revision_changes_with_remote_data() {
        let (cfg_path, db_path, state_path) = temp_paths("preview");
        seed_db(&db_path, "Code.exe", T1, T2);
        let cfg = cfg_with_sync("p", SyncProvider::WebDavCompat, false);
        cfg.save(&cfg_path).unwrap();
        let store = MemoryStore::default();
        let p1 = preview_with_store(
            &cfg,
            &cfg.sync,
            "alice",
            &db_path,
            &state_path,
            &store,
            T2 + 3600,
        )
        .unwrap();
        assert_eq!(p1.local_days, 1);
        assert_eq!(p1.cloud_days, 0);
        assert!(p1.summary.contains("云端还没有同步记录"));

        let remote_slot = SyncSlot {
            device: actor('c'),
            sequence: 1,
            document: {
                let mut d = SyncDocument::new();
                let day = json!({
                    "apps": {"game.exe": {"exe": "Game.exe", "label": "Game"}},
                    "spans": [["game.exe", T1, T2]],
                    "inputs": {},
                    "keys": [],
                    "shortcuts": {},
                    "updated_at": T2 * 1000,
                });
                d.change(
                    &format!("day|{}|2026-01-01", actor('c')),
                    Some(day),
                    &actor('c'),
                    T2 * 1000,
                )
                .unwrap();
                d
            },
        };
        let bytes = remote_slot.encode().unwrap();
        store
            .files
            .borrow_mut()
            .insert(remote_slot.filename(), (bytes, "\"1\"".into()));
        let p2 = preview_with_store(
            &cfg,
            &cfg.sync,
            "alice",
            &db_path,
            &state_path,
            &store,
            T2 + 3660,
        )
        .unwrap();
        assert_eq!(p2.cloud_days, 1);
        assert_eq!(p2.cloud_devices, 1);
        assert_eq!(p2.merged_days, 2);
        assert_ne!(p1.revision, p2.revision);
        let _ = cfg_path;
    }

    #[test]
    fn rollback_snapshot_at_restores_local_state_and_guard() {
        let (cfg_path, db_path, state_path) = temp_paths("rollback");
        let mut cfg = cfg_with_sync("p", SyncProvider::WebDav, true);
        cfg.appearance.theme = echo_core::config::ThemeMode::Light;
        cfg.save(&cfg_path).unwrap();
        let db = Db::open(&db_path).unwrap();
        db.conn()
            .execute(
                "INSERT INTO achievement(id, progress, unlocked_at) VALUES ('keys_1m', 10, NULL)",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO sync_day(device, day, hash, layout) VALUES ('b','2026-01-01','old','layout')",
                [],
            )
            .unwrap();
        let dir = state_path.with_file_name("snapshots");
        let meta = snapshots::capture(db.conn(), &cfg_path, &dir, 1_000_000, "自动快照").unwrap();
        // 模拟云端合并改写了本机
        cfg.appearance.theme = echo_core::config::ThemeMode::Dark;
        cfg.save(&cfg_path).unwrap();
        db.conn()
            .execute(
                "UPDATE achievement SET progress = 99, unlocked_at = 5 WHERE id='keys_1m'",
                [],
            )
            .unwrap();
        db.conn()
            .execute(
                "UPDATE sync_day SET hash = 'new' WHERE device='b' AND day='2026-01-01'",
                [],
            )
            .unwrap();

        let report = rollback_snapshot_at(&cfg_path, &db_path, &state_path, &meta.id).unwrap();
        assert_eq!(report.id, meta.id);
        assert_eq!(report.achievements, 1);
        assert_eq!(report.days, 1);
        assert_eq!(
            Config::load(&cfg_path).unwrap().appearance.theme,
            echo_core::config::ThemeMode::Light
        );
        let progress: i64 = db
            .conn()
            .query_row(
                "SELECT progress FROM achievement WHERE id='keys_1m'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(progress, 10);
        let hash: String = db
            .conn()
            .query_row(
                "SELECT hash FROM sync_day WHERE device='b' AND day='2026-01-01'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hash, "old");
        let guard = snapshots::load_guard(&snapshots::guard_path(&state_path));
        assert_eq!(
            guard
                .suppressed_days
                .get("day|b|2026-01-01")
                .map(String::as_str),
            Some("new")
        );
    }

    #[test]
    fn provider_stores_report_missing_credentials() {
        let mut settings = cfg_with_sync("p", SyncProvider::WebDav, true).sync;
        let empty = Credentials {
            username: String::new(),
            password: String::new(),
        };
        for provider in [
            SyncProvider::Ali,
            SyncProvider::Quark,
            SyncProvider::Tianyi,
            SyncProvider::Mobile139,
            SyncProvider::Weiyun,
        ] {
            settings.provider = provider;
            settings.directory = "Echo-云同步".into();
            assert!(
                crate::providers::create_store(&settings, &empty).is_err(),
                "{} 应在缺少凭据时给出提示",
                provider.label()
            );
        }
        settings.provider = SyncProvider::Ftp;
        settings.endpoint = "ftp://host/Echo/".into();
        assert!(crate::providers::create_store(&settings, &empty).is_err());
        settings.provider = SyncProvider::Smb;
        settings.endpoint = "smb://NAS/Share/Echo/".into();
        // SMB 允许空账号（使用当前会话凭据），但地址必须有效
        settings.domain = String::new();
        assert!(crate::providers::create_store(&settings, &empty).is_ok());
    }

    #[test]
    fn non_webdav_provider_uses_rotating_slots() {
        let (cfg_a_path, db_a, state_a) = temp_paths("ftp-a");
        let (cfg_b_path, db_b, state_b) = temp_paths("ftp-b");
        let store = MemoryStore::default();
        seed_db(&db_a, "Code.exe", T1, T2);
        seed_db(&db_b, "Browser.exe", T1 + 7200, T1 + 9000);
        let mut ca = cfg_with_sync("p", SyncProvider::Ftp, true);
        ca.sync.endpoint = "ftp://dav.example.com/Echo/".into();
        ca.save(&cfg_a_path).unwrap();
        let mut cb = cfg_with_sync("p", SyncProvider::Ftp, true);
        cb.sync.endpoint = "ftp://dav.example.com/Echo/".into();
        cb.save(&cfg_b_path).unwrap();
        let out_a = sync_with_store(
            &cfg_a_path,
            &db_a,
            &state_a,
            &state_a.with_file_name("status.json"),
            &store,
            T2 + 3600,
        )
        .unwrap();
        assert!(out_a.uploaded);
        // 非标准 WebDAV 渠道写的是每设备轮换槽，而不是公开合并日志
        let files: Vec<String> = store.files.borrow().keys().cloned().collect();
        assert!(files.iter().any(|f| crate::document::is_slot_name(f)));
        assert!(!files.iter().any(|f| f.contains("webdav-state")));
        sync_with_store(
            &cfg_b_path,
            &db_b,
            &state_b,
            &state_b.with_file_name("status.json"),
            &store,
            T2 + 3660,
        )
        .unwrap();
        let apps = Db::open_readonly(&db_b).unwrap().apps().unwrap();
        assert!(apps.iter().any(|a| a.exe_name == "Code.exe"));
    }
}

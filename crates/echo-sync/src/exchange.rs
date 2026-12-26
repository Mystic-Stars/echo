//! 两种同步传输协议的合并层：
//!
//! - [`SyncExchange`]：WebDAV 兼容模式，每台设备维护自己的 `<actor>.a/b.json` 轮换槽，
//!   互不覆盖、不需要强 ETag / 条件写入；
//! - [`UpstreamWebDavExchange`]：标准 WebDAV 模式，公开快照 `echo-sync.json` 配条件写入
//!   合并日志 `echo-webdav-state.json`，用 `If-Match` / `If-None-Match` 防止互相覆盖。

use std::collections::BTreeMap;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::document::{EXTERNAL_ACTOR, MAX_WALL, SyncDocument, SyncSlot, is_slot_name};
use crate::error::{Result, SyncError};
use crate::json::{canonical_string, new_id, sha256_hex};
use crate::snapshot::Snapshot;
use crate::webdav::{RemoteFile, RemoteStore, WriteCondition};

pub const SLOT_LIMIT: usize = 32 * 1024 * 1024;
pub const PUBLIC_LIMIT: usize = 20 * 1024 * 1024;
pub const JOURNAL_LIMIT: usize = 64 * 1024 * 1024;

pub const PUBLIC_FORMAT: &str = "echo.webdav-sync";
pub const JOURNAL_FORMAT: &str = "echo.webdav-state";
pub const PUBLIC_VERSION: u64 = 1;
pub const JOURNAL_VERSION: u64 = 1;

pub const PUBLIC_FILE: &str = "echo-sync.json";
pub const JOURNAL_FILE: &str = "echo-webdav-state.json";

// ---------------------------------------------------------------- 公开文件

/// 公开快照文件 `echo-sync.json`。
#[derive(Debug, Clone, PartialEq)]
pub struct PublicFile {
    pub snapshot: Snapshot,
    /// 最近一次内容变化的时间（Unix 毫秒）；用于把云端外部修改的因果 wall 排到本地修改之后。
    pub updated_at: i64,
}

impl PublicFile {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let value = json!({
            "format": PUBLIC_FORMAT,
            "version": PUBLIC_VERSION,
            "snapshot": self.snapshot.to_json(),
            "updated_at": self.updated_at.clamp(0, MAX_WALL),
        });
        let bytes = canonical_string(&value).into_bytes();
        if bytes.len() > PUBLIC_LIMIT {
            return Err(SyncError::new("同步文件超过 20 MB"));
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > PUBLIC_LIMIT {
            return Err(SyncError::new("同步文件超过 20 MB"));
        }
        let text = std::str::from_utf8(bytes)
            .map_err(|_| SyncError::new("同步文件不是完整的 UTF-8 JSON"))?;
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
        let value: Value = serde_json::from_str(text)
            .map_err(|_| SyncError::new("同步文件不是完整的 UTF-8 JSON"))?;
        let obj = value
            .as_object()
            .ok_or_else(|| SyncError::new("同步文件根节点必须是 JSON 对象"))?;
        if obj.get("format").and_then(Value::as_str) != Some(PUBLIC_FORMAT)
            || obj.get("version").and_then(Value::as_u64) != Some(PUBLIC_VERSION)
        {
            return Err(SyncError::new("不是兼容的 Echo 同步文件"));
        }
        let snapshot = Snapshot::from_json(
            obj.get("snapshot")
                .ok_or_else(|| SyncError::new("同步文件缺少快照对象"))?,
        )?;
        let updated_at = obj
            .get("updated_at")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, MAX_WALL);
        Ok(PublicFile {
            snapshot,
            updated_at,
        })
    }
}

// ---------------------------------------------------------------- 合并日志

#[derive(Debug, Clone, PartialEq)]
struct Proposal {
    base: Option<String>,
    writer: String,
    projection: Vec<u8>,
    document: SyncDocument,
}

impl Proposal {
    fn target_hash(&self) -> String {
        sha256_hex(&self.projection)
    }

    fn to_json(&self) -> Result<Value> {
        let projection = String::from_utf8(self.projection.clone())
            .map_err(|_| SyncError::new("WebDAV 待提交文件编码无效"))?;
        Ok(json!({
            "base": self.base,
            "writer": self.writer,
            "projection": projection,
            "document": self.document.to_json(),
        }))
    }

    fn from_json(raw: &Value) -> Result<Self> {
        let obj = raw
            .as_object()
            .ok_or_else(|| SyncError::new("WebDAV 待提交记录损坏"))?;
        let projection = obj
            .get("projection")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("WebDAV 待提交记录损坏"))?
            .as_bytes()
            .to_vec();
        let public = PublicFile::decode(&projection)
            .map_err(|_| SyncError::new("WebDAV 待提交文件与合并日志不一致"))?;
        let document = obj
            .get("document")
            .ok_or_else(|| SyncError::new("WebDAV 待提交记录损坏"))
            .and_then(SyncDocument::from_json)?;
        let from_doc = Snapshot::from_document(&document)
            .map_err(|_| SyncError::new("WebDAV 待提交文件与合并日志不一致"))?;
        if !from_doc.same_values(&public.snapshot) {
            return Err(SyncError::new("WebDAV 待提交文件与合并日志不一致"));
        }
        let base = match obj.get("base") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(SyncError::new("WebDAV 待提交记录损坏")),
        };
        let writer = obj
            .get("writer")
            .and_then(Value::as_str)
            .filter(|w| !w.is_empty())
            .ok_or_else(|| SyncError::new("WebDAV 待提交记录损坏"))?
            .to_owned();
        Ok(Proposal {
            base,
            writer,
            projection,
            document,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
struct JournalState {
    committed: Option<SyncDocument>,
    pending: Option<Proposal>,
}

fn encode_journal(committed: Option<&SyncDocument>, pending: Option<&Proposal>) -> Result<Vec<u8>> {
    let mut obj = serde_json::Map::new();
    obj.insert("format".into(), Value::from(JOURNAL_FORMAT));
    obj.insert("version".into(), Value::from(JOURNAL_VERSION));
    obj.insert(
        "committed".into(),
        committed.map(SyncDocument::to_json).unwrap_or(Value::Null),
    );
    if let Some(pending) = pending {
        obj.insert("pending".into(), pending.to_json()?);
    }
    let bytes = canonical_string(&Value::Object(obj)).into_bytes();
    if bytes.len() > JOURNAL_LIMIT {
        return Err(SyncError::new("WebDAV 合并日志超过大小限制"));
    }
    Ok(bytes)
}

fn decode_journal(bytes: &[u8]) -> Result<JournalState> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| SyncError::new("WebDAV 合并日志格式不受支持"))?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let value: Value =
        serde_json::from_str(text).map_err(|_| SyncError::new("WebDAV 合并日志格式不受支持"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| SyncError::new("WebDAV 合并日志格式不受支持"))?;
    if obj.get("format").and_then(Value::as_str) != Some(JOURNAL_FORMAT)
        || obj.get("version").and_then(Value::as_u64) != Some(JOURNAL_VERSION)
    {
        return Err(SyncError::new("WebDAV 合并日志格式不受支持"));
    }
    let committed = match obj.get("committed") {
        None | Some(Value::Null) => None,
        Some(v) => Some(SyncDocument::from_json(v)?),
    };
    let pending = match obj.get("pending") {
        None | Some(Value::Null) => None,
        Some(v) => Some(Proposal::from_json(v)?),
    };
    Ok(JournalState { committed, pending })
}

// ---------------------------------------------------------------- 兼容模式

/// 每台设备写自己的 `a` / `b` 轮换槽；两槽都读，坏的/写了一半的槽回退到上一个。
pub struct SyncExchange<'a, R: RemoteStore + ?Sized> {
    transport: &'a R,
}

impl<'a, R: RemoteStore + ?Sized> SyncExchange<'a, R> {
    pub fn new(transport: &'a R) -> Self {
        SyncExchange { transport }
    }

    pub fn read_all(&self, prepare: bool) -> Result<BTreeMap<String, SyncSlot>> {
        if prepare {
            self.transport.prepare()?;
        }
        let names: std::collections::BTreeSet<String> = self
            .transport
            .list()?
            .into_iter()
            .filter(|n| is_slot_name(n))
            .collect();
        if names.len() > 128 {
            return Err(SyncError::new("同步目录超过 64 台设备，请更换目录"));
        }
        let mut slots: BTreeMap<String, SyncSlot> = BTreeMap::new();
        let mut failed: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for name in names {
            let actor = name[..32].to_owned();
            let file = self.transport.read(&name, SLOT_LIMIT)?;
            let Some(bytes) = file.bytes else {
                failed.insert(actor);
                continue;
            };
            match SyncSlot::decode(&bytes, &name) {
                Ok(slot) => {
                    let replace = slots
                        .get(&actor)
                        .is_none_or(|old| old.sequence < slot.sequence);
                    if replace {
                        slots.insert(actor.clone(), slot);
                    }
                }
                Err(_) => {
                    failed.insert(actor);
                }
            }
        }
        if failed.iter().any(|actor| !slots.contains_key(actor)) {
            return Err(SyncError::new(
                "有设备的两个快照均不可读，已保留本地数据，请稍后重试",
            ));
        }
        Ok(slots)
    }

    pub fn publish(&self, slot: &SyncSlot) -> Result<()> {
        let bytes = slot.encode()?;
        let name = slot.filename();
        self.transport
            .write(&name, &bytes, WriteCondition::Unconditional, SLOT_LIMIT)?;
        // 有些云盘的上传后列表 / 下载链接会短暂返回旧版本：只重试读取，绝不重发写入。
        for attempt in 0..5 {
            let actual = self.transport.read(&name, SLOT_LIMIT)?.bytes;
            if actual.as_deref() == Some(bytes.as_slice()) {
                return Ok(());
            }
            if attempt < 4 {
                thread::sleep(Duration::from_millis(500));
            }
        }
        Err(SyncError::new("写入后校验失败，保留待同步状态"))
    }
}

// ---------------------------------------------------------------- 标准模式

/// 公开文件 + 条件写入合并日志。
pub struct UpstreamWebDavExchange<R: RemoteStore> {
    store: R,
}

#[derive(Debug, Clone)]
pub struct PreviewResult {
    pub document: SyncDocument,
    pub remote: Option<PublicFile>,
    pub revision: String,
}

struct RemoteState {
    public_file: RemoteFile,
    journal_file: RemoteFile,
    public_doc: Option<PublicFile>,
    journal: JournalState,
}

impl<R: RemoteStore> UpstreamWebDavExchange<R> {
    pub fn new(store: R) -> Self {
        UpstreamWebDavExchange { store }
    }

    pub fn store(&self) -> &R {
        &self.store
    }

    pub fn preview(&self, local: &SyncDocument, require_journal: bool) -> Result<PreviewResult> {
        let state = self.read_state(require_journal)?;
        let document = merge_state(&state, local)?;
        let revision = revision_of(&state.public_file.etag, &state.journal_file.etag);
        Ok(PreviewResult {
            document,
            remote: state.public_doc,
            revision,
        })
    }

    /// 上传 / 合并，返回合并后的文档。最多重试 8 次并发冲突。
    pub fn sync(
        &self,
        local: &SyncDocument,
        require_journal: bool,
        now_ms: i64,
    ) -> Result<SyncDocument> {
        for _attempt in 0..8 {
            let state = self.read_state(require_journal)?;

            // 1. 处理上次中断留下的待提交 proposal
            if let Some(pending) = state.journal.pending.clone() {
                let public_hash = hash_opt(state.public_file.bytes.as_deref());
                let target = pending.target_hash();
                let journal_etag;
                if public_hash.as_deref() != Some(target.as_str()) {
                    if public_hash != pending.base {
                        return Err(interrupted_error());
                    }
                    // 先把日志改成 adoption（换一个 ETag），这样原写入者无法再用旧的 ETag 取消它。
                    let adopted = Proposal {
                        base: pending.base.clone(),
                        writer: new_id(),
                        projection: pending.projection.clone(),
                        document: pending.document.clone(),
                    };
                    let reservation =
                        encode_journal(state.journal.committed.as_ref(), Some(&adopted))?;
                    if !self.store.write(
                        JOURNAL_FILE,
                        &reservation,
                        condition_of(state.journal_file.etag.as_deref()),
                        JOURNAL_LIMIT,
                    )? {
                        continue;
                    }
                    let saved = self.store.read(JOURNAL_FILE, JOURNAL_LIMIT)?;
                    if saved.bytes.as_deref() != Some(reservation.as_slice()) {
                        continue;
                    }
                    journal_etag = saved.etag;
                    let written = self.store.write(
                        PUBLIC_FILE,
                        &adopted.projection,
                        condition_of(state.public_file.etag.as_deref()),
                        PUBLIC_LIMIT,
                    )?;
                    if !written {
                        continue;
                    }
                } else {
                    journal_etag = state.journal_file.etag.clone();
                }
                let finalized = encode_journal(Some(&pending.document), None)?;
                if !self.store.write(
                    JOURNAL_FILE,
                    &finalized,
                    condition_of(journal_etag.as_deref()),
                    JOURNAL_LIMIT,
                )? {
                    continue;
                }
                // 可能是别的设备留下的 proposal：回到循环开头，基于已提交状态再合并本机修改。
                continue;
            }

            // 2. 正常合并
            let merged = merge_state(&state, local)?;
            let snapshot = Snapshot::from_document(&merged)?;
            let same_projection = state
                .public_doc
                .as_ref()
                .is_some_and(|p| p.snapshot.same_values(&snapshot));
            if same_projection {
                if state.journal.committed.as_ref() == Some(&merged) {
                    return Ok(merged);
                }
                let committed = encode_journal(Some(&merged), None)?;
                if !self.store.write(
                    JOURNAL_FILE,
                    &committed,
                    condition_of(state.journal_file.etag.as_deref()),
                    JOURNAL_LIMIT,
                )? {
                    continue;
                }
                return Ok(merged);
            }

            let updated_at = if snapshot
                .values
                .values()
                .all(|v| v.get("updated_at").is_none())
            {
                // 只有设置 / 成就变化时也要一个递增的时间，否则外部设备看不到变化先后。
                now_ms.clamp(0, MAX_WALL)
            } else {
                now_ms.clamp(0, MAX_WALL)
            };
            let projection = PublicFile {
                snapshot,
                updated_at,
            }
            .encode()?;
            // 自己编码的结果必须能通过解码校验。
            PublicFile::decode(&projection)?;
            let proposal = Proposal {
                base: hash_opt(state.public_file.bytes.as_deref()),
                writer: new_id(),
                projection: projection.clone(),
                document: merged.clone(),
            };
            let reservation = encode_journal(state.journal.committed.as_ref(), Some(&proposal))?;
            if !self.store.write(
                JOURNAL_FILE,
                &reservation,
                condition_of(state.journal_file.etag.as_deref()),
                JOURNAL_LIMIT,
            )? {
                continue;
            }
            let saved = self.store.read(JOURNAL_FILE, JOURNAL_LIMIT)?;
            if saved.bytes.as_deref() != Some(reservation.as_slice()) {
                continue;
            }
            let written = self.store.write(
                PUBLIC_FILE,
                &projection,
                condition_of(state.public_file.etag.as_deref()),
                PUBLIC_LIMIT,
            )?;
            if !written {
                let observed = self.store.read(PUBLIC_FILE, PUBLIC_LIMIT)?;
                if hash_opt(observed.bytes.as_deref()) == Some(proposal.target_hash()) {
                    continue;
                }
                // 确定的条件失败：只撤销我们自己的那条日志 proposal。
                let _ = self.store.write(
                    JOURNAL_FILE,
                    &encode_journal(state.journal.committed.as_ref(), None)?,
                    condition_of(saved.etag.as_deref()),
                    JOURNAL_LIMIT,
                )?;
                continue;
            }
            let committed = encode_journal(Some(&merged), None)?;
            if self.store.write(
                JOURNAL_FILE,
                &committed,
                condition_of(saved.etag.as_deref()),
                JOURNAL_LIMIT,
            )? {
                return Ok(merged);
            }
        }
        Err(SyncError::new("WebDAV 文件同时被修改，请重试同步"))
    }

    fn read_state(&self, require_journal: bool) -> Result<RemoteState> {
        let journal_file = self.store.read(JOURNAL_FILE, JOURNAL_LIMIT)?;
        if require_journal && journal_file.bytes.is_none() {
            return Err(SyncError::new("云端 WebDAV 合并日志已消失，已停止自动重建"));
        }
        if journal_file.bytes.is_some() {
            require_strong_etag(&journal_file)?;
        }
        let public_file = self.store.read(PUBLIC_FILE, PUBLIC_LIMIT)?;
        let public_doc = match &public_file.bytes {
            Some(bytes) => {
                require_strong_etag(&public_file)?;
                Some(PublicFile::decode(bytes)?)
            }
            None => None,
        };
        let journal = match &journal_file.bytes {
            Some(bytes) => decode_journal(bytes)?,
            None => JournalState::default(),
        };
        Ok(RemoteState {
            public_file,
            journal_file,
            public_doc,
            journal,
        })
    }
}

fn interrupted_error() -> SyncError {
    SyncError::new("上游文件在上次同步中途被修改，已保留云端文件和本机进度，请检查该目录的备份。")
}

fn require_strong_etag(file: &RemoteFile) -> Result<()> {
    match &file.etag {
        Some(etag) if etag.starts_with('"') && etag.ends_with('"') && etag.len() >= 2 => Ok(()),
        _ => Err(SyncError::new(
            "服务器未提供强 ETag，请选择 WebDAV 兼容模式",
        )),
    }
}

fn condition_of(etag: Option<&str>) -> WriteCondition<'_> {
    match etag {
        Some(etag) => WriteCondition::Match(etag),
        None => WriteCondition::Create,
    }
}

fn hash_opt(bytes: Option<&[u8]>) -> Option<String> {
    bytes.map(sha256_hex)
}

fn revision_of(public_etag: &Option<String>, journal_etag: &Option<String>) -> String {
    sha256_hex(canonical_string(&json!([public_etag, journal_etag])).as_bytes())
}

fn merge_state(state: &RemoteState, local: &SyncDocument) -> Result<SyncDocument> {
    let mut base = state.journal.committed.clone();
    if let Some(pending) = &state.journal.pending {
        let hash = hash_opt(state.public_file.bytes.as_deref());
        if hash.as_deref() != pending.base.as_deref()
            && hash.as_deref() != Some(pending.target_hash().as_str())
        {
            return Err(interrupted_error());
        }
        if hash.as_deref() == Some(pending.target_hash().as_str()) {
            base = Some(pending.document.clone());
        }
    }
    let remote = state.public_doc.as_ref();
    if remote.is_none() && base.is_some() {
        return Err(SyncError::new("云端 echo-sync.json 已消失，已停止自动重建"));
    }
    let mut upstream = base.clone().unwrap_or_default();
    if let Some(remote) = remote {
        let before: BTreeMap<String, Value> = match &base {
            Some(doc) => Snapshot::from_document(doc)?.values,
            None => BTreeMap::new(),
        };
        let incoming = &remote.snapshot.values;
        let keys: std::collections::BTreeSet<&String> =
            before.keys().chain(incoming.keys()).collect();
        for key in keys {
            let value = incoming.get(key);
            let old = before.get(key);
            if value == old {
                continue;
            }
            let wall = value
                .and_then(|v| v.get("updated_at"))
                .and_then(Value::as_i64)
                .unwrap_or(remote.updated_at)
                .clamp(0, MAX_WALL);
            upstream.change(key, value.cloned(), EXTERNAL_ACTOR, wall)?;
        }
    }
    if let Some(pending) = &state.journal.pending {
        upstream.merge(&pending.document)?;
    }
    upstream.merge(local)?;
    Snapshot::from_document(&upstream)?;
    Ok(upstream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::SyncSlot;
    use std::cell::RefCell;

    fn actor(c: char) -> String {
        c.to_string().repeat(32)
    }

    fn doc_with(key: &str, value: Value, a: &str, wall: i64) -> SyncDocument {
        let mut d = SyncDocument::new();
        d.change(key, Some(value), a, wall).unwrap();
        d
    }

    /// 内存 WebDAV：条件写入与强 ETag 都按真实服务器语义实现。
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
            let files = self.files.borrow();
            match files.get(name) {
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
            let etag = format!("\"{}\"", *seq);
            files.insert(name.to_owned(), (bytes.to_vec(), etag));
            Ok(true)
        }
    }

    fn slot(device: &str, sequence: u64, doc: SyncDocument) -> SyncSlot {
        SyncSlot {
            device: device.into(),
            sequence,
            document: doc,
        }
    }

    #[test]
    fn compat_slots_converge_between_two_devices() {
        let store = MemoryStore::default();
        let a = actor('a');
        let b = actor('b');
        let ex = SyncExchange::new(&store);

        let mut da = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 100);
        // A 发布 a 槽
        ex.publish(&slot(&a, 1, da.clone())).unwrap();
        // B 读取并合并，再加自己的修改发布 b 槽
        let slots = ex.read_all(true).unwrap();
        assert_eq!(slots.len(), 1);
        let mut db = doc_with(
            "ach|keys_1m",
            json!({"progress": 5, "unlocked_at": null}),
            &b,
            200,
        );
        db.merge(&slots[&a].document).unwrap();
        ex.publish(&slot(&b, 1, db.clone())).unwrap();
        // A 再读取，看到两边修改
        let slots = ex.read_all(true).unwrap();
        assert_eq!(slots.len(), 2);
        da.merge(&slots[&b].document).unwrap();
        assert!(da.visible().contains_key("cfg|appearance.theme"));
        assert!(da.visible().contains_key("ach|keys_1m"));
    }

    #[test]
    fn compat_rotating_slots_fall_back_to_last_valid() {
        let store = MemoryStore::default();
        let ex = SyncExchange::new(&store);
        let a = actor('a');
        let d = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 10);
        ex.publish(&slot(&a, 1, d.clone())).unwrap(); // a.b.json? 1 为奇数 -> b
        ex.publish(&slot(&a, 2, d.clone())).unwrap(); // 2 -> a
        // 把旧的 b 槽写坏（模拟半截上传）
        {
            let mut files = store.files.borrow_mut();
            let name = format!("{a}.b.json");
            let (bytes, _) = files.get_mut(&name).unwrap();
            bytes.truncate(10);
        }
        let slots = ex.read_all(false).unwrap();
        assert_eq!(slots[&a].sequence, 2);
        assert_eq!(slots[&a].document, d);
    }

    #[test]
    fn compat_errors_when_both_slots_of_a_device_are_bad() {
        let store = MemoryStore::default();
        let a = actor('a');
        for name in [format!("{a}.a.json"), format!("{a}.b.json")] {
            store
                .files
                .borrow_mut()
                .insert(name, (b"broken".to_vec(), "\"1\"".to_owned()));
        }
        let ex = SyncExchange::new(&store);
        assert!(ex.read_all(false).is_err());
    }

    #[test]
    fn upstream_roundtrip_and_merge_between_devices() {
        let store = MemoryStore::default();
        let a = actor('a');
        let b = actor('b');
        let ex = UpstreamWebDavExchange::new(&store);

        let mut da = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 100);
        let merged = ex.sync(&da, false, 1000).unwrap();
        assert_eq!(
            merged.visible()["cfg|appearance.theme"],
            json!({"v": "dark"})
        );
        // 公开文件与合并日志都在
        assert!(store.files.borrow().contains_key(PUBLIC_FILE));
        assert!(store.files.borrow().contains_key(JOURNAL_FILE));

        // 设备 B 拉取
        let mut db = doc_with(
            "ach|keys_1m",
            json!({"progress": 5, "unlocked_at": null}),
            &b,
            200,
        );
        let merged_b = ex.sync(&db, false, 2000).unwrap();
        assert!(merged_b.visible().contains_key("cfg|appearance.theme"));
        assert!(merged_b.visible().contains_key("ach|keys_1m"));
        db.merge(&merged_b.visible_doc()).unwrap();
        let _ = db;

        // A 再拉取，拿到 B 的成就
        da.merge(&merged_b).unwrap();
        let merged_a = ex.sync(&da, true, 3000).unwrap();
        assert!(merged_a.visible().contains_key("ach|keys_1m"));
        assert_eq!(
            merged_a.visible()["cfg|appearance.theme"],
            json!({"v": "dark"})
        );
    }

    #[test]
    fn upstream_noop_sync_does_not_rewrite_public_file() {
        let store = MemoryStore::default();
        let a = actor('a');
        let ex = UpstreamWebDavExchange::new(&store);
        let da = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 100);
        ex.sync(&da, false, 1000).unwrap();
        let public_before = store.files.borrow()[PUBLIC_FILE].clone();
        let journal_before = store.files.borrow()[JOURNAL_FILE].clone();
        let again = ex.sync(&da, true, 2000).unwrap();
        assert_eq!(again, da);
        assert_eq!(store.files.borrow()[PUBLIC_FILE], public_before);
        assert_eq!(store.files.borrow()[JOURNAL_FILE], journal_before);
    }

    #[test]
    fn upstream_detects_external_edit_and_deletion_with_journal() {
        let store = MemoryStore::default();
        let a = actor('a');
        let ex = UpstreamWebDavExchange::new(&store);
        let mut da = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 100);
        ex.sync(&da, false, 1000).unwrap();

        // 外部直接改公开文件（类似另一台旧版本设备或手工编辑）
        let mut current = PublicFile::decode(&store.files.borrow()[PUBLIC_FILE].0).unwrap();
        current
            .snapshot
            .values
            .insert("cfg|appearance.accent".into(), json!({"v": "mint"}));
        current.updated_at = 5000;
        let edited = current.encode().unwrap();
        {
            let mut files = store.files.borrow_mut();
            let (bytes, etag) = files.get_mut(PUBLIC_FILE).unwrap();
            *bytes = edited;
            *etag = "\"999\"".into();
        }
        let merged = ex.sync(&da, true, 6000).unwrap();
        assert_eq!(
            merged.visible()["cfg|appearance.accent"],
            json!({"v": "mint"})
        );

        // 外部删除一个 key
        let mut current = PublicFile::decode(&store.files.borrow()[PUBLIC_FILE].0).unwrap();
        current.snapshot.values.remove("cfg|appearance.accent");
        current.updated_at = 7000;
        let edited = current.encode().unwrap();
        {
            let mut files = store.files.borrow_mut();
            let (bytes, etag) = files.get_mut(PUBLIC_FILE).unwrap();
            *bytes = edited;
            *etag = "\"1000\"".into();
        }
        da.merge(&merged).unwrap();
        let merged2 = ex.sync(&da, true, 8000).unwrap();
        assert!(!merged2.visible().contains_key("cfg|appearance.accent"));
    }

    #[test]
    fn upstream_requires_journal_after_established_and_rejects_weak_etags() {
        let store = MemoryStore::default();
        let ex = UpstreamWebDavExchange::new(&store);
        let a = actor('a');
        let da = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 100);
        // 没有日志且 require_journal = true -> 拒绝
        assert!(ex.sync(&da, true, 100).is_err());
        // 弱 ETag -> 拒绝
        store.files.borrow_mut().insert(
            PUBLIC_FILE.into(),
            (
                PublicFile {
                    snapshot: Snapshot::default(),
                    updated_at: 0,
                }
                .encode()
                .unwrap(),
                "W/\"1\"".into(),
            ),
        );
        assert!(ex.sync(&da, false, 100).is_err());
    }

    #[test]
    fn upstream_public_missing_with_committed_is_error() {
        let store = MemoryStore::default();
        let ex = UpstreamWebDavExchange::new(&store);
        let a = actor('a');
        let da = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 100);
        ex.sync(&da, false, 1000).unwrap();
        store.files.borrow_mut().remove(PUBLIC_FILE);
        assert!(ex.sync(&da, true, 2000).is_err());
    }

    #[test]
    fn proposal_resume_after_interruption() {
        let store = MemoryStore::default();
        let ex = UpstreamWebDavExchange::new(&store);
        let a = actor('a');
        let da = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 100);
        let merged = ex.sync(&da, false, 1000).unwrap();
        // 手工构造“日志已写 proposal、公开文件还没更新”的中断状态
        let snapshot = Snapshot::from_document(&merged).unwrap();
        let projection = PublicFile {
            snapshot: snapshot.clone(),
            updated_at: 1234,
        }
        .encode()
        .unwrap();
        let proposal = Proposal {
            base: Some(sha256_hex(&store.files.borrow()[PUBLIC_FILE].0)),
            writer: "w".into(),
            projection: projection.clone(),
            document: merged.clone(),
        };
        let reservation = encode_journal(Some(&merged), Some(&proposal)).unwrap();
        {
            let mut files = store.files.borrow_mut();
            let (bytes, etag) = files.get_mut(JOURNAL_FILE).unwrap();
            *bytes = reservation;
            *etag = "\"77\"".into();
        }
        let out = ex.sync(&da, true, 2000).unwrap();
        assert_eq!(out, merged);
        // 重启后公开文件写入成功，日志 finalized
        let public = PublicFile::decode(&store.files.borrow()[PUBLIC_FILE].0).unwrap();
        assert_eq!(public.updated_at, 1234);
        let journal = decode_journal(&store.files.borrow()[JOURNAL_FILE].0).unwrap();
        assert!(journal.pending.is_none());
        assert_eq!(journal.committed, Some(merged));
    }

    #[test]
    fn interrupted_external_edit_is_rejected() {
        let store = MemoryStore::default();
        let ex = UpstreamWebDavExchange::new(&store);
        let a = actor('a');
        let da = doc_with("cfg|appearance.theme", json!({"v": "dark"}), &a, 100);
        let merged = ex.sync(&da, false, 1000).unwrap();
        let snapshot = Snapshot::from_document(&merged).unwrap();
        let projection = PublicFile {
            snapshot,
            updated_at: 1,
        }
        .encode()
        .unwrap();
        let proposal = Proposal {
            base: Some("deadbeef".into()),
            writer: "w".into(),
            projection,
            document: merged.clone(),
        };
        let reservation = encode_journal(Some(&merged), Some(&proposal)).unwrap();
        store
            .files
            .borrow_mut()
            .insert(JOURNAL_FILE.into(), (reservation, "\"9\"".into()));
        assert!(ex.sync(&da, true, 2000).is_err());
    }

    trait VisibleDoc {
        fn visible_doc(&self) -> SyncDocument;
    }
    impl VisibleDoc for SyncDocument {
        fn visible_doc(&self) -> SyncDocument {
            self.clone()
        }
    }
}

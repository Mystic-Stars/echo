//! 因果合并文档与同步槽。
//!
//! 核心模型 `SyncDocument` / `SyncSlot`：
//! - 每个 entity key 是一个因果多值寄存器（multi-value register），并发修改保留多个前沿版本；
//! - 只要任一份前沿版本是删除（`value == null`），该 key 对外就是删除；
//! - 观察过删除之后的显式重新添加会形成新的因果版本，压过旧删除；
//! - 同一设备同一版本号出现不同内容视为设备身份冲突，拒绝合并。
//!
//! 状态以确定性 JSON 保存，合并本身满足交换律 / 结合律 / 幂等性。

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::error::{Result, SyncError};
use crate::json::{canonical_string, sha256_hex};

pub const MAX_ACTORS: usize = 64;
pub const MAX_RECORDS: usize = 150_000;
pub const MAX_KEY_LEN: usize = 300;
pub const MAX_COUNTER: u64 = 9_007_199_254_740_991;
pub const MAX_WALL: i64 = 8_640_000_000_000_000;
pub const MAX_BYTES: usize = 32 * 1024 * 1024;

pub const SLOT_FORMAT: &str = "echo.multi-device-sync";
pub const SLOT_VERSION: u64 = 1;

pub const EXTERNAL_ACTOR: &str = "00000000000000000000000000000000";

/// 32 位小写十六进制设备身份。
pub fn is_actor(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 同步槽文件名：`<actor>.a.json` / `<actor>.b.json`。
pub fn is_slot_name(name: &str) -> bool {
    let mut parts = name.split('.');
    let Some(actor) = parts.next() else {
        return false;
    };
    let Some(slot) = parts.next() else {
        return false;
    };
    let Some(ext) = parts.next() else {
        return false;
    };
    parts.next().is_none() && is_actor(actor) && matches!(slot, "a" | "b") && ext == "json"
}

#[derive(Debug, Clone, PartialEq)]
pub struct SyncVersion {
    pub actor: String,
    pub counter: u64,
    pub wall: i64,
    pub seen: BTreeMap<String, u64>,
    /// `None` 表示删除墓碑。
    pub value: Option<Value>,
}

impl SyncVersion {
    pub fn dot(&self) -> String {
        format!("{}:{}", self.actor, self.counter)
    }

    /// 本版本是否观察到了 `other`。
    pub fn observes(&self, other: &SyncVersion) -> bool {
        self.seen.get(&other.actor).copied().unwrap_or(0) >= other.counter
    }

    pub fn to_json(&self) -> Value {
        let seen: Map<String, Value> = self
            .seen
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(*v)))
            .collect();
        json!({
            "actor": self.actor,
            "counter": self.counter,
            "wall": self.wall,
            "seen": Value::Object(seen),
            "value": self.value.clone().unwrap_or(Value::Null),
        })
    }

    pub fn from_json(raw: &Value) -> Result<Self> {
        let obj = raw
            .as_object()
            .ok_or_else(|| SyncError::new("同步记录版本无效"))?;
        let actor = obj
            .get("actor")
            .and_then(Value::as_str)
            .filter(|a| is_actor(a))
            .ok_or_else(|| SyncError::new("同步记录版本无效"))?;
        let counter = obj
            .get("counter")
            .and_then(Value::as_u64)
            .filter(|c| (1..=MAX_COUNTER).contains(c))
            .ok_or_else(|| SyncError::new("同步记录版本无效"))?;
        let wall = obj
            .get("wall")
            .and_then(Value::as_i64)
            .filter(|w| (0..=MAX_WALL).contains(w))
            .ok_or_else(|| SyncError::new("同步记录版本无效"))?;
        let seen = parse_vector(obj.get("seen"))?;
        if seen.get(actor).copied().unwrap_or(0) >= counter {
            return Err(SyncError::new("同步记录因果版本无效"));
        }
        let value = match obj.get("value") {
            None | Some(Value::Null) => None,
            Some(Value::Object(map)) => Some(Value::Object(map.clone())),
            Some(_) => return Err(SyncError::new("同步记录内容无效")),
        };
        Ok(SyncVersion {
            actor: actor.to_owned(),
            counter,
            wall,
            seen,
            value,
        })
    }
}

fn parse_vector(raw: Option<&Value>) -> Result<BTreeMap<String, u64>> {
    let map = raw
        .and_then(Value::as_object)
        .ok_or_else(|| SyncError::new("同步设备版本无效"))?;
    if map.len() > MAX_ACTORS {
        return Err(SyncError::new("同步设备版本无效或设备过多"));
    }
    let mut result = BTreeMap::new();
    for (actor, value) in map {
        let count = value
            .as_u64()
            .filter(|c| *c <= MAX_COUNTER)
            .ok_or_else(|| SyncError::new("同步设备版本无效"))?;
        if !is_actor(actor) {
            return Err(SyncError::new("同步设备版本无效"));
        }
        result.insert(actor.clone(), count);
    }
    Ok(result)
}

/// 因果多值寄存器文档。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SyncDocument {
    pub vector: BTreeMap<String, u64>,
    /// key -> 因果前沿版本（大小 1..=64）。
    pub records: BTreeMap<String, Vec<SyncVersion>>,
}

impl SyncDocument {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前可见值：任一前沿版本是删除则不可见；否则取 (wall, dot) 最大的一份。
    pub fn visible(&self) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        for (key, versions) in &self.records {
            if let Some(value) = selected(versions) {
                out.insert(key.clone(), value);
            }
        }
        out
    }

    /// 记录一次本机修改（新版本号 + 当前向量上下文）；`value = None` 表示删除。
    pub fn change(
        &mut self,
        key: &str,
        value: Option<Value>,
        actor: &str,
        wall: i64,
    ) -> Result<()> {
        if !is_actor(actor) {
            return Err(SyncError::new("同步设备身份无效"));
        }
        if key.is_empty() || key.len() > MAX_KEY_LEN {
            return Err(SyncError::new("同步记录标识无效"));
        }
        if !(0..=MAX_WALL).contains(&wall) {
            return Err(SyncError::new("同步记录时间无效"));
        }
        if let Some(v) = &value
            && !v.is_object()
        {
            return Err(SyncError::new("同步记录内容无效"));
        }
        let current = self.vector.get(actor).copied().unwrap_or(0);
        if (!self.vector.contains_key(actor) && self.vector.len() >= MAX_ACTORS)
            || current >= MAX_COUNTER
        {
            return Err(SyncError::new("同步设备数量或版本超过限制"));
        }
        let context = self.vector.clone();
        let next = current + 1;
        let version = SyncVersion {
            actor: actor.to_owned(),
            counter: next,
            wall,
            seen: context,
            value,
        };
        self.records.insert(key.to_owned(), vec![version]);
        self.vector.insert(actor.to_owned(), next);
        Ok(())
    }

    /// 合并另一份文档：并集向量 + 每个 key 取未被其他版本观察到的因果前沿。
    pub fn merge(&mut self, other: &SyncDocument) -> Result<()> {
        let mut next_vector = self.vector.clone();
        for (actor, &counter) in &other.vector {
            let slot = next_vector.entry(actor.clone()).or_insert(0);
            if counter > *slot {
                *slot = counter;
            }
        }
        if next_vector.len() > MAX_ACTORS {
            return Err(SyncError::new("同步设备或记录数量超过限制"));
        }
        let keys = self
            .records
            .keys()
            .chain(other.records.keys())
            .collect::<std::collections::BTreeSet<_>>();
        if keys.len() > MAX_RECORDS {
            return Err(SyncError::new("同步设备或记录数量超过限制"));
        }

        let mut next_records = self.records.clone();
        for (key, incoming) in &other.records {
            let mut all: BTreeMap<String, SyncVersion> = BTreeMap::new();
            for version in self.records.get(key).into_iter().flatten().chain(incoming) {
                let dot = version.dot();
                if let Some(prior) = all.get(&dot)
                    && canonical_string(&prior.to_json()) != canonical_string(&version.to_json())
                {
                    return Err(SyncError::new("同一设备版本出现不同内容，请更换设备身份"));
                }
                all.insert(dot, version.clone());
            }
            let versions: Vec<&SyncVersion> = all.values().collect();
            let mut frontier: Vec<SyncVersion> = versions
                .iter()
                .filter(|v| !versions.iter().any(|c| c.observes(v)))
                .map(|v| (*v).clone())
                .collect();
            frontier.sort_by_key(|a| a.dot());
            if frontier.len() > MAX_ACTORS {
                return Err(SyncError::new("同步记录并发版本过多"));
            }
            next_records.insert(key.clone(), frontier);
        }
        self.vector = next_vector;
        self.records = next_records;
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        let vector: Map<String, Value> = self
            .vector
            .iter()
            .map(|(k, v)| (k.clone(), Value::from(*v)))
            .collect();
        let records: Map<String, Value> = self
            .records
            .iter()
            .map(|(key, versions)| {
                (
                    key.clone(),
                    Value::Array(versions.iter().map(SyncVersion::to_json).collect()),
                )
            })
            .collect();
        json!({
            "vector": Value::Object(vector),
            "records": Value::Object(records),
        })
    }

    pub fn from_json(raw: &Value) -> Result<Self> {
        let obj = raw
            .as_object()
            .ok_or_else(|| SyncError::new("同步记录状态损坏"))?;
        let vector = parse_vector(obj.get("vector"))?;
        let records = obj
            .get("records")
            .and_then(Value::as_object)
            .ok_or_else(|| SyncError::new("同步记录数量无效"))?;
        if records.len() > MAX_RECORDS {
            return Err(SyncError::new("同步记录数量无效"));
        }
        let mut result = BTreeMap::new();
        for (key, raw_versions) in records {
            if key.is_empty() || key.len() > MAX_KEY_LEN {
                return Err(SyncError::new("同步记录格式无效"));
            }
            let arr = raw_versions
                .as_array()
                .filter(|a| !a.is_empty() && a.len() <= MAX_ACTORS)
                .ok_or_else(|| SyncError::new("同步记录格式无效"))?;
            let mut values = Vec::with_capacity(arr.len());
            for raw_v in arr {
                let v = SyncVersion::from_json(raw_v)?;
                if vector.get(&v.actor).copied().unwrap_or(0) < v.counter
                    || v.seen
                        .iter()
                        .any(|(actor, &count)| vector.get(actor).copied().unwrap_or(0) < count)
                {
                    return Err(SyncError::new("同步记录缺少因果上下文"));
                }
                values.push(v);
            }
            let dots: std::collections::BTreeSet<String> =
                values.iter().map(SyncVersion::dot).collect();
            if dots.len() != values.len()
                || values
                    .iter()
                    .any(|v| values.iter().any(|candidate| candidate.observes(v)))
            {
                return Err(SyncError::new("同步记录因果前沿无效"));
            }
            result.insert(key.clone(), values);
        }
        Ok(SyncDocument {
            vector,
            records: result,
        })
    }
}

fn selected(versions: &[SyncVersion]) -> Option<Value> {
    if versions.iter().any(|v| v.value.is_none()) {
        return None;
    }
    versions
        .iter()
        .max_by(|a, b| a.wall.cmp(&b.wall).then_with(|| a.dot().cmp(&b.dot())))
        .and_then(|v| v.value.clone())
}

/// 一台设备的轮换快照槽（兼容模式）：文件名由设备与序号奇偶决定。
#[derive(Debug, Clone, PartialEq)]
pub struct SyncSlot {
    pub device: String,
    pub sequence: u64,
    pub document: SyncDocument,
}

impl SyncSlot {
    pub fn filename(&self) -> String {
        format!(
            "{}.{}.json",
            self.device,
            if self.sequence.is_multiple_of(2) {
                "a"
            } else {
                "b"
            }
        )
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let body = json!({
            "format": SLOT_FORMAT,
            "version": SLOT_VERSION,
            "device": self.device,
            "sequence": self.sequence,
            "document": self.document.to_json(),
        });
        let body_text = canonical_string(&body);
        let outer = json!({
            "body": body,
            "sha256": sha256_hex(body_text.as_bytes()),
        });
        let bytes = canonical_string(&outer).into_bytes();
        if bytes.len() > MAX_BYTES {
            return Err(SyncError::new("同步快照超过32MB，已保留本地记录"));
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8], filename: &str) -> Result<Self> {
        if bytes.len() > MAX_BYTES {
            return Err(SyncError::new("同步文件过大"));
        }
        let text =
            std::str::from_utf8(bytes).map_err(|_| SyncError::new("同步文件不是 UTF-8 JSON"))?;
        let outer: Value =
            serde_json::from_str(text).map_err(|_| SyncError::new("同步文件格式无法解析"))?;
        let outer_obj = outer
            .as_object()
            .ok_or_else(|| SyncError::new("同步文件格式无法解析"))?;
        let body = outer_obj
            .get("body")
            .and_then(Value::as_object)
            .ok_or_else(|| SyncError::new("同步文件格式无法解析"))?;
        let expected = outer_obj
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("同步文件校验失败，可能尚未写完"))?;
        let actual = sha256_hex(canonical_string(&Value::Object(body.clone())).as_bytes());
        if actual != expected {
            return Err(SyncError::new("同步文件校验失败，可能尚未写完"));
        }
        let format = body.get("format").and_then(Value::as_str);
        let version = body.get("version").and_then(Value::as_u64);
        let device = body
            .get("device")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("同步文件格式不兼容"))?;
        let sequence = body
            .get("sequence")
            .and_then(Value::as_u64)
            .filter(|s| (1..=MAX_COUNTER).contains(s))
            .ok_or_else(|| SyncError::new("同步文件格式不兼容"))?;
        if format != Some(SLOT_FORMAT) || version != Some(SLOT_VERSION) || !is_actor(device) {
            return Err(SyncError::new("同步文件格式不兼容"));
        }
        let document = body
            .get("document")
            .ok_or_else(|| SyncError::new("同步文件格式不兼容"))
            .and_then(SyncDocument::from_json)?;
        let slot = SyncSlot {
            device: device.to_owned(),
            sequence,
            document,
        };
        if filename != slot.filename() {
            return Err(SyncError::new("同步文件身份不匹配"));
        }
        Ok(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn actor(hex: char) -> String {
        hex.to_string().repeat(32)
    }

    fn change(doc: &mut SyncDocument, key: &str, value: Value, actor: &str, wall: i64) {
        doc.change(key, Some(value), actor, wall).unwrap();
    }

    #[test]
    fn change_and_visible_pick_latest_wall() {
        let a = actor('a');
        let mut doc = SyncDocument::new();
        change(&mut doc, "cfg|appearance.theme", json!({"v": 1}), &a, 10);
        change(&mut doc, "cfg|appearance.theme", json!({"v": 2}), &a, 20);
        assert_eq!(
            doc.visible().get("cfg|appearance.theme"),
            Some(&json!({"v": 2}))
        );
        assert_eq!(doc.vector[&a], 2);
    }

    #[test]
    fn concurrent_edits_keep_both_frontiers_and_loser_does_not_vanish() {
        let a = actor('a');
        let b = actor('b');
        let mut x = SyncDocument::new();
        let mut y = SyncDocument::new();
        change(&mut x, "k", json!({"by": "a"}), &a, 100);
        change(&mut y, "k", json!({"by": "b"}), &b, 200);
        let mut mx = x.clone();
        mx.merge(&y).unwrap();
        let mut my = y.clone();
        my.merge(&x).unwrap();
        assert_eq!(mx, my);
        assert_eq!(mx.records["k"].len(), 2);
        // 当前可见取 wall 较大者，但并发版本仍保留，后续合并不会丢。
        assert_eq!(mx.visible()["k"], json!({"by": "b"}));
    }

    #[test]
    fn delete_wins_concurrent_but_readd_after_observing_delete_wins() {
        let a = actor('a');
        let b = actor('b');
        let mut x = SyncDocument::new();
        let mut y = SyncDocument::new();
        change(&mut x, "k", json!({"v": 1}), &a, 100);
        y.merge(&x).unwrap();
        // 并发：a 修改，b 删除（b 没看到 a 的新修改）
        change(&mut x, "k", json!({"v": 2}), &a, 200);
        y.change("k", None, &b, 300).unwrap();
        let mut merged = x.clone();
        merged.merge(&y).unwrap();
        assert!(!merged.visible().contains_key("k")); // 并发删除优先
        // a 观察到删除后重新添加
        let mut after = merged.clone();
        change(&mut after, "k", json!({"v": 3}), &a, 400);
        assert_eq!(after.visible()["k"], json!({"v": 3}));
        assert_eq!(after.records["k"].len(), 1);
    }

    #[test]
    fn merge_is_commutative_associative_and_idempotent() {
        let a = actor('a');
        let b = actor('b');
        let c = actor('c');
        let mut da = SyncDocument::new();
        let mut db = SyncDocument::new();
        let mut dc = SyncDocument::new();
        change(&mut da, "x", json!({"v": 1}), &a, 10);
        change(&mut db, "y", json!({"v": 2}), &b, 20);
        change(&mut dc, "x", json!({"v": 3}), &c, 30);
        let mut ab = da.clone();
        ab.merge(&db).unwrap();
        let mut ba = db.clone();
        ba.merge(&da).unwrap();
        assert_eq!(ab, ba);
        let mut ab_c = ab.clone();
        ab_c.merge(&dc).unwrap();
        let mut bc = db.clone();
        bc.merge(&dc).unwrap();
        let mut a_bc = da.clone();
        a_bc.merge(&bc).unwrap();
        assert_eq!(ab_c, a_bc);
        let mut idem = ab_c.clone();
        idem.merge(&ab_c).unwrap();
        assert_eq!(idem, ab_c);
    }

    #[test]
    fn same_dot_different_content_is_rejected() {
        let a = actor('a');
        let mut x = SyncDocument::new();
        let mut y = SyncDocument::new();
        change(&mut x, "k", json!({"v": 1}), &a, 10);
        change(&mut y, "k", json!({"v": 2}), &a, 10);
        assert!(x.merge(&y).is_err());
    }

    #[test]
    fn json_roundtrip_and_validation() {
        let a = actor('a');
        let mut doc = SyncDocument::new();
        change(
            &mut doc,
            "cfg|appearance.accent",
            json!({"v": "mint"}),
            &a,
            10,
        );
        let raw = doc.to_json();
        assert_eq!(SyncDocument::from_json(&raw).unwrap(), doc);
        // 缺少因果上下文
        let mut bad = raw.clone();
        bad["records"]["k"] = json!([{
            "actor": actor('b'), "counter": 1, "wall": 1, "seen": {}, "value": {}
        }]);
        assert!(SyncDocument::from_json(&bad).is_err());
        // 非对象内容
        let mut bad2 = raw.clone();
        bad2["records"]["cfg|appearance.accent"][0]["value"] = json!(1);
        assert!(SyncDocument::from_json(&bad2).is_err());
    }

    #[test]
    fn slot_roundtrip_and_corruption_checks() {
        let a = actor('a');
        let mut doc = SyncDocument::new();
        change(
            &mut doc,
            "cfg|appearance.accent",
            json!({"v": "mint"}),
            &a,
            10,
        );
        let slot = SyncSlot {
            device: a.clone(),
            sequence: 2,
            document: doc,
        };
        assert_eq!(slot.filename(), format!("{a}.a.json"));
        let bytes = slot.encode().unwrap();
        let back = SyncSlot::decode(&bytes, &slot.filename()).unwrap();
        assert_eq!(back, slot);
        // 校验和失败（改动内容里的任意一个字节）
        let mut bad = bytes.clone();
        let pos = bad.iter().position(|&b| b == b'm').unwrap_or(0);
        bad[pos] ^= 0x01;
        assert!(SyncSlot::decode(&bad, &slot.filename()).is_err());
        // 文件名不匹配
        assert!(SyncSlot::decode(&bytes, &format!("{a}.b.json")).is_err());
    }

    #[test]
    fn slot_names() {
        assert!(is_slot_name(&format!("{}.a.json", actor('a'))));
        assert!(is_slot_name(&format!("{}.b.json", actor('a'))));
        assert!(!is_slot_name("foo.a.json"));
        assert!(!is_slot_name(&format!("{}.c.json", actor('a'))));
        assert!(!is_slot_name(&format!("{}.a.json.bak", actor('a'))));
    }
}

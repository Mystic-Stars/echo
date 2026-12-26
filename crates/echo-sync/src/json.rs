//! 确定性 JSON、SHA-256 和设备身份。

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// 与 `serde_json` 的 Map 无关的递归键排序序列化（对象键按字节序升序）。
///
/// 同步槽的校验和、发布指纹都依赖同一份数据得到完全一致的字节，
/// 因此在写入任何 JSON 前都经过这里。
pub fn canonical_string(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            let _ = write!(out, "{n}");
        }
        Value::String(s) => {
            // serde_json 的字符串转义是确定的。
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()));
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(
                    &serde_json::to_string(key.as_str()).unwrap_or_else(|_| "\"\"".into()),
                );
                out.push(':');
                if let Some(v) = map.get(key.as_str()) {
                    write_canonical(v, out);
                } else {
                    out.push_str("null");
                }
            }
            out.push('}');
        }
    }
}

/// 值相等（按键排序后比较，避免对象字段顺序影响）。
pub fn same_json(a: &Value, b: &Value) -> bool {
    canonical_string(a) == canonical_string(b)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn json_sha256(value: &Value) -> String {
    sha256_hex(canonical_string(value).as_bytes())
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 32 位十六进制随机标识（设备身份、profile、writer）。
///
/// 不引入第三方随机库：用系统时间纳秒、进程号、单调计数和栈地址混合后做 SHA-256，
/// 取前 16 字节。只要求跨设备唯一、不要求不可预测。
pub fn new_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let stack = &seq as *const u64 as usize;
    let mut hasher = Sha256::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(seq.to_le_bytes());
    hasher.update(pid.to_le_bytes());
    hasher.update(stack.to_le_bytes());
    // 另混入一个高精度时间点，避免同一纳秒内重复。
    let again = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    hasher.update(again.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for b in &digest[..16] {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_sorts_nested_keys() {
        let a = json!({"b": 1, "a": {"z": true, "c": [1, {"y": "x", "d": null}]}});
        let b = json!({"a": {"c": [1, {"d": null, "y": "x"}], "z": true}, "b": 1});
        assert_eq!(canonical_string(&a), canonical_string(&b));
        assert_eq!(
            canonical_string(&a),
            r#"{"a":{"c":[1,{"d":null,"y":"x"}],"z":true},"b":1}"#
        );
        assert_ne!(json_sha256(&a), json_sha256(&json!({})));
    }

    #[test]
    fn ids_are_32_hex_and_unique() {
        let a = new_id();
        let b = new_id();
        assert_eq!(a.len(), 32);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_ne!(a, b);
    }

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}

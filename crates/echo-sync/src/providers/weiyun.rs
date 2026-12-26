//! 腾讯微云：MCP JSON-RPC + API Key（或网页登录 token），512 KiB 边界 SHA-1 状态哈希上传。

use std::sync::Mutex;
use std::time::Duration;

use echo_core::config::Sync as SyncSettings;
use serde_json::{Value, json};

use super::{base64_encode, md5_hex, require_slot_name, sha1_hex, sync_folder};
use crate::cloud_http::{self, MAX_RESPONSE};
use crate::error::{Result, SyncError};
use crate::store::Credentials;
use crate::webdav::{RemoteFile, RemoteStore, WriteCondition};

const MCP_URL: &str = "https://www.weiyun.com/api/v3/mcpserver";

struct DirState {
    dir_key: String,
    parent_key: String,
}

struct Entry {
    name: String,
    file_id: String,
    parent_key: String,
}

pub struct WeiyunStore {
    token: String,
    directory_name: String,
    directory: Mutex<Option<DirState>>,
    root_parent: Mutex<Option<String>>,
    call_id: Mutex<u64>,
}

impl WeiyunStore {
    pub fn new(settings: &SyncSettings, creds: &Credentials) -> Result<Self> {
        let token = parse_weiyun_token(&creds.password)?;
        Ok(WeiyunStore {
            token,
            directory_name: sync_folder(settings),
            directory: Mutex::new(None),
            root_parent: Mutex::new(None),
            call_id: Mutex::new(0),
        })
    }

    fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        let id = {
            let mut guard = self.call_id.lock().unwrap();
            *guard += 1;
            *guard
        };
        let body = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": format!("weiyun.{name}"), "arguments": arguments},
        });
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
        let headers = vec![
            ("WyHeader".into(), format!("mcp_token={}", self.token)),
            ("Content-Type".into(), "application/json".into()),
        ];
        let response =
            cloud_http::request("POST", MCP_URL, &headers, Some(&bytes), MAX_RESPONSE, false)?;
        if !(200..300).contains(&response.status) {
            return Err(SyncError::new("微云授权或接口请求失败"));
        }
        let value = response
            .json()
            .map_err(|_| SyncError::new("微云授权或接口请求失败"))?;
        if value.get("error").is_some_and(|e| !e.is_null()) {
            return Err(SyncError::new("微云授权或接口请求失败"));
        }
        let result = value
            .get("result")
            .ok_or_else(|| SyncError::new("微云响应无效"))?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            return Err(SyncError::new("微云拒绝请求，请检查授权目录和 Token"));
        }
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find_map(|item| {
                    (item.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| item.get("text").and_then(Value::as_str))
                        .flatten()
                })
            })
            .ok_or_else(|| SyncError::new("微云响应无效"))?;
        let parsed: Value =
            serde_json::from_str(text).map_err(|_| SyncError::new("微云响应无效"))?;
        if parsed.get("error").is_some_and(|e| !e.is_null())
            || parsed
                .get("code")
                .and_then(Value::as_i64)
                .is_some_and(|c| c != 0)
        {
            let code = parsed
                .get("code")
                .map(Value::to_string)
                .unwrap_or_else(|| "-".into());
            return Err(SyncError::new(format!(
                "微云 {name} 操作失败（服务码 {code}），请检查授权目录"
            )));
        }
        Ok(parsed)
    }

    fn entries(&self, root: bool) -> Result<Vec<Entry>> {
        let (dir_key, parent_key) = if root {
            (String::new(), String::new())
        } else {
            let guard = self.directory.lock().unwrap();
            let state = guard
                .as_ref()
                .ok_or_else(|| SyncError::new("微云同步目录尚未就绪"))?;
            (state.dir_key.clone(), state.parent_key.clone())
        };
        let mut out = Vec::new();
        let mut offset = 0u64;
        while offset < 10_000 {
            let arguments = if root {
                json!({"limit": 50, "offset": offset, "get_type": 0})
            } else {
                json!({
                    "limit": 50,
                    "offset": offset,
                    "get_type": 0,
                    "dir_key": dir_key,
                    "pdir_key": parent_key,
                })
            };
            let page = self.call("list", arguments)?;
            let mut count = 0usize;
            if root
                && let Some(p) = page
                    .get("pdir_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                *self.root_parent.lock().unwrap() = Some(p.to_owned());
            }
            let page_parent = page
                .get("pdir_key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| parent_key.clone());
            if let Some(dirs) = page.get("dir_list").and_then(Value::as_array) {
                for dir in dirs {
                    let name = dir
                        .get("dir_name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = dir
                        .get("dir_key")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if name.is_empty() || id.is_empty() {
                        continue;
                    }
                    count += 1;
                    out.push(Entry {
                        name: name.to_owned(),
                        file_id: id.to_owned(),
                        parent_key: page_parent.clone(),
                    });
                }
            }
            if let Some(files) = page.get("file_list").and_then(Value::as_array) {
                for file in files {
                    let name = file
                        .get("filename")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = file
                        .get("file_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if name.is_empty() || id.is_empty() {
                        continue;
                    }
                    count += 1;
                    out.push(Entry {
                        name: name.to_owned(),
                        file_id: id.to_owned(),
                        parent_key: page_parent.clone(),
                    });
                }
            }
            let finish = page.get("finish_flag").is_some_and(|v| {
                v.as_bool() == Some(true) || v.as_i64() == Some(1) || v.as_str() == Some("1")
            });
            if finish || (page.get("finish_flag").is_none() && count < 50) {
                return Ok(out);
            }
            if count == 0 {
                return Ok(out);
            }
            offset += 50;
        }
        Err(SyncError::new("微云授权目录项目过多，请选择专用目录"))
    }

    fn ensure_folder(&self, create: bool) -> Result<Option<DirState>> {
        if let Some(state) = self.directory.lock().unwrap().as_ref() {
            return Ok(Some(DirState {
                dir_key: state.dir_key.clone(),
                parent_key: state.parent_key.clone(),
            }));
        }
        let roots = self.entries(true)?;
        let matches: Vec<&Entry> = roots
            .iter()
            .filter(|e| e.name == self.directory_name)
            .collect();
        let state = match matches.len() {
            0 => {
                if !create {
                    return Ok(None);
                }
                let parent = self
                    .root_parent
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or_else(|| SyncError::new("微云未授予文件目录权限"))?;
                let created = self.call(
                    "create_dir",
                    json!({"pdir_key": parent, "dir_name": self.directory_name}),
                )?;
                let dir_key = created
                    .get("dir_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| SyncError::new("微云创建同步目录失败"))?
                    .to_owned();
                DirState {
                    dir_key,
                    parent_key: parent,
                }
            }
            1 => DirState {
                dir_key: matches[0].file_id.clone(),
                parent_key: matches[0].parent_key.clone(),
            },
            _ => return Err(SyncError::new("微云存在重名同步文件夹，请更换目录名")),
        };
        *self.directory.lock().unwrap() = Some(DirState {
            dir_key: state.dir_key.clone(),
            parent_key: state.parent_key.clone(),
        });
        Ok(Some(state))
    }

    fn find(&self, name: &str) -> Result<Option<Entry>> {
        let Some(_) = self.ensure_folder(false)? else {
            return Ok(None);
        };
        let matches: Vec<Entry> = self
            .entries(false)?
            .into_iter()
            .filter(|e| e.name == name)
            .collect();
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.into_iter().next()),
            _ => Err(SyncError::new("微云产生了重名快照，暂停同步以避免覆盖")),
        }
    }
}

impl RemoteStore for WeiyunStore {
    fn prepare(&self) -> Result<()> {
        self.ensure_folder(true).map(|_| ())
    }

    fn list(&self) -> Result<Vec<String>> {
        if self.ensure_folder(false)?.is_none() {
            return Ok(Vec::new());
        }
        Ok(self
            .entries(false)?
            .into_iter()
            .map(|e| e.name)
            .filter(|name| crate::document::is_slot_name(name))
            .collect())
    }

    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
        require_slot_name(name)?;
        let Some(entry) = self.find(name)? else {
            return Ok(RemoteFile::default());
        };
        let state = self.directory.lock().unwrap();
        let dir_key = state
            .as_ref()
            .map(|s| s.dir_key.clone())
            .ok_or_else(|| SyncError::new("微云同步目录尚未就绪"))?;
        drop(state);
        let parent = if entry.parent_key.is_empty() {
            dir_key
        } else {
            entry.parent_key
        };
        let data = self.call(
            "download",
            json!({"items": [{"file_id": entry.file_id, "pdir_key": parent}]}),
        )?;
        let item = data
            .get("items")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .ok_or_else(|| SyncError::new("微云快照下载失败"))?;
        let url = item
            .get("https_download_url")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("https://"))
            .ok_or_else(|| SyncError::new("微云快照下载失败"))?;
        let cookie = item
            .get("cookie")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let headers = if cookie.is_empty() {
            vec![]
        } else {
            vec![("Cookie".into(), cookie.to_owned())]
        };
        let response = cloud_http::request("GET", url, &headers, None, limit, true)?;
        if response.status != 200 {
            return Err(SyncError::new("微云快照下载失败"));
        }
        Ok(RemoteFile {
            bytes: Some(response.body),
            etag: None,
        })
    }

    fn write(
        &self,
        name: &str,
        bytes: &[u8],
        _condition: WriteCondition<'_>,
        limit: usize,
    ) -> Result<bool> {
        require_slot_name(name)?;
        if bytes.len() > limit {
            return Err(SyncError::new("同步快照超过大小限制"));
        }
        let Some(state) = self.ensure_folder(true)? else {
            return Err(SyncError::new("微云同步目录尚未就绪"));
        };
        if let Some(existing) = self.find(name)? {
            let parent = if existing.parent_key.is_empty() {
                state.dir_key.clone()
            } else {
                existing.parent_key.clone()
            };
            self.call(
                "delete",
                json!({
                    "file_list": [{"file_id": existing.file_id, "pdir_key": parent}],
                    "delete_completely": true,
                }),
            )?;
            let mut gone = false;
            for attempt in 0..6 {
                if self.find(name)?.is_none() {
                    gone = true;
                    break;
                }
                if attempt < 5 {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            if !gone {
                return Err(SyncError::new("微云旧分区尚未更新，请稍后重试"));
            }
        }
        let hashes = weiyun_upload_hashes(bytes);
        let file_size = bytes.len();
        let mut uploaded = false;
        for _ in 0..512 {
            let first = self.call(
                "upload",
                json!({
                    "filename": name,
                    "file_size": file_size,
                    "pdir_key": state.dir_key,
                    "file_sha": hashes.file_sha,
                    "file_md5": hashes.file_md5,
                    "block_sha_list": hashes.block_sha_list,
                    "check_sha": hashes.check_sha,
                    "check_data": hashes.check_data,
                }),
            )?;
            if first.get("file_exist").and_then(Value::as_bool) == Some(true)
                || upload_state_done(&first)
            {
                uploaded = true;
                break;
            }
            let channels = first
                .get("channel_list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let Some(channel) = channels
                .iter()
                .find(|c| c.get("len").and_then(Value::as_i64).unwrap_or(0) > 0)
            else {
                return Err(SyncError::new("微云未返回上传通道"));
            };
            let offset = channel.get("offset").and_then(Value::as_i64).unwrap_or(-1);
            let len = channel.get("len").and_then(Value::as_i64).unwrap_or(-1);
            if offset < 0 || len <= 0 {
                return Err(SyncError::new("微云返回了无效的上传分片"));
            }
            let start = offset as usize;
            let end = start.saturating_add(len as usize).min(bytes.len());
            if start >= bytes.len() || end <= start {
                return Err(SyncError::new("微云返回了无效的上传分片"));
            }
            let channel_id = channel
                .get("channel_id")
                .or_else(|| first.get("channel_id"))
                .cloned()
                .unwrap_or(Value::Null);
            let upload_key = first.get("upload_key").cloned().unwrap_or(Value::Null);
            let ex = first.get("ex").cloned().unwrap_or(Value::Null);
            let second = self.call(
                "upload",
                json!({
                    "filename": name,
                    "file_size": file_size,
                    "file_sha": hashes.file_sha,
                    "block_sha_list": [],
                    "check_sha": hashes.check_sha,
                    "upload_key": upload_key,
                    "channel_list": channels,
                    "channel_id": channel_id,
                    "ex": ex,
                    "file_data": base64_encode(&bytes[start..end]),
                }),
            )?;
            if upload_state_done(&second) {
                uploaded = true;
                break;
            }
        }
        if !uploaded {
            return Err(SyncError::new("微云上传尚未完成"));
        }
        Ok(true)
    }
}

fn upload_state_done(value: &Value) -> bool {
    value
        .get("upload_state")
        .is_some_and(|s| s.as_i64() == Some(2) || s.as_str() == Some("2"))
}

fn valid_token(token: &str) -> bool {
    (16..=2048).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn parse_weiyun_token(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if let Some(pos) = trimmed.find("MCP_TOKEN") {
        let after = &trimmed[pos + "MCP_TOKEN".len()..];
        let after = after.trim_start();
        if let Some(rest) = after.strip_prefix(['=', ':']) {
            let rest = rest.trim_start().trim_start_matches(['"', '\'']);
            let token: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
                .collect();
            if valid_token(&token) {
                return Ok(token);
            }
        }
    }
    if valid_token(trimmed) {
        return Ok(trimmed.to_owned());
    }
    Err(SyncError::new(
        "未识别到微云 API Key，请粘贴从微云官网复制完整 API Key",
    ))
}

struct WeiyunHashes {
    file_sha: String,
    file_md5: String,
    block_sha_list: Vec<String>,
    check_sha: String,
    check_data: String,
}

fn rotate(x: u32, n: u32) -> u32 {
    x.rotate_left(n)
}

/// 微云上传协议要求：每 512 KiB 边界的小端 SHA-1 链式状态快照，而非标准最终摘要。
fn weiyun_upload_hashes(bytes: &[u8]) -> WeiyunHashes {
    let snapshot = |state: &[u32; 5]| -> String {
        let mut out = String::with_capacity(40);
        for word in state {
            for byte in word.to_le_bytes() {
                use std::fmt::Write as _;
                let _ = write!(out, "{byte:02x}");
            }
        }
        out
    };
    let len = bytes.len();
    let last = if len.is_multiple_of(524_288) {
        524_288
    } else {
        len % 524_288
    };
    let check = if last % 128 == 0 { 128 } else { last % 128 };
    let before = len.saturating_sub(check);
    let mut blocks = Vec::new();
    let mut state: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    let mut offset = 0usize;
    while offset + 64 <= before {
        process_sha1_block(&mut state, &bytes[offset..offset + 64]);
        offset += 64;
        if offset.is_multiple_of(524_288) && offset != 0 {
            blocks.push(snapshot(&state));
        }
    }
    let check_sha = snapshot(&state);
    let file_sha = sha1_hex(bytes);
    blocks.push(file_sha.clone());
    WeiyunHashes {
        file_sha,
        file_md5: md5_hex(bytes),
        block_sha_list: blocks,
        check_sha,
        check_data: base64_encode(&bytes[before..]),
    }
}

fn process_sha1_block(state: &mut [u32; 5], block: &[u8]) {
    let mut words = [0u32; 80];
    for i in 0..16 {
        words[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
        ]);
    }
    for i in 16..80 {
        words[i] = rotate(
            words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16],
            1,
        );
    }
    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    for (i, &word) in words.iter().enumerate() {
        let (f, k) = if i < 20 {
            ((b & c) | ((!b) & d), 0x5a82_7999)
        } else if i < 40 {
            (b ^ c ^ d, 0x6ed9_eba1)
        } else if i < 60 {
            ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc)
        } else {
            (b ^ c ^ d, 0xca62_c1d6)
        };
        let next = rotate(a, 5)
            .wrapping_add(f)
            .wrapping_add(e)
            .wrapping_add(k)
            .wrapping_add(word);
        e = d;
        d = c;
        c = rotate(b, 30);
        b = a;
        a = next;
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_parsing() {
        let key = "testkey_0123456789_-ABCDEF";
        assert_eq!(parse_weiyun_token(key).unwrap(), key);
        assert_eq!(
            parse_weiyun_token(&format!("MCP_TOKEN=\"{key}\"")).unwrap(),
            key
        );
        assert_eq!(
            parse_weiyun_token(&format!("WEIYUN_MCP_TOKEN: {key};")).unwrap(),
            key
        );
        assert!(parse_weiyun_token("short").is_err());
    }

    #[test]
    fn upload_hashes_small_and_boundary() {
        let data = b"hello weiyun upload";
        let h = weiyun_upload_hashes(data);
        assert_eq!(h.file_sha, sha1_hex(data));
        assert_eq!(h.file_md5, md5_hex(data));
        assert_eq!(h.block_sha_list, vec![h.file_sha.clone()]);
        // 小于 128 字节时 before=0，check_sha 为初始状态，check_data 为全部内容
        assert_eq!(h.check_sha, "0123456789abcdeffedcba9876543210f0e1d2c3");
        assert_eq!(h.check_data, base64_encode(data));

        let data = vec![7u8; 1024 * 1024 + 130];
        let h = weiyun_upload_hashes(&data);
        // 1 MiB 边界产生两个状态快照，末尾再加最终 SHA-1
        assert_eq!(h.block_sha_list.len(), 3);
        assert_eq!(h.block_sha_list.last().unwrap(), &sha1_hex(&data));
        assert_eq!(h.check_data, base64_encode(&data[data.len() - 2..]));
        assert_eq!(h.check_sha.len(), 40);
    }
}

//! 夸克网盘：官方开放接口 + access/refresh token 轮换 + 删除旧槽后单片上传。

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use echo_core::config::Sync as SyncSettings;
use serde_json::{Value, json};

use super::{md5_hex, require_slot_name, rotated_credentials, sha1_hex, sha256_text, sync_folder};
use crate::cloud_http::{self, MAX_RESPONSE};
use crate::error::{Result, SyncError};
use crate::json::new_id;
use crate::store::Credentials;
use crate::webdav::{RemoteFile, RemoteStore, WriteCondition};

const API_BASE: &str = "https://open-api-drive.quark.cn";
const CLIENT: &str = "third_party_agent";
pub(crate) const SIGN: &str = "cf134812e2de4032bd1cb7c3727e84b3";
const AGENT: &str = "echo";
const DEVICE_NAME: &str = "Echo Windows";

struct ApiFailure {
    errno: i64,
    error: SyncError,
}

impl ApiFailure {
    fn other(error: SyncError) -> Self {
        ApiFailure { errno: -1, error }
    }
}

pub struct QuarkStore {
    credentials: Credentials,
    token: Mutex<Value>,
    directory_name: String,
    directory: Mutex<Option<String>>,
    rotated: Mutex<Option<Credentials>>,
}

impl QuarkStore {
    pub fn new(settings: &SyncSettings, creds: &Credentials) -> Result<Self> {
        let token: Value = serde_json::from_str(creds.password.trim())
            .map_err(|_| SyncError::new("请填写夸克网盘登录凭据（网页授权后的 Token JSON）"))?;
        if token
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(SyncError::new("夸克网盘凭据缺少 access_token，请重新登录"));
        }
        Ok(QuarkStore {
            credentials: creds.clone(),
            token: Mutex::new(token),
            directory_name: sync_folder(settings),
            directory: Mutex::new(None),
            rotated: Mutex::new(None),
        })
    }

    fn token_string(&self, key: &str) -> String {
        self.token
            .lock()
            .unwrap()
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn auth_query(&self) -> Value {
        json!({
            "access_token": self.token_string("access_token"),
            "device_id": self.token_string("device_id"),
            "platform": "android",
        })
    }

    fn api(
        &self,
        method: &str,
        path: &str,
        query: Option<&Value>,
        body: Option<&Value>,
    ) -> std::result::Result<Value, ApiFailure> {
        let mut params: Vec<(String, String)> = vec![("req_id".into(), new_id())];
        if let Some(query) = query.and_then(Value::as_object) {
            for (k, v) in query {
                let text = match v {
                    Value::String(s) => s.clone(),
                    Value::Null => continue,
                    other => other.to_string(),
                };
                params.push((k.clone(), text));
            }
        }
        let mut url = format!("{API_BASE}{path}");
        if !params.is_empty() {
            let pairs: Vec<(&str, &str)> = params
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            url.push('?');
            url.push_str(&cloud_http::form_encode(&pairs));
        }
        let time = now_millis().to_string();
        let signed = format!("{method}&{path}&{time}&{SIGN}");
        let headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "application/json".into()),
            ("x-pan-client-id".into(), CLIENT.into()),
            ("x-pan-tm".into(), time),
            ("x-pan-token".into(), sha256_text(&signed)),
        ];
        let body_bytes = body.and_then(|b| serde_json::to_vec(b).ok());
        let response = cloud_http::request(
            method,
            &url,
            &headers,
            body_bytes.as_deref(),
            MAX_RESPONSE,
            false,
        )
        .map_err(ApiFailure::other)?;
        if response.status != 200 {
            let (errno, message) = quark_error(&response);
            return Err(ApiFailure {
                errno,
                error: SyncError::new(message),
            });
        }
        let value = response.json().map_err(ApiFailure::other)?;
        if value.get("status").and_then(Value::as_i64).unwrap_or(-1) != 0 {
            let errno = value.get("errno").and_then(Value::as_i64).unwrap_or(-1);
            let message = value
                .get("agent_msg")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| value.get("error_info").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "夸克网盘接口请求失败，请重新登录".into());
            return Err(ApiFailure {
                errno,
                error: SyncError::new(message),
            });
        }
        Ok(value.get("data").cloned().unwrap_or_else(|| json!({})))
    }

    fn adopt_token(&self, updated: Value) {
        {
            let mut token = self.token.lock().unwrap();
            if let Some(map) = updated.as_object() {
                {
                    let target = token.as_object_mut().unwrap();
                    for (k, v) in map {
                        target.insert(k.clone(), v.clone());
                    }
                }
                let expires_at = [
                    "access_token_expires_at",
                    "expires_at",
                    "expire_at",
                    "expire_time",
                ]
                .iter()
                .find_map(|key| {
                    token
                        .get(*key)
                        .and_then(Value::as_i64)
                        .filter(|v| *v > 0)
                        .map(normalize_expires)
                })
                .or_else(|| {
                    let seconds = token
                        .get("expires_in")
                        .and_then(Value::as_i64)
                        .or_else(|| token.get("expire_in").and_then(Value::as_i64));
                    seconds.filter(|s| *s > 0).map(|s| now_millis() + s * 1000)
                })
                .unwrap_or_else(|| now_millis() + 7_200_000);
                token
                    .as_object_mut()
                    .unwrap()
                    .insert("access_token_expires_at".into(), Value::from(expires_at));
            }
            let encoded = token.to_string();
            *self.rotated.lock().unwrap() = Some(rotated_credentials(&self.credentials, encoded));
        }
    }

    fn refresh(&self) -> Result<()> {
        let refresh_token = self.token_string("refresh_token");
        if refresh_token.is_empty() {
            return Err(SyncError::new("夸克网盘登录已失效，请重新登录夸克后同步"));
        }
        let body = json!({
            "refresh_token": refresh_token,
            "device_id": self.token_string("device_id"),
        });
        let updated = self
            .api(
                "POST",
                "/agent/v1/oauth/access_token/rotate",
                None,
                Some(&body),
            )
            .map_err(|_| SyncError::new("夸克网盘登录已失效，请重新登录夸克后同步"))?;
        self.adopt_token(updated);
        if self.token_string("access_token").is_empty() {
            return Err(SyncError::new("夸克网盘刷新登录未返回新令牌，请重新登录"));
        }
        Ok(())
    }

    fn authenticate(&self, force: bool) -> Result<()> {
        if self.token_string("access_token").is_empty() {
            return Err(SyncError::new("夸克网盘未登录，请先填写登录凭据"));
        }
        let expires = self
            .token
            .lock()
            .unwrap()
            .get("access_token_expires_at")
            .and_then(Value::as_i64)
            .map(normalize_expires)
            .unwrap_or(0);
        if force || (expires > 0 && expires < now_millis() + 120_000) {
            self.refresh()?;
        }
        Ok(())
    }

    fn authorized(&self, path: &str, body: &Value) -> Result<Value> {
        self.authenticate(false)?;
        let query = self.auth_query();
        match self.api("POST", path, Some(&query), Some(body)) {
            Ok(value) => Ok(value),
            Err(f) if f.errno == 11001 => {
                self.refresh()?;
                let query = self.auth_query();
                self.api("POST", path, Some(&query), Some(body))
                    .map_err(|f| f.error)
            }
            Err(f) => Err(f.error),
        }
    }

    fn entries(&self, fid: &str) -> Result<Vec<(String, String)>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();
        for _ in 0..50 {
            let mut body = json!({
                "parent_fid": fid,
                "size": 100,
                "sort": "file_name:asc",
            });
            if let Some(cursor) = &cursor {
                body["query_cursor"] = Value::from(cursor.clone());
            }
            let data = self.authorized("/open/v1/file/list", &body)?;
            if let Some(files) = data.get("file_list").and_then(Value::as_array) {
                for file in files {
                    let name = file
                        .get("filename")
                        .and_then(Value::as_str)
                        .or_else(|| file.get("file_name").and_then(Value::as_str))
                        .unwrap_or_default();
                    let id = file.get("fid").and_then(Value::as_str).unwrap_or_default();
                    if name.is_empty() || id.is_empty() {
                        return Err(SyncError::new("夸克网盘文件列表格式无效"));
                    }
                    all.push((name.to_owned(), id.to_owned()));
                }
            }
            let next = data
                .get("next_query_cursor")
                .filter(|v| !v.is_null())
                .or_else(|| data.get("next_cursor").filter(|v| !v.is_null()));
            let next = next.and_then(|v| {
                (!v.as_str().unwrap_or_default().is_empty()).then(|| {
                    v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                })
            });
            let last_page = data
                .get("last_page")
                .and_then(Value::as_bool)
                .unwrap_or(next.is_none());
            if last_page {
                return Ok(all);
            }
            let Some(next) = next else {
                return Err(SyncError::new("夸克网盘分页游标无效"));
            };
            if !seen.insert(next.clone()) {
                return Err(SyncError::new("夸克网盘分页游标无效"));
            }
            cursor = Some(next);
        }
        Err(SyncError::new("夸克网盘目录项目过多，请选择专用目录"))
    }

    fn ensure_folder(&self, create: bool) -> Result<Option<String>> {
        if let Some(id) = self.directory.lock().unwrap().clone() {
            return Ok(Some(id));
        }
        let roots = self.entries("0")?;
        let matches: Vec<&(String, String)> = roots
            .iter()
            .filter(|(name, _)| name == &self.directory_name)
            .collect();
        let id = match matches.len() {
            0 => {
                if !create {
                    return Ok(None);
                }
                let data =
                    self.authorized("/open/v1/dir", &json!({"dir_path": self.directory_name}))?;
                data.get("fid")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| SyncError::new("夸克网盘创建同步目录失败"))?
                    .to_owned()
            }
            1 => matches[0].1.clone(),
            _ => return Err(SyncError::new("夸克网盘存在重名同步目录")),
        };
        *self.directory.lock().unwrap() = Some(id.clone());
        Ok(Some(id))
    }

    fn find(&self, name: &str) -> Result<Option<String>> {
        let Some(dir) = self.ensure_folder(false)? else {
            return Ok(None);
        };
        Ok(self
            .entries(&dir)?
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, id)| id))
    }
}

impl RemoteStore for QuarkStore {
    fn prepare(&self) -> Result<()> {
        let data = self.authorized("/open/v1/dir", &json!({"dir_path": self.directory_name}))?;
        let fid = data
            .get("fid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| SyncError::new("夸克网盘同步目录不可用"))?
            .to_owned();
        *self.directory.lock().unwrap() = Some(fid);
        Ok(())
    }

    fn list(&self) -> Result<Vec<String>> {
        let Some(dir) = self.ensure_folder(false)? else {
            return Ok(Vec::new());
        };
        Ok(self
            .entries(&dir)?
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| crate::document::is_slot_name(name))
            .collect())
    }

    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
        require_slot_name(name)?;
        let Some(fid) = self.find(name)? else {
            return Ok(RemoteFile::default());
        };
        let data = self.authorized("/open/v1/file/get_download_url", &json!({"fid": fid}))?;
        let url = data
            .get("download_url")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("https://"))
            .ok_or_else(|| SyncError::new("夸克网盘未返回有效下载地址"))?;
        if !cloud_http::host_matches(url, &["quark.cn", "aliyuncs.com"]) {
            return Err(SyncError::new("夸克网盘下载地址不受信任"));
        }
        let host = url
            .strip_prefix("https://")
            .and_then(|r| r.split('/').next())
            .unwrap_or_default()
            .split(':')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_quark = host == "quark.cn" || host.ends_with(".quark.cn");
        let headers = if is_quark {
            vec![(
                "Cookie".into(),
                format!(
                    "x_pan_client_id={CLIENT};x_pan_access_token={}",
                    self.token_string("access_token")
                ),
            )]
        } else {
            vec![]
        };
        let response = cloud_http::request("GET", url, &headers, None, limit, true)?;
        if response.status != 200 {
            return Err(SyncError::new(format!(
                "夸克网盘快照下载失败（HTTP {}）",
                response.status
            )));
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
        let Some(dir) = self.ensure_folder(true)? else {
            return Err(SyncError::new("夸克网盘同步目录不可用"));
        };
        if let Some(prior) = self.find(name)? {
            self.authorized(
                "/open/v1/file/delete",
                &json!({"action_type": 1, "fid_list": [prior]}),
            )?;
            let mut removed = false;
            for attempt in 0..10 {
                if self.find(name)?.is_none() {
                    removed = true;
                    break;
                }
                if attempt < 9 {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            if !removed {
                return Err(SyncError::new("夸克网盘旧快照尚未移除，请稍后重试"));
            }
        }
        let sha1 = sha1_hex(bytes);
        let md5 = md5_hex(bytes);
        let pre = self.authorized(
            "/open/v1/file/upload_pre",
            &json!({
                "file_name": name,
                "size": bytes.len(),
                "sha1": sha1,
                "md5": md5,
                "pdir_fid": dir,
                "format_type": "application/json",
                "parallel_upload": true,
                "hash_update": false,
                "same_path_file_reuse": true,
                "same_path_reuse": true,
                "device_id": self.token_string("device_id"),
                "device_name": DEVICE_NAME,
                "agent_id": AGENT,
            }),
        )?;
        if pre.get("finish").and_then(Value::as_bool) == Some(true) {
            return Ok(true);
        }
        let task = pre
            .get("task_id")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("夸克网盘上传未返回任务 ID"))?;
        let hash = self.authorized(
            "/open/v1/file/update/hash",
            &json!({"task_id": task, "sha1": sha1, "md5": md5}),
        )?;
        if hash.get("finish").and_then(Value::as_bool) == Some(true) {
            return Ok(true);
        }
        let urls = self.authorized(
            "/open/v1/file/get_upload_urls",
            &json!({
                "task_id": task,
                "part_info_list": [{"part_number": 1, "part_size": bytes.len()}],
            }),
        )?;
        let parts = urls
            .get("upload_urls")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 1)
            .ok_or_else(|| SyncError::new("夸克网盘返回了不支持的的上传分片"))?;
        let part = &parts[0];
        let upload_url = part
            .get("upload_url")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("https://"))
            .ok_or_else(|| SyncError::new("夸克网盘未返回上传地址"))?;
        if !cloud_http::host_matches(upload_url, &["quark.cn", "aliyuncs.com"]) {
            return Err(SyncError::new("夸克网盘上传地址不受信任"));
        }
        let mut headers: Vec<(String, String)> = Vec::new();
        let common = urls
            .get("common_headers")
            .filter(|v| v.is_object())
            .or_else(|| pre.get("common_headers").filter(|v| v.is_object()));
        if let Some(common) = common.and_then(Value::as_object) {
            for (k, v) in common {
                if let Some(text) = v.as_str() {
                    headers.push((k.clone(), text.to_owned()));
                }
            }
        }
        let signature = part
            .get("signature_info")
            .and_then(|s| s.get("signature"))
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("夸克网盘缺少上传签名"))?;
        headers.push(("Authorization".into(), signature.to_owned()));
        let uploaded = cloud_http::request(
            "PUT",
            upload_url,
            &headers,
            Some(bytes),
            MAX_RESPONSE,
            false,
        )?;
        if !(200..300).contains(&uploaded.status) {
            return Err(SyncError::new(format!(
                "夸克网盘上传失败（HTTP {}）",
                uploaded.status
            )));
        }
        let etag = uploaded
            .header("etag")
            .ok_or_else(|| SyncError::new("夸克网盘上传未返回 ETag"))?
            .to_owned();
        let complete = self.authorized(
            "/open/v1/file/upload_finish",
            &json!({
                "task_id": task,
                "part_info_list": [{"part_number": 1, "etag": etag}],
            }),
        )?;
        if complete.get("finish").and_then(Value::as_bool) != Some(true) {
            return Err(SyncError::new("夸克网盘上传尚未完成"));
        }
        for attempt in 0..8 {
            if self.find(name)?.is_some() {
                return Ok(true);
            }
            if attempt < 7 {
                std::thread::sleep(Duration::from_millis(700));
            }
        }
        Err(SyncError::new("夸克网盘上传后未找到同步快照"))
    }

    fn updated_credentials(&self) -> Option<Credentials> {
        self.rotated.lock().unwrap().clone()
    }
}

fn quark_error(response: &cloud_http::HttpResponse) -> (i64, String) {
    let mut errno = -1i64;
    let mut info = String::new();
    let mut agent = String::new();
    if let Ok(value) = response.json() {
        errno = value.get("errno").and_then(Value::as_i64).unwrap_or(-1);
        info = value
            .get("error_info")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        agent = value
            .get("agent_msg")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
    }
    if errno == 11001 {
        return (errno, "夸克网盘登录已失效，请重新登录夸克后同步".into());
    }
    let message = if !agent.is_empty() {
        format!("夸克网盘接口请求失败：{agent}")
    } else if !info.is_empty() {
        format!("夸克网盘接口请求失败：{info}")
    } else {
        format!(
            "夸克网盘接口请求失败（HTTP {}），请重新登录",
            response.status
        )
    };
    (errno, message)
}

fn normalize_expires(value: i64) -> i64 {
    if value > 0 && value < 100_000_000_000 {
        value * 1000
    } else {
        value
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

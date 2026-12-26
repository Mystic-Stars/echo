//! 阿里云盘：Open API + refresh_token 刷新，文件通过 `createWithFolders` 覆盖写入。

use std::sync::Mutex;

use echo_core::config::Sync as SyncSettings;
use serde_json::{Value, json};

use super::{require_slot_name, rotated_credentials, sync_folder};
use crate::cloud_http::{self, MAX_RESPONSE};
use crate::error::{Result, SyncError};
use crate::store::Credentials;
use crate::webdav::{RemoteFile, RemoteStore, WriteCondition};

const API_BASE: &str = "https://api.alipan.com";
const REFERER_OLD: &str = "https://www.aliyundrive.com/";

struct Auth {
    access_token: String,
    drive_id: String,
}

pub struct AliStore {
    directory_name: String,
    credentials: Credentials,
    auth: Mutex<Option<Auth>>,
    rotated: Mutex<Option<Credentials>>,
    directory_id: Mutex<Option<String>>,
}

impl AliStore {
    pub fn new(settings: &SyncSettings, creds: &Credentials) -> Result<Self> {
        if creds.password.trim().is_empty() {
            return Err(SyncError::new(
                "请先填写阿里云盘 Token（网页登录后的完整 token JSON）",
            ));
        }
        Ok(AliStore {
            directory_name: sync_folder(settings),
            credentials: creds.clone(),
            auth: Mutex::new(None),
            rotated: Mutex::new(None),
            directory_id: Mutex::new(None),
        })
    }

    fn ensure_auth(&self) -> Result<Auth> {
        if let Some(auth) = self.auth.lock().unwrap().as_ref() {
            return Ok(Auth {
                access_token: auth.access_token.clone(),
                drive_id: auth.drive_id.clone(),
            });
        }
        let mut token: Value = serde_json::from_str(self.credentials.password.trim())
            .map_err(|_| SyncError::new("请先通过阿里云盘网页登录并粘贴 Token JSON"))?;
        if token
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(SyncError::new(
                "阿里云盘 Token 缺少 access_token，请重新登录",
            ));
        }
        if let Some(refresh) = token
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let body = serde_json::to_vec(&json!({
                "refresh_token": refresh,
                "grant_type": "refresh_token",
            }))
            .unwrap_or_default();
            let response = cloud_http::request(
                "POST",
                "https://auth.alipan.com/v2/account/token",
                &[("Content-Type".into(), "application/json".into())],
                Some(&body),
                MAX_RESPONSE,
                false,
            )?;
            if !(200..300).contains(&response.status) {
                return Err(SyncError::new("阿里云盘登录失效，请重新登录"));
            }
            let next = response.json()?;
            if next
                .get("access_token")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(SyncError::new("阿里云盘登录失效，请重新登录"));
            }
            token = next;
            let encoded = token.to_string();
            *self.rotated.lock().unwrap() = Some(rotated_credentials(&self.credentials, encoded));
        }
        let access_token = token
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let headers = Self::headers(&access_token);
        let response = cloud_http::request(
            "POST",
            &format!("{API_BASE}/v2/user/get"),
            &headers,
            Some(b"{}"),
            MAX_RESPONSE,
            false,
        )?;
        let data = Self::business_json(response)?;
        let drive_id = data
            .get("default_drive_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| SyncError::new("阿里云盘账号没有可用网盘"))?
            .to_owned();
        let auth = Auth {
            access_token,
            drive_id,
        };
        *self.auth.lock().unwrap() = Some(Auth {
            access_token: auth.access_token.clone(),
            drive_id: auth.drive_id.clone(),
        });
        Ok(auth)
    }

    fn headers(access_token: &str) -> Vec<(String, String)> {
        vec![
            ("Authorization".into(), format!("Bearer {access_token}")),
            ("Origin".into(), "https://www.alipan.com".into()),
            ("Referer".into(), "https://www.alipan.com/".into()),
            ("Content-Type".into(), "application/json".into()),
        ]
    }

    fn business_json(response: cloud_http::HttpResponse) -> Result<Value> {
        if !(200..300).contains(&response.status) {
            // 有些业务错误也放在 4xx 的 JSON 里；能解析出 code 时给出明确提示。
            if let Ok(value) = response.json()
                && value
                    .get("code")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
            {
                return Err(SyncError::new("阿里云盘接口拒绝请求，请重新登录"));
            }
            return Err(SyncError::new(format!(
                "阿里云盘请求失败（HTTP {}）",
                response.status
            )));
        }
        let value = response.json()?;
        if value
            .get("code")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return Err(SyncError::new("阿里云盘接口拒绝请求，请重新登录"));
        }
        Ok(value)
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let auth = self.ensure_auth()?;
        let bytes = serde_json::to_vec(body).unwrap_or_default();
        let response = cloud_http::request(
            "POST",
            &format!("{API_BASE}{path}"),
            &Self::headers(&auth.access_token),
            Some(&bytes),
            MAX_RESPONSE,
            false,
        )?;
        Self::business_json(response)
    }

    fn entries(&self, parent: &str) -> Result<Vec<Value>> {
        let auth = self.ensure_auth()?;
        let mut out = Vec::new();
        let mut marker = String::new();
        for _ in 0..50 {
            let mut body = json!({
                "drive_id": auth.drive_id,
                "parent_file_id": parent,
                "limit": 200,
                "order_by": "name",
                "order_direction": "ASC",
            });
            if !marker.is_empty() {
                body["marker"] = Value::from(marker.clone());
            }
            let data = self.post("/v2/file/list", &body)?;
            if let Some(items) = data.get("items").and_then(Value::as_array) {
                out.extend(items.iter().cloned());
            }
            let next = data
                .get("next_marker")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if next.is_empty() {
                return Ok(out);
            }
            marker = next;
        }
        Err(SyncError::new("阿里云盘目录项目过多，请选择专用同步目录"))
    }

    fn ensure_folder(&self, create: bool) -> Result<Option<String>> {
        if let Some(id) = self.directory_id.lock().unwrap().clone() {
            return Ok(Some(id));
        }
        let auth = self.ensure_auth()?;
        let root_entries = self.entries("root")?;
        let matches: Vec<&Value> = root_entries
            .iter()
            .filter(|e| e.get("name").and_then(Value::as_str) == Some(self.directory_name.as_str()))
            .collect();
        let id = match matches.len() {
            0 => {
                if !create {
                    return Ok(None);
                }
                let created = self.post(
                    "/adrive/v2/file/createWithFolders",
                    &json!({
                        "drive_id": auth.drive_id,
                        "parent_file_id": "root",
                        "name": self.directory_name,
                        "type": "folder",
                        "check_name_mode": "refuse",
                    }),
                )?;
                created
                    .get("file_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| SyncError::new("阿里云盘创建同步目录失败"))?
                    .to_owned()
            }
            1 => {
                if matches[0].get("type").and_then(Value::as_str) != Some("folder") {
                    return Err(SyncError::new("阿里云盘存在同名文件，不是文件夹"));
                }
                matches[0]
                    .get("file_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| SyncError::new("阿里云盘同步目录信息无效"))?
                    .to_owned()
            }
            _ => return Err(SyncError::new("阿里云盘存在重名同步目录")),
        };
        *self.directory_id.lock().unwrap() = Some(id.clone());
        Ok(Some(id))
    }

    fn find(&self, name: &str) -> Result<Option<String>> {
        let Some(dir) = self.ensure_folder(false)? else {
            return Ok(None);
        };
        let matches: Vec<Value> = self
            .entries(&dir)?
            .into_iter()
            .filter(|e| e.get("name").and_then(Value::as_str) == Some(name))
            .collect();
        match matches.len() {
            0 => Ok(None),
            1 => matches[0]
                .get("file_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| SyncError::new("阿里云盘文件信息无效"))
                .map(Some),
            _ => Err(SyncError::new("阿里云盘存在重名快照，已暂停同步")),
        }
    }
}

impl RemoteStore for AliStore {
    fn prepare(&self) -> Result<()> {
        self.ensure_folder(true).map(|_| ())
    }

    fn list(&self) -> Result<Vec<String>> {
        let Some(dir) = self.ensure_folder(false)? else {
            return Ok(Vec::new());
        };
        Ok(self
            .entries(&dir)?
            .into_iter()
            .filter_map(|e| e.get("name").and_then(Value::as_str).map(str::to_owned))
            .filter(|name| crate::document::is_slot_name(name))
            .collect())
    }

    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
        require_slot_name(name)?;
        let Some(file_id) = self.find(name)? else {
            return Ok(RemoteFile::default());
        };
        let auth = self.ensure_auth()?;
        let data = self.post(
            "/v2/file/get_download_url",
            &json!({"drive_id": auth.drive_id, "file_id": file_id, "expire_sec": 600}),
        )?;
        let url = data
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("https://"))
            .ok_or_else(|| SyncError::new("阿里云盘未返回有效下载地址"))?;
        // OSS V4 签名绑定旧版 Referer。
        let headers = vec![("Referer".into(), REFERER_OLD.into())];
        let response = cloud_http::request("GET", url, &headers, None, limit, true)?;
        if response.status != 200 {
            return Err(SyncError::new(format!(
                "阿里云盘快照下载失败（HTTP {}）",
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
        if let Some(_existing) = self.find(name)? {
            // createWithFolders 的 overwrite 会覆盖同名文件，不需要先删。
        }
        let Some(dir) = self.ensure_folder(true)? else {
            return Err(SyncError::new("阿里云盘同步目录不可用"));
        };
        let auth = self.ensure_auth()?;
        let created = self.post(
            "/adrive/v2/file/createWithFolders",
            &json!({
                "drive_id": auth.drive_id,
                "parent_file_id": dir,
                "name": name,
                "type": "file",
                "size": bytes.len(),
                "check_name_mode": "overwrite",
                "content_hash_name": "none",
                "proof_version": "v1",
                "part_info_list": [{"part_number": 1}],
            }),
        )?;
        if created.get("rapid_upload").and_then(Value::as_bool) == Some(true) {
            return Ok(true);
        }
        let file_id = created
            .get("file_id")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("阿里云盘上传未返回文件 ID"))?;
        let upload_id = created
            .get("upload_id")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("阿里云盘上传未返回上传 ID"))?;
        let parts = created
            .get("part_info_list")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 1)
            .ok_or_else(|| SyncError::new("阿里云盘返回了不支持的上传分片"))?;
        let upload_url = parts[0]
            .get("upload_url")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("阿里云盘未返回上传地址"))?;
        let put = cloud_http::request("PUT", upload_url, &[], Some(bytes), MAX_RESPONSE, false)?;
        if !(200..300).contains(&put.status) {
            return Err(SyncError::new(format!(
                "阿里云盘快照上传失败（HTTP {}）",
                put.status
            )));
        }
        self.post(
            "/v2/file/complete",
            &json!({"drive_id": auth.drive_id, "file_id": file_id, "upload_id": upload_id}),
        )?;
        Ok(true)
    }

    fn updated_credentials(&self) -> Option<Credentials> {
        self.rotated.lock().unwrap().clone()
    }
}

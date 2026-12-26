//! 中国移动云盘：个人云路由 + 自定义签名 + SHA-256 校验上传。

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use echo_core::config::Sync as SyncSettings;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::format_description;

use super::{base64_decode, base64_encode, bytes, md5_hex, require_slot_name, sync_folder};
use crate::cloud_http::{self, MAX_RESPONSE};
use crate::error::{Result, SyncError};
use crate::json::new_id;
use crate::store::Credentials;
use crate::webdav::{RemoteFile, RemoteStore, WriteCondition};

struct FolderEntry {
    name: String,
    id: String,
    folder: bool,
}

pub struct MobileStore {
    authorization: String,
    directory_name: String,
    personal: Mutex<Option<String>>,
    directory: Mutex<Option<String>>,
}

impl MobileStore {
    pub fn new(settings: &SyncSettings, creds: &Credentials) -> Result<Self> {
        let raw = creds.password.trim();
        let auth = if let Ok(value) = serde_json::from_str::<Value>(raw) {
            value
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned()
        } else {
            raw.to_owned()
        };
        if !auth.starts_with("Basic ") {
            return Err(SyncError::new(
                "请填写移动云盘登录凭据（网页登录后的 Authorization Basic 值）",
            ));
        }
        Ok(MobileStore {
            authorization: auth,
            directory_name: sync_folder(settings),
            personal: Mutex::new(None),
            directory: Mutex::new(None),
        })
    }

    fn account_name(&self) -> Result<String> {
        let encoded = self.authorization.trim_start_matches("Basic ").trim();
        let decoded = base64_decode(encoded)?;
        let text = String::from_utf8_lossy(&decoded).into_owned();
        let fields = text.splitn(3, ':').collect::<Vec<_>>();
        if fields.len() != 3 || fields[1].is_empty() {
            return Err(SyncError::new("移动云盘凭据格式无效，请重新获取授权"));
        }
        Ok(fields[1].to_owned())
    }

    fn signature(body: &str, time: &str, random: &str) -> String {
        let encoded = cloud_http::percent_encode(body, b"!'()*-._~");
        let mut chars: Vec<char> = encoded.chars().collect();
        chars.sort_unstable();
        let sorted: String = chars.into_iter().collect();
        let base = base64_encode(&bytes(&sorted));
        let time_random = format!("{time}:{random}");
        let inner = format!(
            "{}{}",
            md5_hex(&bytes(&base)),
            md5_hex(&bytes(&time_random))
        );
        md5_hex(&bytes(&inner)).to_uppercase()
    }

    fn call(&self, url: &str, body: &Value, is_personal: bool) -> Result<Value> {
        if !cloud_http::host_matches(url, &["139.com", "10086.cn"]) {
            return Err(SyncError::new("移动云盘接口地址不受信任"));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let offset =
            time::UtcOffset::from_hms(8, 0, 0).map_err(|_| SyncError::new("时间格式错误"))?;
        let dt = OffsetDateTime::from_unix_timestamp(now)
            .map_err(|_| SyncError::new("时间格式错误"))?
            .to_offset(offset);
        let format = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
        let time = dt
            .format(&format)
            .map_err(|_| SyncError::new("时间格式错误"))?;
        let random = new_id()[..16].to_owned();
        let body_text = serde_json::to_string(body).unwrap_or_default();
        let sign = Self::signature(&body_text, &time, &random);
        let mut headers: Vec<(String, String)> = vec![
            (
                "Content-Type".into(),
                "application/json;charset=UTF-8".into(),
            ),
            ("Accept".into(), "application/json, text/plain, */*".into()),
            ("Authorization".into(), self.authorization.clone()),
            ("Cms-Device".into(), "default".into()),
            ("Mcloud-Channel".into(), "1000101".into()),
            ("Mcloud-Client".into(), "10701".into()),
            ("Mcloud-Sign".into(), format!("{time},{random},{sign}")),
            ("Mcloud-Version".into(), "7.14.0".into()),
            ("Origin".into(), "https://yun.139.com".into()),
            ("Referer".into(), "https://yun.139.com/w/".into()),
            (
                "x-DeviceInfo".into(),
                "||9|7.14.0|chrome|120.0.0.0|||windows 10||zh-CN|||".into(),
            ),
            ("x-huawei-channelSrc".into(), "10000034".into()),
            ("x-inner-ntwk".into(), "2".into()),
            ("x-m4c-caller".into(), "PC".into()),
            ("x-m4c-src".into(), "10002".into()),
            ("x-SvcType".into(), "1".into()),
            ("Inner-Hcy-Router-Https".into(), "1".into()),
        ];
        if is_personal {
            headers.extend([
                ("Caller".into(), "web".into()),
                ("Mcloud-Route".into(), "001".into()),
                ("X-Yun-Api-Version".into(), "v1".into()),
                ("X-Yun-App-Channel".into(), "10000034".into()),
                ("X-Yun-Channel-Source".into(), "10000034".into()),
                (
                    "X-Yun-Client-Info".into(),
                    "||9|7.14.0|chrome|120.0.0.0|||windows 10||zh-CN|||dW5kZWZpbmVk||".into(),
                ),
                ("X-Yun-Module-Type".into(), "100".into()),
                ("X-Yun-Svc-Type".into(), "1".into()),
            ]);
        }
        let response = cloud_http::request(
            "POST",
            url,
            &headers,
            Some(&bytes(&body_text)),
            MAX_RESPONSE,
            false,
        )?;
        if response.status != 200 {
            return Err(SyncError::new(format!(
                "移动云盘请求失败（HTTP {}）",
                response.status
            )));
        }
        let result = response.json()?;
        if result.get("success").and_then(Value::as_bool) != Some(true) {
            let message = result
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_lowercase();
            let category = if message.contains("rename") {
                "rename_parameter"
            } else if message.contains("参数") {
                "parameter"
            } else if message.contains("权限") {
                "permission"
            } else if message.contains("签名") {
                "signature"
            } else if message.contains("会员") {
                "membership"
            } else {
                "other"
            };
            return Err(SyncError::new(format!(
                "移动云盘服务返回错误（{category}），请重新登录"
            )));
        }
        Ok(result.get("data").cloned().unwrap_or_else(|| json!({})))
    }

    fn ensure_route(&self) -> Result<String> {
        if let Some(base) = self.personal.lock().unwrap().clone() {
            return Ok(base);
        }
        let account = self.account_name()?;
        let result = self.call(
            "https://user-njs.yun.139.com/user/route/qryRoutePolicy",
            &json!({
                "userInfo": {"userType": 1, "accountType": 1, "accountName": account},
                "modAddrType": 1,
            }),
            false,
        )?;
        let mut personal = None;
        if let Some(policies) = result.get("routePolicyList").and_then(Value::as_array) {
            for policy in policies {
                if policy.get("modName").and_then(Value::as_str) == Some("personal")
                    && let Some(url) = policy.get("httpsUrl").and_then(Value::as_str)
                {
                    personal = Some(url.trim_end_matches('/').to_owned());
                }
            }
        }
        let base = personal.ok_or_else(|| SyncError::new("移动云盘个人云路由不可用"))?;
        if base.is_empty() || !cloud_http::host_matches(&base, &["139.com", "10086.cn"]) {
            return Err(SyncError::new("移动云盘个人云路由不可用"));
        }
        *self.personal.lock().unwrap() = Some(base.clone());
        Ok(base)
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let base = self.ensure_route()?;
        self.call(&format!("{base}{path}"), body, true)
    }

    fn list_folder(&self, folder: &str) -> Result<Vec<FolderEntry>> {
        let mut all = Vec::new();
        let mut cursor = String::new();
        let mut seen = HashSet::new();
        for _ in 0..100 {
            let data = self.post(
                "/file/list",
                &json!({
                    "parentFileId": folder,
                    "pageInfo": {"pageCursor": cursor, "pageSize": 100},
                    "orderBy": "updated_at",
                    "orderDirection": "DESC",
                }),
            )?;
            if let Some(items) = data.get("items").and_then(Value::as_array) {
                for item in items {
                    let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                    let id = item
                        .get("fileId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if name.is_empty() || id.is_empty() {
                        continue;
                    }
                    all.push(FolderEntry {
                        name: name.to_owned(),
                        id: id.to_owned(),
                        folder: item.get("type").and_then(Value::as_str) == Some("folder"),
                    });
                }
            }
            let next = data
                .get("nextPageCursor")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if next.is_empty() {
                return Ok(all);
            }
            if !seen.insert(next.to_owned()) {
                return Err(SyncError::new("移动云盘分页游标无效"));
            }
            cursor = next.to_owned();
        }
        Err(SyncError::new("移动云盘目录项目过多，请选择专用目录"))
    }

    fn ensure_folder(&self, create: bool) -> Result<Option<String>> {
        if let Some(id) = self.directory.lock().unwrap().clone() {
            return Ok(Some(id));
        }
        let roots = self.list_folder("/")?;
        let matches: Vec<&FolderEntry> = roots
            .iter()
            .filter(|e| e.name == self.directory_name)
            .collect();
        let id = match matches.len() {
            0 => {
                if !create {
                    return Ok(None);
                }
                let created = self.post(
                    "/file/create",
                    &json!({
                        "parentFileId": "/",
                        "name": self.directory_name,
                        "description": "",
                        "type": "folder",
                        "fileRenameMode": "refuse",
                    }),
                )?;
                created
                    .get("fileId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| SyncError::new("移动云盘创建同步目录失败"))?
                    .to_owned()
            }
            1 => {
                if !matches[0].folder {
                    return Err(SyncError::new("移动云盘同步路径不是文件夹"));
                }
                matches[0].id.clone()
            }
            _ => return Err(SyncError::new("移动云盘存在重名同步目录")),
        };
        *self.directory.lock().unwrap() = Some(id.clone());
        Ok(Some(id))
    }

    fn find(&self, name: &str) -> Result<Option<FolderEntry>> {
        let Some(dir) = self.ensure_folder(false)? else {
            return Ok(None);
        };
        Ok(self
            .list_folder(&dir)?
            .into_iter()
            .find(|e| e.name == name && !e.folder))
    }
}

impl RemoteStore for MobileStore {
    fn prepare(&self) -> Result<()> {
        self.ensure_folder(true).map(|_| ())
    }

    fn list(&self) -> Result<Vec<String>> {
        let Some(dir) = self.ensure_folder(false)? else {
            return Ok(Vec::new());
        };
        Ok(self
            .list_folder(&dir)?
            .into_iter()
            .filter(|e| !e.folder && crate::document::is_slot_name(&e.name))
            .map(|e| e.name)
            .collect())
    }

    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
        require_slot_name(name)?;
        let Some(entry) = self.find(name)? else {
            return Ok(RemoteFile::default());
        };
        let data = self.post("/file/getDownloadUrl", &json!({"fileId": entry.id}))?;
        let cdn_switch = data.get("cdnSwitch").and_then(Value::as_bool) == Some(true);
        let cdn = data
            .get("cdnUrl")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let url = if cdn_switch && !cdn.is_empty() {
            cdn
        } else {
            data.get("url").and_then(Value::as_str).unwrap_or_default()
        };
        let url = url
            .strip_prefix("http://")
            .map(|rest| format!("https://{rest}"))
            .unwrap_or_else(|| url.to_owned());
        let headers = vec![("Referer".into(), "https://yun.139.com/".into())];
        let response = cloud_http::request("GET", &url, &headers, None, limit, true)?;
        if response.status != 200 {
            return Err(SyncError::new(format!(
                "移动云盘快照下载失败（HTTP {}）",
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
            return Err(SyncError::new("移动云盘同步目录尚未就绪"));
        };
        let prior = self.find(name)?;
        let hash = crate::json::sha256_hex(bytes);
        let mut body = json!({
            "contentHash": hash,
            "contentHashAlgorithm": "SHA256",
            "contentType": "application/octet-stream",
            "parallelUpload": false,
            "partInfos": [{"partNumber": 1, "partSize": bytes.len(), "parallelHashCtx": {"partOffset": 0}}],
            "size": bytes.len(),
            "parentFileId": dir,
            "name": name,
            "type": "file",
            "fileRenameMode": "refuse",
        });
        if let Some(prior) = &prior {
            body["fileId"] = Value::from(prior.id.clone());
        }
        let data = self.post("/file/create", &body)?;
        let id = data
            .get("fileId")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("移动云盘上传未返回文件 ID"))?;
        let exist = data.get("exist").and_then(Value::as_bool) == Some(true);
        if let Some(parts) = data.get("partInfos").and_then(Value::as_array)
            && !exist
        {
            if parts.len() != 1 {
                return Err(SyncError::new("移动云盘返回了不支持的上传分片"));
            }
            let url = parts[0]
                .get("uploadUrl")
                .and_then(Value::as_str)
                .ok_or_else(|| SyncError::new("移动云盘未返回上传地址"))?;
            let headers = vec![
                ("Content-Type".into(), "application/octet-stream".into()),
                ("Origin".into(), "https://yun.139.com".into()),
                ("Referer".into(), "https://yun.139.com/".into()),
            ];
            let put = cloud_http::request("PUT", url, &headers, Some(bytes), MAX_RESPONSE, false)?;
            if !(200..300).contains(&put.status) {
                return Err(SyncError::new(format!(
                    "移动云盘数据上传失败（HTTP {}）",
                    put.status
                )));
            }
            let upload_id = data
                .get("uploadId")
                .and_then(Value::as_str)
                .ok_or_else(|| SyncError::new("移动云盘上传未返回上传 ID"))?;
            self.post(
                "/file/complete",
                &json!({
                    "contentHash": hash,
                    "contentHashAlgorithm": "SHA256",
                    "fileId": id,
                    "uploadId": upload_id,
                }),
            )?;
        }
        if let Some(server_name) = data.get("fileName").and_then(Value::as_str)
            && server_name != name
        {
            return Err(SyncError::new("移动云盘重命名了固定快照，已停止同步"));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_matches_reference_vector() {
        assert_eq!(
            MobileStore::signature("{\"a\":1}", "2026-01-01 00:00:00", "0123456789abcdef"),
            "5BF3E6A3824A319C9832D5CC74134DFD"
        );
    }
}

//! 天翼云盘：云端 API 签名 + 上传通道 AES/HMAC/RSA 加密 + 多分片覆盖提交。

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use echo_core::config::Sync as SyncSettings;
use serde_json::{Value, json};

use super::{
    aes128_ecb_encrypt, base64_decode, base64_encode, bytes, hex_lower, hmac_sha1, md5_bytes,
    md5_hex, require_slot_name, rsa_pkcs1_encrypt, sync_folder,
};
use crate::cloud_http::{self, MAX_RESPONSE};
use crate::error::{Result, SyncError};
use crate::json::new_id;
use crate::store::Credentials;
use crate::webdav::{RemoteFile, RemoteStore, WriteCondition};

const API_BASE: &str = "https://api.cloud.189.cn/";
const CHUNK: usize = 10 * 1024 * 1024;

struct FolderEntry {
    name: String,
    id: String,
    folder: bool,
}

pub struct TianyiStore {
    access_token: String,
    directory_name: String,
    directory: Mutex<Option<String>>,
    rsa: Mutex<Option<Value>>,
}

impl TianyiStore {
    pub fn new(settings: &SyncSettings, creds: &Credentials) -> Result<Self> {
        let raw = creds.password.trim();
        let token = if let Ok(value) = serde_json::from_str::<Value>(raw) {
            value
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        } else {
            raw.to_owned()
        };
        if token.is_empty() {
            return Err(SyncError::new(
                "请填写天翼云盘凭据 JSON（包含 access_token）",
            ));
        }
        Ok(TianyiStore {
            access_token: token,
            directory_name: sync_folder(settings),
            directory: Mutex::new(None),
            rsa: Mutex::new(None),
        })
    }

    fn join(params: &[(&str, &str)], encode: bool) -> String {
        let mut out = String::new();
        for (i, (k, v)) in params.iter().enumerate() {
            if i > 0 {
                out.push('&');
            }
            if encode {
                out.push_str(&cloud_http::percent_encode(k, b"-._~"));
                out.push('=');
                out.push_str(&cloud_http::percent_encode(v, b"-._~"));
            } else {
                out.push_str(k);
                out.push('=');
                out.push_str(v);
            }
        }
        out
    }

    fn api(&self, path: &str, method: &str, params: &[(&str, &str)]) -> Result<Value> {
        let time = now_millis().to_string();
        let mut sorted: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in params {
            sorted.insert((*k).to_owned(), (*v).to_owned());
        }
        sorted.insert("AccessToken".into(), self.access_token.clone());
        sorted.insert("Timestamp".into(), time.clone());
        let mut signed = String::new();
        for (i, (k, v)) in sorted.iter().enumerate() {
            if i > 0 {
                signed.push('&');
            }
            signed.push_str(k);
            signed.push('=');
            signed.push_str(v);
        }
        let signature = md5_hex(&bytes(&signed));
        let headers = vec![
            ("Accept".into(), "application/json;charset=UTF-8".into()),
            (
                "Content-Type".into(),
                "application/x-www-form-urlencoded;charset=UTF-8".into(),
            ),
            ("AccessToken".into(), self.access_token.clone()),
            ("Timestamp".into(), time.clone()),
            ("Signature".into(), signature),
            ("Sign-Type".into(), "1".into()),
            ("X-Request-ID".into(), new_id()),
            ("Referer".into(), "https://h5.cloud.189.cn/".into()),
        ];
        let mut url = format!("{API_BASE}{path}");
        let body = if method == "POST" {
            Some(Self::join(params, true).into_bytes())
        } else {
            if !params.is_empty() {
                url.push('?');
                url.push_str(&Self::join(params, true));
            }
            None
        };
        let response =
            cloud_http::request(method, &url, &headers, body.as_deref(), MAX_RESPONSE, false)?;
        if response.status != 200 {
            return Err(SyncError::new(format!(
                "天翼云盘请求失败（HTTP {}）",
                response.status
            )));
        }
        let result = response.json()?;
        let code = result
            .get("res_code")
            .and_then(Value::as_str)
            .unwrap_or("0");
        let error_code = result
            .get("errorCode")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if code != "0" || !error_code.is_empty() {
            return Err(SyncError::new("天翼云盘服务返回错误，请重新登录"));
        }
        Ok(result)
    }

    fn list_folder(&self, folder: &str) -> Result<Vec<FolderEntry>> {
        let mut all = Vec::new();
        for page in 1..=100 {
            let page_text = page.to_string();
            let result = self.api(
                "open/file/listFiles.action",
                "GET",
                &[
                    ("folderId", folder),
                    ("pageNum", &page_text),
                    ("pageSize", "100"),
                    ("mediaType", "0"),
                    ("iconOption", "5"),
                    ("orderBy", "lastOpTime"),
                    ("descending", "true"),
                ],
            )?;
            let data = result.get("fileListAO").unwrap_or(&result);
            let mut count = 0usize;
            for (kind, is_folder) in [("folderList", true), ("fileList", false)] {
                if let Some(items) = data.get(kind).and_then(Value::as_array) {
                    count += items.len();
                    for item in items {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .or_else(|| item.get("fileId").and_then(Value::as_str))
                            .or_else(|| item.get("folderId").and_then(Value::as_str))
                            .unwrap_or_default();
                        if name.is_empty() || id.is_empty() {
                            continue;
                        }
                        all.push(FolderEntry {
                            name: name.to_owned(),
                            id: id.to_owned(),
                            folder: is_folder,
                        });
                    }
                }
            }
            if count < 100 {
                return Ok(all);
            }
        }
        Err(SyncError::new("天翼云盘目录项目过多，请选择专用目录"))
    }

    fn ensure_folder(&self, create: bool) -> Result<Option<String>> {
        if let Some(id) = self.directory.lock().unwrap().clone() {
            return Ok(Some(id));
        }
        let roots = self.list_folder("-11")?;
        let matches: Vec<&FolderEntry> = roots
            .iter()
            .filter(|e| e.name == self.directory_name)
            .collect();
        let id = match matches.len() {
            0 => {
                if !create {
                    return Ok(None);
                }
                let created = self.api(
                    "open/file/createFolder.action",
                    "POST",
                    &[
                        ("parentFolderId", "-11"),
                        ("folderName", &self.directory_name),
                    ],
                )?;
                created
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| created.get("folderId").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| SyncError::new("天翼云盘创建同步目录失败"))?
                    .to_owned()
            }
            1 => {
                if !matches[0].folder {
                    return Err(SyncError::new("天翼云盘同步路径不是文件夹"));
                }
                matches[0].id.clone()
            }
            _ => return Err(SyncError::new("天翼云盘存在重名同步目录")),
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

    fn upload(&self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        let rsa = {
            let existing = self.rsa.lock().unwrap().clone();
            match existing {
                Some(v) => v,
                None => {
                    let v = self.api("open/security/generateRsaKey.action", "GET", &[])?;
                    *self.rsa.lock().unwrap() = Some(v.clone());
                    v
                }
            }
        };
        let plain = Self::join(params, false);
        let secret = md5_hex(&bytes(&plain));
        let secret_bytes = bytes(&secret);
        if secret_bytes.len() < 16 {
            return Err(SyncError::new("天翼上传密钥无效"));
        }
        let mut key = [0u8; 16];
        key.copy_from_slice(&secret_bytes[..16]);
        let plain_bytes = bytes(&plain);
        let encrypted = hex_lower(&aes128_ecb_encrypt(&key, &plain_bytes));
        let uri = format!("/person/{path}");
        let time = now_millis().to_string();
        let sign_data = format!(
            "token={}&Operate=GET&RequestURI={uri}&Date={time}&params={encrypted}",
            self.access_token
        );
        let signature = hex_lower(&hmac_sha1(&bytes(&secret), &bytes(&sign_data)));
        let pub_key = rsa
            .get("pubKey")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("天翼云盘未返回上传公钥"))?;
        let pk_id = rsa
            .get("pkId")
            .and_then(Value::as_str)
            .ok_or_else(|| SyncError::new("天翼云盘未返回公钥标识"))?;
        let encryption_text = base64_encode(&rsa_pkcs1_encrypt(pub_key, &bytes(&secret))?);
        let headers = vec![
            ("Accept".into(), "application/json;charset=UTF-8".into()),
            ("token".into(), self.access_token.clone()),
            ("Signature".into(), signature),
            ("EncryptionText".into(), encryption_text),
            ("X-Request-Date".into(), time),
            ("X-Request-ID".into(), new_id()),
            ("PkId".into(), pk_id.to_owned()),
            ("SignType".into(), "1".into()),
            ("Secret".into(), secret),
        ];
        let url = format!("https://upload.cloud.189.cn{uri}?params={encrypted}");
        let response = cloud_http::request("GET", &url, &headers, None, MAX_RESPONSE, false)?;
        if response.status != 200 {
            return Err(SyncError::new(format!(
                "天翼云盘上传通道失败（HTTP {}）",
                response.status
            )));
        }
        let result = response.json()?;
        if result.get("code").and_then(Value::as_str) != Some("SUCCESS") {
            return Err(SyncError::new("天翼云盘上传通道返回错误"));
        }
        Ok(result)
    }
}

impl RemoteStore for TianyiStore {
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
        let data = self.api(
            "open/file/getFileDownloadUrl.action",
            "GET",
            &[("fileId", &entry.id)],
        )?;
        let url = data
            .get("fileDownloadUrl")
            .and_then(Value::as_str)
            .or_else(|| data.get("downloadUrl").and_then(Value::as_str))
            .unwrap_or_default();
        let url = url
            .strip_prefix("http://")
            .map(|rest| format!("https://{rest}"))
            .unwrap_or_else(|| url.to_owned());
        let headers = vec![("Referer".into(), "https://h5.cloud.189.cn/".into())];
        let response = cloud_http::request("GET", &url, &headers, None, limit, true)?;
        if response.status != 200 {
            return Err(SyncError::new(format!(
                "天翼云盘快照下载失败（HTTP {}）",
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
            return Err(SyncError::new("天翼云盘同步目录尚未就绪"));
        };
        let hash = md5_hex(bytes);
        let mut part_hashes: Vec<Vec<u8>> = Vec::new();
        let mut part_hex: Vec<String> = Vec::new();
        for chunk in bytes.chunks(CHUNK).filter(|c| !c.is_empty()) {
            let digest = md5_bytes(chunk);
            part_hex.push(hex_lower(&digest).to_uppercase());
            part_hashes.push(digest);
        }
        if part_hashes.is_empty() {
            let digest = md5_bytes(bytes);
            part_hex.push(hex_lower(&digest).to_uppercase());
            part_hashes.push(digest);
        }
        let slice = if part_hex.len() <= 1 {
            hash.clone()
        } else {
            let joined = part_hex.join(
                "
",
            );
            md5_hex(&super::bytes(&joined))
        };
        let size_text = bytes.len().to_string();
        let chunk_text = CHUNK.to_string();
        let init = self.upload(
            "initMultiUpload",
            &[
                ("fileName", name),
                ("fileSize", &size_text),
                ("sliceSize", &chunk_text),
                ("parentFolderId", &dir),
                ("fileMd5", &hash),
                ("sliceMd5", &slice),
            ],
        )?;
        let data = init.get("data").cloned().unwrap_or_else(|| json!({}));
        let upload_id = data
            .get("uploadFileId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| SyncError::new("天翼云盘上传未返回文件 ID"))?;
        let exists = data
            .get("fileDataExists")
            .is_some_and(|v| v.as_bool() == Some(true) || v.as_i64() == Some(1));
        if !exists {
            for (i, part_hash) in part_hashes.iter().enumerate() {
                let part_info = format!("{}-{}", i + 1, base64_encode(part_hash));
                let urls = self.upload(
                    "getMultiUploadUrls",
                    &[("uploadFileId", upload_id), ("partInfo", &part_info)],
                )?;
                let key = format!("partNumber_{}", i + 1);
                let part = urls
                    .get("uploadUrls")
                    .and_then(|u| u.get(&key))
                    .ok_or_else(|| SyncError::new("天翼云盘未返回分片上传地址"))?;
                let request_url = part
                    .get("requestURL")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let request_url = request_url
                    .strip_prefix("http://")
                    .map(|rest| format!("https://{rest}"))
                    .unwrap_or_else(|| request_url.to_owned());
                let header_text = part
                    .get("requestHeader")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let decoded = percent_decode(header_text);
                let mut headers = Vec::new();
                for pair in decoded.split('&').filter(|s| !s.is_empty()) {
                    if let Some((k, v)) = pair.split_once('=') {
                        headers.push((k.to_owned(), v.to_owned()));
                    }
                }
                let start = i * CHUNK;
                let end = (start + CHUNK).min(bytes.len());
                let put = cloud_http::request(
                    "PUT",
                    &request_url,
                    &headers,
                    Some(&bytes[start..end]),
                    MAX_RESPONSE,
                    false,
                )?;
                if !(200..300).contains(&put.status) {
                    return Err(SyncError::new(format!(
                        "天翼云盘分片上传失败（HTTP {}）",
                        put.status
                    )));
                }
            }
        }
        self.upload(
            "commitMultiUploadFile",
            &[
                ("uploadFileId", upload_id),
                ("lazyCheck", "0"),
                ("fileMd5", &hash),
                ("sliceMd5", &slice),
                ("opertype", "3"),
            ],
        )?;
        Ok(true)
    }
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// base64_decode 供未来调试 / 解析使用。
#[allow(dead_code)]
fn _keep_import(s: &str) -> Result<Vec<u8>> {
    base64_decode(s)
}

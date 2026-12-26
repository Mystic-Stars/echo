//! SMB：使用 Windows 原生 SMB 客户端（WNetAddConnection2W + UNC 路径），强制依赖系统 SMB2/3 与签名策略。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use echo_core::config::Sync as SyncSettings;
use windows_sys::Win32::NetworkManagement::WNet::{
    CONNECT_TEMPORARY, NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection2W,
};

use crate::error::{Result, SyncError};
use crate::store::Credentials;
use crate::webdav::{RemoteFile, RemoteStore, WriteCondition};

pub struct SmbStore {
    host: String,
    share: String,
    root: String,
    username: String,
    password: String,
    domain: String,
    connected: Mutex<bool>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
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

fn parse_endpoint(endpoint: &str) -> Result<(String, String, String)> {
    let trimmed = endpoint.trim();
    let rest = trimmed
        .strip_prefix("smb://")
        .or_else(|| trimmed.strip_prefix("SMB://"))
        .ok_or_else(|| SyncError::new("请输入 SMB 地址，例如 smb://NAS/共享名/Echo/"))?;
    if rest.contains('?') || rest.contains('#') {
        return Err(SyncError::new("SMB 地址不要包含查询参数或片段"));
    }
    let mut parts = rest.splitn(3, '/');
    let authority = parts.next().unwrap_or_default();
    let share = parts.next().unwrap_or_default();
    let root = parts.next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(SyncError::new("SMB 地址不要包含账号信息，账号请分别填写"));
    }
    let host = authority
        .strip_suffix(':') // 拒绝空端口
        .unwrap_or(authority)
        .rsplit_once(':')
        .map(|(h, p)| {
            if p.parse::<u16>().is_ok() {
                h
            } else {
                authority
            }
        })
        .unwrap_or(authority)
        .to_owned();
    if host.is_empty() || share.is_empty() {
        return Err(SyncError::new("SMB 地址需要包含共享名"));
    }
    let root = percent_decode(root.trim_matches('/'));
    if root.is_empty() {
        return Err(SyncError::new(
            "请在 SMB 地址中选择共享下的同步目录，例如 smb://NAS/共享/Echo/",
        ));
    }
    if root.contains("..") || root.contains(['\r', '\n']) || root.contains(':') {
        return Err(SyncError::new("SMB 同步目录无效"));
    }
    let root = root.replace('/', "\\");
    Ok((host, share.to_owned(), root))
}

impl SmbStore {
    pub fn new(settings: &SyncSettings, creds: &Credentials) -> Result<Self> {
        let (host, share, root) = parse_endpoint(&settings.endpoint)?;
        Ok(SmbStore {
            host,
            share,
            root,
            username: creds.username.clone(),
            password: creds.password.clone(),
            domain: settings.domain.trim().to_owned(),
            connected: Mutex::new(false),
        })
    }

    fn root_path(&self) -> PathBuf {
        PathBuf::from(format!(r"\\{}\{}\{}", self.host, self.share, self.root))
    }

    fn file_path(&self, name: &str) -> PathBuf {
        self.root_path().join(name)
    }

    fn ensure_connected(&self) -> Result<()> {
        {
            let guard = self.connected.lock().unwrap();
            if *guard {
                return Ok(());
            }
        }
        if !self.username.trim().is_empty() {
            let remote_text = format!(r"\\{}\{}", self.host, self.share);
            let mut remote = wide(&remote_text);
            let user_text = if self.domain.is_empty() {
                self.username.clone()
            } else {
                format!(r"{}\{}", self.domain, self.username)
            };
            let mut user = wide(&user_text);
            let password = wide(&self.password);
            let resource = NETRESOURCEW {
                dwType: RESOURCETYPE_DISK,
                lpRemoteName: remote.as_mut_ptr(),
                ..Default::default()
            };
            // SAFETY: 字符串缓冲区在调用期间有效；resource 字段指向它们。
            let rc = unsafe {
                WNetAddConnection2W(
                    &resource,
                    password.as_ptr(),
                    user.as_mut_ptr(),
                    CONNECT_TEMPORARY,
                )
            };
            if rc != 0 {
                return Err(SyncError::new(
                    "SMB 连接失败，请检查地址、共享、账号、域和权限",
                ));
            }
        }
        *self.connected.lock().unwrap() = true;
        Ok(())
    }

    fn existed_error(_: &std::io::Error) -> SyncError {
        SyncError::new("SMB 文件操作失败，请检查共享目录和权限")
    }
}

impl RemoteStore for SmbStore {
    fn prepare(&self) -> Result<()> {
        self.ensure_connected()?;
        let root = self.root_path();
        std::fs::create_dir_all(&root).map_err(|e| Self::existed_error(&e))
    }

    fn list(&self) -> Result<Vec<String>> {
        self.ensure_connected()?;
        let root = self.root_path();
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Self::existed_error(&e)),
        };
        let mut names = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().into_string().unwrap_or_default();
            if crate::document::is_slot_name(&name) && entry.file_type().is_ok_and(|t| t.is_file())
            {
                names.push(name);
            }
        }
        Ok(names)
    }

    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
        if !crate::document::is_slot_name(name) {
            return Err(SyncError::new("同步文件名无效"));
        }
        self.ensure_connected()?;
        let path = self.file_path(name);
        match std::fs::File::open(&path) {
            Ok(mut file) => {
                if file.metadata().map_err(|e| Self::existed_error(&e))?.len() > limit as u64 {
                    return Err(SyncError::new("同步快照超过大小限制"));
                }
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)
                    .map_err(|e| Self::existed_error(&e))?;
                if bytes.len() > limit {
                    return Err(SyncError::new("同步快照超过大小限制"));
                }
                Ok(RemoteFile {
                    bytes: Some(bytes),
                    etag: None,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(RemoteFile::default()),
            Err(e) => Err(Self::existed_error(&e)),
        }
    }

    fn write(
        &self,
        name: &str,
        bytes: &[u8],
        _condition: WriteCondition<'_>,
        limit: usize,
    ) -> Result<bool> {
        if !crate::document::is_slot_name(name) {
            return Err(SyncError::new("同步文件名无效"));
        }
        if bytes.len() > limit {
            return Err(SyncError::new("同步快照超过大小限制"));
        }
        self.ensure_connected()?;
        let path = self.file_path(name);
        let mut file =
            std::fs::File::create(Path::new(&path)).map_err(|e| Self::existed_error(&e))?;
        file.write_all(bytes).map_err(|e| Self::existed_error(&e))?;
        file.flush().map_err(|e| Self::existed_error(&e))?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_parsing() {
        let (h, s, r) = parse_endpoint("smb://NAS/Share/Echo/同步").unwrap();
        assert_eq!(h, "NAS");
        assert_eq!(s, "Share");
        assert_eq!(r, r"Echo\同步");
        assert!(parse_endpoint("smb://NAS/Share/").is_err());
        assert!(parse_endpoint("smb://NAS/").is_err());
        assert!(parse_endpoint("http://NAS/Share/Echo").is_err());
        assert!(parse_endpoint("smb://user@NAS/Share/Echo").is_err());
        assert!(parse_endpoint("smb://NAS/Share/../x").is_err());
    }
}

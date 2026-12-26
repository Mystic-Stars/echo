//! FTP / FTPS：使用 Windows 自带 WinINet FTP 客户端（被动模式、二进制传输、FTPS 加密）。

use std::ffi::c_void;
use std::ptr::null;

use echo_core::config::Sync as SyncSettings;
use windows_sys::Win32::Networking::WinInet::{
    FtpCreateDirectoryW, FtpFindFirstFileW, FtpOpenFileW, FtpSetCurrentDirectoryW,
    INTERNET_FLAG_NO_CACHE_WRITE, INTERNET_FLAG_PASSIVE, INTERNET_FLAG_RELOAD,
    INTERNET_FLAG_SECURE, INTERNET_FLAG_TRANSFER_BINARY, INTERNET_OPEN_TYPE_PRECONFIG,
    INTERNET_SERVICE_FTP, InternetCloseHandle, InternetConnectW, InternetFindNextFileW,
    InternetOpenW, InternetReadFile, InternetWriteFile,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, WIN32_FIND_DATAW};

use crate::error::{Result, SyncError};
use crate::store::Credentials;
use crate::webdav::{RemoteFile, RemoteStore, WriteCondition};

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;

pub struct FtpStore {
    host: String,
    port: u16,
    path: String,
    username: String,
    password: String,
    secure: bool,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: WinInet 句柄只关闭一次。
            unsafe { InternetCloseHandle(self.0) };
        }
    }
}

fn parse_endpoint(endpoint: &str, secure: bool, implicit: bool) -> Result<(String, u16, String)> {
    let trimmed = endpoint.trim();
    let rest = if let Some(rest) = trimmed.strip_prefix("ftps://") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("ftp://") {
        rest
    } else {
        return Err(SyncError::new(
            "请输入完整的 FTP / FTPS 地址，例如 ftp://host/Echo/",
        ));
    };
    if rest.contains('?') || rest.contains('#') {
        return Err(SyncError::new("FTP 地址不要包含查询参数或片段"));
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(SyncError::new("FTP 地址不要包含账号信息，账号请分别填写"));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_owned(),
            p.parse::<u16>()
                .map_err(|_| SyncError::new("FTP 端口无效"))?,
        ),
        None => (
            authority.to_owned(),
            if secure && implicit { 990 } else { 21 },
        ),
    };
    if host.is_empty() {
        return Err(SyncError::new("FTP 地址无效"));
    }
    if path.contains("..") || path.contains(['\r', '\n']) {
        return Err(SyncError::new("FTP 目录路径无效"));
    }
    if path == "/" || path.trim_matches('/').is_empty() {
        return Err(SyncError::new(
            "请在 FTP 地址中指定同步目录，例如 ftp://host/Echo/",
        ));
    }
    Ok((host, port, path.to_owned()))
}

impl FtpStore {
    pub fn new(settings: &SyncSettings, creds: &Credentials) -> Result<Self> {
        let secure = matches!(settings.provider, echo_core::config::SyncProvider::Ftps);
        let (host, port, path) =
            parse_endpoint(&settings.endpoint, secure, settings.implicit_ftps)?;
        if creds.username.trim().is_empty() {
            return Err(SyncError::new("请输入 FTP 用户名"));
        }
        Ok(FtpStore {
            host,
            port,
            path,
            username: creds.username.clone(),
            password: creds.password.clone(),
            secure,
        })
    }

    fn connect(&self) -> Result<(Handle, Handle)> {
        let agent = wide("EchoSync");
        let session = Handle(unsafe {
            InternetOpenW(
                agent.as_ptr(),
                INTERNET_OPEN_TYPE_PRECONFIG,
                null(),
                null(),
                0,
            )
        });
        if session.0.is_null() {
            return Err(SyncError::new("FTP 连接失败，请检查网络"));
        }
        let host = wide(&self.host);
        let user = wide(&self.username);
        let password = wide(&self.password);
        let mut flags = INTERNET_FLAG_PASSIVE;
        if self.secure {
            flags |= INTERNET_FLAG_SECURE;
        }
        let conn = Handle(unsafe {
            InternetConnectW(
                session.0,
                host.as_ptr(),
                self.port,
                user.as_ptr(),
                password.as_ptr(),
                INTERNET_SERVICE_FTP,
                flags,
                0,
            )
        });
        if conn.0.is_null() {
            return Err(SyncError::new(
                "FTP 连接失败，请检查地址、账号、密码或 FTPS 配置",
            ));
        }
        Ok((session, conn))
    }

    fn enter_dir(&self, conn: &Handle) -> Result<()> {
        let path = wide(&self.path);
        if unsafe { FtpSetCurrentDirectoryW(conn.0, path.as_ptr()) } == 0 {
            return Err(SyncError::new("FTP 同步目录不存在或无权访问"));
        }
        Ok(())
    }

    fn open_session(&self) -> Result<(Handle, Handle)> {
        let handles = self.connect()?;
        self.enter_dir(&handles.1)?;
        Ok(handles)
    }
}

impl RemoteStore for FtpStore {
    fn prepare(&self) -> Result<()> {
        let (_session, conn) = self.connect()?;
        let path = wide(&self.path);
        let ok = unsafe { FtpSetCurrentDirectoryW(conn.0, path.as_ptr()) } != 0;
        if ok {
            return Ok(());
        }
        // 尝试创建目录（单层；路径由用户配置）
        if unsafe { FtpCreateDirectoryW(conn.0, path.as_ptr()) } == 0
            || unsafe { FtpSetCurrentDirectoryW(conn.0, path.as_ptr()) } == 0
        {
            return Err(SyncError::new("FTP 同步目录不可用或无法创建"));
        }
        Ok(())
    }

    fn list(&self) -> Result<Vec<String>> {
        let (_session, conn) = self.connect()?;
        let path = wide(&self.path);
        if unsafe { FtpSetCurrentDirectoryW(conn.0, path.as_ptr()) } == 0 {
            // 预览时目录可能尚未创建；实际同步的 prepare 会创建目录。
            return Ok(Vec::new());
        }
        let search = wide("*");
        let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        let find = Handle(unsafe {
            FtpFindFirstFileW(
                conn.0,
                search.as_ptr(),
                &mut data,
                INTERNET_FLAG_NO_CACHE_WRITE,
                0,
            )
        });
        if find.0.is_null() {
            // 空目录时 WinInet 也会返回空句柄；再确认一次能否进入目录已经在 open_session 里完成。
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        loop {
            let len = data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(data.cFileName.len());
            let name = String::from_utf16_lossy(&data.cFileName[..len]);
            if data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
                && crate::document::is_slot_name(&name)
            {
                names.push(name);
            }
            let mut next: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
            let ok = unsafe { InternetFindNextFileW(find.0, (&raw mut next).cast::<c_void>()) };
            if ok == 0 {
                break;
            }
            data = next;
        }
        Ok(names)
    }

    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
        if !crate::document::is_slot_name(name) {
            return Err(SyncError::new("同步文件名无效"));
        }
        let (_session, conn) = self.open_session()?;
        let name_w = wide(name);
        let file = Handle(unsafe {
            FtpOpenFileW(
                conn.0,
                name_w.as_ptr(),
                GENERIC_READ,
                INTERNET_FLAG_TRANSFER_BINARY | INTERNET_FLAG_RELOAD | INTERNET_FLAG_NO_CACHE_WRITE,
                0,
            )
        });
        if file.0.is_null() {
            return Ok(RemoteFile::default());
        }
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let mut n: u32 = 0;
            let ok = unsafe {
                InternetReadFile(file.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n)
            };
            if ok == 0 {
                return Err(SyncError::new("FTP 读取失败"));
            }
            if n == 0 {
                break;
            }
            if out.len() + n as usize > limit {
                return Err(SyncError::new("同步快照超过大小限制"));
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        Ok(RemoteFile {
            bytes: Some(out),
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
        if !crate::document::is_slot_name(name) {
            return Err(SyncError::new("同步文件名无效"));
        }
        if bytes.len() > limit {
            return Err(SyncError::new("同步快照超过大小限制"));
        }
        let (_session, conn) = self.open_session()?;
        let name_w = wide(name);
        let file = Handle(unsafe {
            FtpOpenFileW(
                conn.0,
                name_w.as_ptr(),
                GENERIC_WRITE,
                INTERNET_FLAG_TRANSFER_BINARY | INTERNET_FLAG_NO_CACHE_WRITE,
                0,
            )
        });
        if file.0.is_null() {
            return Err(SyncError::new("FTP 写入失败，请检查目录权限"));
        }
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + 64 * 1024).min(bytes.len());
            let mut written: u32 = 0;
            let ok = unsafe {
                InternetWriteFile(
                    file.0,
                    bytes[offset..end].as_ptr().cast(),
                    (end - offset) as u32,
                    &mut written,
                )
            };
            if ok == 0 || written == 0 {
                return Err(SyncError::new("FTP 写入失败"));
            }
            offset += written as usize;
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_validation() {
        let (h, p, path) = parse_endpoint("ftp://nas.local:2121/Echo/", false, false).unwrap();
        assert_eq!(
            (h.as_str(), p, path.as_str()),
            ("nas.local", 2121, "/Echo/")
        );
        assert_eq!(
            parse_endpoint("ftps://nas/Echo/", true, true).unwrap().1,
            990
        );
        assert_eq!(
            parse_endpoint("ftps://nas/Echo/", true, false).unwrap().1,
            21
        );
        assert!(parse_endpoint("ftp://nas/", false, false).is_err());
        assert!(parse_endpoint("ftp://user:pw@nas/Echo/", false, false).is_err());
        assert!(parse_endpoint("http://nas/Echo/", false, false).is_err());
    }
}

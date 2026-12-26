//! 极简 WebDAV 客户端（WinHTTP，系统自带，不引入网络库）。
//!
//! 只实现多端同步需要的五个动作：GET / PUT（带条件头）/ MKCOL / PROPFIND。
//! - 不自动跟随重定向（防止把 Basic 认证头发给别的服务）；
//! - `accept-encoding: identity`，保证条件写入拿到的 ETag 就是原始表示的；
//! - 证书跳过只对当前客户端实例生效，且只在用户显式开启时使用。

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use serde_json::{Value, json};
use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
use windows_sys::Win32::Networking::WinHttp::{
    SECURITY_FLAG_IGNORE_CERT_CN_INVALID, SECURITY_FLAG_IGNORE_CERT_DATE_INVALID,
    SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE, SECURITY_FLAG_IGNORE_UNKNOWN_CA,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_OPTION_SECURITY_FLAGS, WINHTTP_QUERY_ETAG,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};

use crate::error::{Result, SyncError};
use crate::json::canonical_string;

/// 一次条件写入的前置条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteCondition<'a> {
    /// 仅在文件不存在时创建（`If-None-Match: *`）。
    Create,
    /// 仅在当前版本匹配时覆盖（`If-Match: <etag>`）。
    Match(&'a str),
    /// 不检查版本（兼容模式下每台设备写自己的槽）。
    Unconditional,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteFile {
    pub bytes: Option<Vec<u8>>,
    pub etag: Option<String>,
}

/// 存储接口。合并逻辑只依赖这个 trait，测试用内存实现即可覆盖全部交换流程。
pub trait RemoteStore {
    /// 确认同步目录可用（标准模式不需要；兼容模式会 MKCOL 根目录）。
    fn prepare(&self) -> Result<()>;
    /// 列出同步根目录下的文件名（PROPFIND Depth 1）。
    fn list(&self) -> Result<Vec<String>>;
    /// 读取一个文件；不存在返回 `bytes = None`。大小超过 `limit` 视为错误。
    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile>;
    /// 写入一个文件。条件失败（412）返回 `false`，成功返回 `true`。
    fn write(
        &self,
        name: &str,
        bytes: &[u8],
        condition: WriteCondition<'_>,
        limit: usize,
    ) -> Result<bool>;

    /// 云盘在请求过程中轮换 / 刷新后的凭据（例如 OAuth token）；没有变化返回 `None`。
    fn updated_credentials(&self) -> Option<crate::store::Credentials> {
        None
    }
}

impl<T: RemoteStore + ?Sized> RemoteStore for &T {
    fn prepare(&self) -> Result<()> {
        (**self).prepare()
    }

    fn list(&self) -> Result<Vec<String>> {
        (**self).list()
    }

    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
        (**self).read(name, limit)
    }

    fn write(
        &self,
        name: &str,
        bytes: &[u8],
        condition: WriteCondition<'_>,
        limit: usize,
    ) -> Result<bool> {
        (**self).write(name, bytes, condition, limit)
    }

    fn updated_credentials(&self) -> Option<crate::store::Credentials> {
        (**self).updated_credentials()
    }
}

// ---------------------------------------------------------------- URL

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Https,
    Http,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
    /// 总能以 `/` 结尾的、已做百分号编码的路径。
    pub path: String,
}

impl Endpoint {
    pub fn parse(raw: &str, allow_http: bool) -> Result<Self> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(SyncError::new("请输入完整的 WebDAV 文件夹地址"));
        }
        let (scheme, rest) = if let Some(rest) = raw.strip_prefix("https://") {
            (Scheme::Https, rest)
        } else if let Some(rest) = raw.strip_prefix("http://") {
            if !allow_http {
                return Err(SyncError::new("标准多端同步需要 HTTPS WebDAV 地址"));
            }
            (Scheme::Http, rest)
        } else {
            return Err(SyncError::new("请输入完整的 WebDAV 文件夹地址"));
        };
        if rest.contains('?') || rest.contains('#') {
            return Err(SyncError::new("WebDAV 地址不要包含查询参数或片段"));
        }
        let (authority, path_raw) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(SyncError::new(
                "WebDAV 地址不要包含账号信息，账号请填在用户名和密码里",
            ));
        }
        let (host, port) = split_authority(authority, scheme)?;
        let path = encode_path(path_raw);
        let path = if path.ends_with('/') {
            path
        } else {
            format!("{path}/")
        };
        Ok(Endpoint {
            scheme,
            host,
            port,
            path,
        })
    }

    pub fn origin(&self) -> String {
        let default_port = match self.scheme {
            Scheme::Https => 443,
            Scheme::Http => 80,
        };
        let scheme = match self.scheme {
            Scheme::Https => "https",
            Scheme::Http => "http",
        };
        if self.port == default_port {
            format!("{scheme}://{}", self.host)
        } else {
            format!("{scheme}://{}:{}", self.host, self.port)
        }
    }

    fn url_path(&self, name: &str) -> String {
        format!("{}{name}", self.path)
    }
}

fn split_authority(authority: &str, scheme: Scheme) -> Result<(String, u16)> {
    let default_port = match scheme {
        Scheme::Https => 443,
        Scheme::Http => 80,
    };
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 字面量：[::1]:8443
        let Some(end) = rest.find(']') else {
            return Err(SyncError::new("WebDAV 地址无效"));
        };
        let host = &rest[..end];
        let tail = &rest[end + 1..];
        let port = if tail.is_empty() {
            default_port
        } else if let Some(p) = tail.strip_prefix(':') {
            p.parse().map_err(|_| SyncError::new("WebDAV 端口无效"))?
        } else {
            return Err(SyncError::new("WebDAV 地址无效"));
        };
        if host.is_empty() {
            return Err(SyncError::new("WebDAV 地址无效"));
        }
        return Ok((format!("[{host}]"), port));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().map_err(|_| SyncError::new("WebDAV 端口无效"))?),
        None => (authority, default_port),
    };
    if host.is_empty() || host.contains(':') {
        return Err(SyncError::new("WebDAV 地址无效"));
    }
    Ok((host.to_owned(), port))
}

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

/// 保留已有的合法 `%XX`，其它非 ASCII / 空白字节做百分号编码。
fn encode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            out.push_str(&raw[i..i + 3]);
            i += 3;
        } else if b == b'/' || is_unreserved(b) {
            out.push(b as char);
            i += 1;
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
            i += 1;
        }
    }
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(v) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------- WinHTTP

struct Handle(*mut c_void);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 句柄由 WinHttp* 返回，并且只在这里关闭一次。
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn check_handle(h: *mut c_void) -> Result<Handle> {
    if h.is_null() {
        Err(winhttp_error())
    } else {
        Ok(Handle(h))
    }
}

fn check_bool(ok: i32) -> Result<()> {
    if ok == 0 {
        Err(winhttp_error())
    } else {
        Ok(())
    }
}

fn winhttp_error() -> SyncError {
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    match code {
        // 证书类失败：让用户知道可以在同步设置里为内网自签证书开启跳过验证。
        12175 | 12045 | 12057 | 12037 | 12038 => SyncError::new(
            "WebDAV HTTPS 证书验证失败；如使用内网自签证书，可在同步设置中开启“跳过 HTTPS 证书验证”",
        ),
        12002 => SyncError::new("WebDAV 请求超时，请检查网络后重试"),
        _ => SyncError::new("WebDAV 连接失败，请检查地址、网络和证书"),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[derive(Debug)]
struct Response {
    status: u32,
    etag: Option<String>,
    bytes: Vec<u8>,
}

pub struct WebDavClient {
    endpoint: Endpoint,
    authorization: String,
    allow_insecure_tls: bool,
}

impl WebDavClient {
    pub fn new(
        endpoint: &str,
        username: &str,
        password: &str,
        allow_insecure_tls: bool,
        allow_http: bool,
    ) -> Result<Self> {
        let endpoint = Endpoint::parse(endpoint, allow_http)?;
        let basic = base64_encode(format!("{username}:{password}").as_bytes());
        Ok(WebDavClient {
            endpoint,
            authorization: format!("Basic {basic}"),
            allow_insecure_tls,
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    fn request(
        &self,
        method: &str,
        url_path: &str,
        headers: &[(&str, String)],
        body: Option<&[u8]>,
        limit: usize,
    ) -> Result<Response> {
        let mut header_text = format!(
            "Authorization: {}\r\nAccept-Encoding: identity\r\n",
            self.authorization
        );
        for (name, value) in headers {
            header_text.push_str(name);
            header_text.push_str(": ");
            header_text.push_str(value);
            header_text.push_str("\r\n");
        }
        let agent = wide(&format!("EchoSync/{} (Windows)", env!("CARGO_PKG_VERSION")));
        let host = wide(&self.endpoint.host);
        let verb = wide(method);
        let path = wide(url_path);
        let headers_w = wide(&header_text);
        let secure = match self.endpoint.scheme {
            Scheme::Https => WINHTTP_FLAG_SECURE,
            Scheme::Http => 0,
        };

        // SAFETY: 所有宽字符串在调用期间存活；句柄用 RAII 包装关闭。
        unsafe {
            let session = check_handle(WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null(),
                null(),
                0,
            ))?;
            WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 45_000);
            let conn = check_handle(WinHttpConnect(
                session.0,
                host.as_ptr(),
                self.endpoint.port,
                0,
            ))?;
            let req = check_handle(WinHttpOpenRequest(
                conn.0,
                verb.as_ptr(),
                path.as_ptr(),
                null(),
                null(),
                null(),
                secure,
            ))?;
            // 不跟随重定向：Basic 认证头不能发给别的服务。
            let never: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
            check_bool(WinHttpSetOption(
                req.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&raw const never).cast(),
                size_of::<u32>() as u32,
            ))?;
            if self.allow_insecure_tls && secure != 0 {
                let mut flags: u32 = SECURITY_FLAG_IGNORE_UNKNOWN_CA
                    | SECURITY_FLAG_IGNORE_CERT_DATE_INVALID
                    | SECURITY_FLAG_IGNORE_CERT_CN_INVALID
                    | SECURITY_FLAG_IGNORE_CERT_WRONG_USAGE;
                check_bool(WinHttpSetOption(
                    req.0,
                    WINHTTP_OPTION_SECURITY_FLAGS,
                    (&raw mut flags).cast(),
                    size_of::<u32>() as u32,
                ))?;
            }
            let (body_ptr, body_len) = match body {
                Some(b) if !b.is_empty() => (b.as_ptr().cast::<c_void>(), b.len() as u32),
                _ => (null(), 0),
            };
            check_bool(WinHttpSendRequest(
                req.0,
                headers_w.as_ptr(),
                u32::MAX, // 以 NUL 结尾
                body_ptr,
                body_len,
                body_len,
                0,
            ))?;
            check_bool(WinHttpReceiveResponse(req.0, null_mut()))?;

            let mut status: u32 = 0;
            let mut status_len = size_of::<u32>() as u32;
            let ok = WinHttpQueryHeaders(
                req.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&raw mut status).cast(),
                &mut status_len,
                null_mut(),
            );
            if ok == 0 {
                return Err(SyncError::new("WebDAV 响应缺少状态码"));
            }

            let etag = query_etag(req.0);

            let mut bytes = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let mut n: u32 = 0;
                check_bool(WinHttpReadData(
                    req.0,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut n,
                ))?;
                if n == 0 {
                    break;
                }
                if bytes.len() + n as usize > limit {
                    return Err(SyncError::new("WebDAV 同步文件超过大小限制"));
                }
                bytes.extend_from_slice(&buf[..n as usize]);
            }
            Ok(Response {
                status,
                etag,
                bytes,
            })
        }
    }

    fn fail(&self, status: u32, context: &str) -> SyncError {
        match status {
            401 | 403 => SyncError::new("WebDAV 认证失败或没有读写权限"),
            301 | 302 | 303 | 307 | 308 => {
                SyncError::new("WebDAV 地址发生重定向，请填写最终目录地址")
            }
            404 | 409 => SyncError::new("WebDAV 目录不存在，请先在服务器创建目录"),
            507 => SyncError::new("WebDAV 存储空间不足"),
            _ => SyncError::new(format!("{context}（HTTP {status}）")),
        }
    }

    fn check_name(name: &str) -> Result<()> {
        if name.is_empty() || name.contains(['/', '\\', '\0']) || name == ".." || name == "." {
            return Err(SyncError::new("同步文件名无效"));
        }
        Ok(())
    }

    fn mkcol_path(&self, path: &str) -> Result<()> {
        let response = self.request("MKCOL", path, &[], None, 64 * 1024)?;
        match response.status {
            200..=204 | 405 => Ok(()),
            _ => Err(self.fail(response.status, "WebDAV 创建目录失败")),
        }
    }

    fn ensure_dirs(&self) -> Result<()> {
        let decoded = percent_decode(&self.endpoint.path);
        let mut prefix = String::new();
        for segment in decoded.split('/').filter(|s| !s.is_empty()) {
            prefix.push('/');
            prefix.push_str(encode_path(segment).trim_start_matches('/'));
            self.mkcol_path(&format!("{prefix}/"))?;
        }
        Ok(())
    }
}

unsafe fn query_etag(req: *mut c_void) -> Option<String> {
    let mut buf = vec![0u16; 512];
    let mut len_bytes = (buf.len() * 2) as u32;
    let mut index: u32 = 0;
    // SAFETY: 缓冲区长度如实传入。
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_ETAG,
            null(),
            buf.as_mut_ptr().cast(),
            &mut len_bytes,
            &mut index,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err as u32 == ERROR_INSUFFICIENT_BUFFER && len_bytes > 0 {
            buf.resize((len_bytes as usize).div_ceil(2) + 1, 0);
            let mut retry_index: u32 = 0;
            // SAFETY: 缓冲区已按返回的长度扩容。
            let retry = unsafe {
                WinHttpQueryHeaders(
                    req,
                    WINHTTP_QUERY_ETAG,
                    null(),
                    buf.as_mut_ptr().cast(),
                    &mut len_bytes,
                    &mut retry_index,
                )
            };
            if retry == 0 {
                return None;
            }
        } else {
            return None;
        }
    }
    let chars = (len_bytes as usize / 2).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..chars]);
    let text = text.trim_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_owned())
}

impl RemoteStore for WebDavClient {
    fn prepare(&self) -> Result<()> {
        self.mkcol_path(&self.endpoint.path).map_err(|e| {
            if e.0.starts_with("WebDAV 创建目录失败") {
                SyncError::new("WebDAV 文件夹不可用")
            } else {
                e
            }
        })
    }

    fn list(&self) -> Result<Vec<String>> {
        let body = br#"<?xml version="1.0"?><d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;
        let response = self.request(
            "PROPFIND",
            &self.endpoint.path,
            &[
                ("Depth", "1".into()),
                ("Content-Type", "application/xml; charset=utf-8".into()),
            ],
            Some(body),
            4 * 1024 * 1024,
        )?;
        if response.status != 207 {
            return Err(self.fail(response.status, "WebDAV 列表失败"));
        }
        let text = String::from_utf8(response.bytes)
            .map_err(|_| SyncError::new("WebDAV 返回了无效的文件列表"))?;
        parse_propfind_names(&text, &self.endpoint)
            .ok_or_else(|| SyncError::new("WebDAV 返回了无效的文件列表"))
    }

    fn read(&self, name: &str, limit: usize) -> Result<RemoteFile> {
        Self::check_name(name)?;
        let response = self.request("GET", &self.endpoint.url_path(name), &[], None, limit)?;
        if response.status == 404 {
            return Ok(RemoteFile::default());
        }
        if response.status != 200 {
            return Err(self.fail(response.status, "WebDAV 读取失败"));
        }
        Ok(RemoteFile {
            bytes: Some(response.bytes),
            etag: response.etag,
        })
    }

    fn write(
        &self,
        name: &str,
        bytes: &[u8],
        condition: WriteCondition<'_>,
        limit: usize,
    ) -> Result<bool> {
        Self::check_name(name)?;
        if bytes.len() > limit {
            return Err(SyncError::new("WebDAV 同步文件超过大小限制"));
        }
        let path = self.endpoint.url_path(name);
        let mut response = self.put(&path, bytes, condition)?;
        if response.status == 404 || response.status == 409 {
            self.ensure_dirs()?;
            response = self.put(&path, bytes, condition)?;
        }
        match response.status {
            200 | 201 | 204 => Ok(true),
            412 => Ok(false),
            status => Err(self.fail(status, "WebDAV 写入失败")),
        }
    }
}

impl WebDavClient {
    fn put(&self, path: &str, bytes: &[u8], condition: WriteCondition<'_>) -> Result<Response> {
        let mut headers = vec![(
            "Content-Type".to_owned(),
            "application/json; charset=utf-8".to_owned(),
        )];
        match condition {
            WriteCondition::Create => headers.push(("If-None-Match".to_owned(), "*".to_owned())),
            WriteCondition::Match(etag) => headers.push(("If-Match".to_owned(), etag.to_owned())),
            WriteCondition::Unconditional => {}
        }
        let header_refs: Vec<(&str, String)> = headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect();
        self.request("PUT", path, &header_refs, Some(bytes), 1024 * 1024)
    }
}

/// 从 PROPFIND 响应里解析当前目录（非递归）下的同步槽文件名。
fn parse_propfind_names(xml: &str, endpoint: &Endpoint) -> Option<Vec<String>> {
    let names = extract_hrefs(xml)?;
    let root_decoded = percent_decode(&endpoint.path);
    let mut out = std::collections::BTreeSet::new();
    for raw in names {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let path = if raw.starts_with("http://") || raw.starts_with("https://") {
            let scheme_end = raw.find("://")? + 3;
            let rest = &raw[scheme_end..];
            let slash = rest.find('/').unwrap_or(rest.len());
            let authority = &rest[..slash];
            let origin = endpoint.origin();
            let expected = origin
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or_default();
            if !authority.eq_ignore_ascii_case(expected) {
                continue;
            }
            if slash >= rest.len() {
                "/".to_owned()
            } else {
                rest[slash..].to_owned()
            }
        } else {
            raw.to_owned()
        };
        let path = path.split(['?', '#']).next().unwrap_or_default().to_owned();
        let decoded =
            if path.starts_with('/') || path.starts_with("http://") || path.starts_with("https://")
            {
                percent_decode(&path)
            } else {
                // 某些服务器在 PROPFIND 里返回相对 href
                format!("{root_decoded}{}", percent_decode(&path))
            };
        if !decoded.starts_with(&root_decoded) {
            continue;
        }
        let tail = &decoded[root_decoded.len()..];
        let tail = tail.trim_end_matches('/');
        if tail.is_empty() || tail.contains('/') {
            continue;
        }
        if crate::document::is_slot_name(tail) {
            out.insert(tail.to_owned());
        }
    }
    Some(out.into_iter().collect())
}

/// 很宽松地提取所有 `...:href` / `href` 元素的文本内容。
fn extract_hrefs(xml: &str) -> Option<Vec<String>> {
    let lower = xml.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some(start) = lower[cursor..].find('<') {
        let open = cursor + start;
        let after = open + 1;
        let Some(end_rel) = lower[after..].find('>') else {
            return Some(out);
        };
        let tag_end = after + end_rel;
        let tag_content = lower[after..tag_end].trim();
        // 取出标签名（去掉属性），检查 local name 是否是 href
        let tag_name = tag_content.split_whitespace().next().unwrap_or_default();
        let local = tag_name.rsplit(':').next().unwrap_or_default();
        let is_href = local == "href" && !tag_content.starts_with('/');
        if is_href {
            // 找到闭合标签
            let close_name = format!("</{}", tag_name);
            if let Some(close_rel) = lower[tag_end + 1..].find(&close_name) {
                let text_end = tag_end + 1 + close_rel;
                let raw_text = &xml[tag_end + 1..text_end];
                out.push(xml_unescape(raw_text));
                // 跳过闭合标签
                cursor = text_end;
                continue;
            }
        }
        cursor = tag_end + 1;
    }
    Some(out)
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// 供其他模块生成 JSON 字符串时复用（保持测试使用）。
#[allow(dead_code)]
pub(crate) fn json_bytes(value: &Value) -> Vec<u8> {
    canonical_string(value).into_bytes()
}

#[allow(dead_code)]
pub(crate) fn empty_json() -> Value {
    json!({})
}

/// 供云盘模块复用 base64 编码。
pub(crate) fn base64_encode_pub(bytes: &[u8]) -> String {
    base64_encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_parsing_and_normalization() {
        let e = Endpoint::parse("https://dav.example.com/echo", true).unwrap();
        assert_eq!(e.scheme, Scheme::Https);
        assert_eq!(e.host, "dav.example.com");
        assert_eq!(e.port, 443);
        assert_eq!(e.path, "/echo/");
        assert_eq!(e.origin(), "https://dav.example.com");

        let e = Endpoint::parse("https://dav.example.com:8443/a b/中文/", true).unwrap();
        assert_eq!(e.port, 8443);
        assert_eq!(e.path, "/a%20b/%E4%B8%AD%E6%96%87/");
        assert_eq!(e.origin(), "https://dav.example.com:8443");
        assert_eq!(
            Endpoint::parse("https://dav.example.com/100%25ok/", true)
                .unwrap()
                .path,
            "/100%25ok/"
        );

        for bad in [
            "",
            "dav.example.com/x",
            "https://",
            "https://user:pass@dav.example.com/x",
            "https://dav.example.com/x?y=1",
            "https://dav.example.com/x#frag",
            "https://dav.example.com:99999/x",
            "ftp://dav.example.com/x",
        ] {
            assert!(Endpoint::parse(bad, true).is_err(), "应拒绝 {bad}");
        }
        assert!(Endpoint::parse("http://127.0.0.1:8080/dav", false).is_err());
        assert_eq!(
            Endpoint::parse("http://127.0.0.1:8080/dav", true)
                .unwrap()
                .port,
            8080
        );
        let v6 = Endpoint::parse("https://[::1]:8443/dav", false).unwrap();
        assert_eq!(v6.host, "[::1]");
        assert_eq!(v6.port, 8443);
    }

    #[test]
    fn base64_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"user:pass"), "dXNlcjpwYXNz");
    }

    #[test]
    fn propfind_extracts_direct_slot_children_only() {
        let endpoint = Endpoint::parse("https://dav.example.com/echo", false).unwrap();
        let actor = "a".repeat(32);
        let xml = format!(
            r#"<?xml version="1.0"?>
            <d:multistatus xmlns:d="DAV:">
              <d:response><d:href>/echo/</d:href></d:response>
              <d:response><d:href>/echo/{actor}.a.json</d:href></d:response>
              <d:response><d:href>/echo/{actor}.b.json</d:href></d:response>
              <d:response><d:href>/echo/sub/{actor}.a.json</d:href></d:response>
              <d:response><d:href>https://other.example/echo/{actor}.a.json</d:href></d:response>
              <d:response><d:href>/echo/echo-sync.json</d:href></d:response>
            </d:multistatus>"#
        );
        let names = parse_propfind_names(&xml, &endpoint).unwrap();
        assert_eq!(
            names,
            vec![format!("{actor}.a.json"), format!("{actor}.b.json")]
        );
        // 含中文与空格的目录
        let endpoint = Endpoint::parse("https://dav.example.com/我的 目录", false).unwrap();
        let xml = format!(
            r#"<multistatus><response><href>/%E6%88%91%E7%9A%84%20%E7%9B%AE%E5%BD%95/{actor}.b.json</href></response></multistatus>"#
        );
        assert_eq!(
            parse_propfind_names(&xml, &endpoint).unwrap(),
            vec![format!("{actor}.b.json")]
        );
    }

    #[test]
    fn winhttp_client_talks_to_local_server_with_etag_and_conditions() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::channel::<(String, Vec<(String, String)>, Vec<u8>)>();
        let server = std::thread::spawn(move || {
            for index in 0..5 {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut headers = Vec::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
                    }
                }
                let len: usize = headers
                    .iter()
                    .find(|(k, _)| k == "content-length")
                    .and_then(|(_, v)| v.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                reader.read_exact(&mut body).unwrap();
                let method = line.split_whitespace().next().unwrap_or("").to_owned();
                let current = format!(
                    "{} {}",
                    method,
                    line.split_whitespace().nth(1).unwrap_or("")
                );
                let (status, extra, reply_body): (&str, Vec<(&str, &str)>, Vec<u8>) = match index {
                    0 => {
                        // MKCOL /dav/
                        assert!(current.starts_with("MKCOL /dav/"), "{current}");
                        ("201 Created", vec![], vec![])
                    }
                    1 => {
                        assert!(current.starts_with("PUT /dav/test.json"), "{current}");
                        assert!(
                            headers
                                .iter()
                                .any(|(k, v)| k == "if-none-match" && v == "*")
                        );
                        ("201 Created", vec![], vec![])
                    }
                    2 => {
                        assert!(current.starts_with("GET /dav/test.json"), "{current}");
                        ("200 OK", vec![("ETag", "\"v1\"")], b"hello echo".to_vec())
                    }
                    _ => {
                        assert!(current.starts_with("PUT /dav/test.json"), "{current}");
                        let cond = headers
                            .iter()
                            .find(|(k, _)| k == "if-match")
                            .map(|(_, v)| v.as_str());
                        if cond == Some("\"v1\"") {
                            ("204 No Content", vec![], vec![])
                        } else {
                            ("412 Precondition Failed", vec![], vec![])
                        }
                    }
                };
                let _ = tx.send((current, headers, body));
                let mut stream = stream;
                let mut response = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply_body.len()
                );
                for (k, v) in extra {
                    response.push_str(&format!("{k}: {v}\r\n"));
                }
                response.push_str("\r\n");
                stream.write_all(response.as_bytes()).unwrap();
                stream.write_all(&reply_body).unwrap();
            }
        });

        let endpoint = format!("http://{addr}/dav");
        let client = WebDavClient::new(&endpoint, "alice", "pa:ss", false, true).unwrap();
        client.prepare().unwrap();
        assert!(
            client
                .write("test.json", b"{\"a\":1}", WriteCondition::Create, 1024)
                .unwrap()
        );
        let file = client.read("test.json", 1024).unwrap();
        assert_eq!(file.bytes.as_deref(), Some(&b"hello echo"[..]));
        assert_eq!(file.etag.as_deref(), Some("\"v1\""));
        // 正确 ETag 写入成功，错误 ETag 条件失败
        assert!(
            client
                .write("test.json", b"{}", WriteCondition::Match("\"v1\""), 1024)
                .unwrap()
        );
        assert!(
            !client
                .write("test.json", b"{}", WriteCondition::Match("\"stale\""), 1024)
                .unwrap()
        );

        server.join().unwrap();
        let requests: Vec<_> = rx.try_iter().collect();
        assert_eq!(requests.len(), 5);
        // 每个请求都带 Basic 认证与 identity 编码
        let auth = format!("Basic {}", base64_encode(b"alice:pa:ss"));
        for (_, headers, _) in &requests {
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "authorization" && v == &auth)
            );
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "accept-encoding" && v == "identity")
            );
        }
    }

    #[test]
    fn decode_percent() {
        assert_eq!(percent_decode("/a%20b/%E4%B8%AD"), "/a b/中");
    }
}

//! 云盘 REST API 使用的通用 WinHTTP 客户端：任意方法、自定义请求头、JSON / 原始字节。
//!
//! 与 WebDAV 客户端一样只走 HTTPS、不把认证头带到重定向后的其他服务。

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_RAW_HEADERS_CRLF, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
    WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse,
    WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};

use crate::error::{Result, SyncError};

pub const MAX_RESPONSE: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u32,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Result<serde_json::Value> {
        serde_json::from_slice(&self.body).map_err(|_| SyncError::new("云盘返回内容无效"))
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

struct Handle(*mut c_void);
impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 句柄由 WinHttp* 返回，只关闭一次。
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn check_handle(h: *mut c_void) -> Result<Handle> {
    if h.is_null() {
        Err(http_error())
    } else {
        Ok(Handle(h))
    }
}

fn check_bool(ok: i32) -> Result<()> {
    if ok == 0 { Err(http_error()) } else { Ok(()) }
}

fn http_error() -> SyncError {
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    match code {
        12175 | 12045 | 12057 | 12037 | 12038 => {
            SyncError::new("HTTPS 证书验证失败，请检查网络环境或证书")
        }
        12002 => SyncError::new("网络请求超时，请检查网络后重试"),
        _ => SyncError::new("云盘连接失败，请检查网络或重新登录"),
    }
}

/// `https://host[:port]/path?query` → (host, port, path_query)
fn split_url(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| SyncError::new("云盘接口地址必须是 HTTPS"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(SyncError::new("云盘接口地址无效"));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some(end) = stripped.find(']') else {
            return Err(SyncError::new("云盘接口地址无效"));
        };
        let host = &stripped[..end];
        let tail = &stripped[end + 1..];
        let port = if tail.is_empty() {
            443
        } else if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| SyncError::new("云盘接口地址无效"))?
        } else {
            return Err(SyncError::new("云盘接口地址无效"));
        };
        (format!("[{host}]"), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (
            h.to_owned(),
            p.parse::<u16>()
                .map_err(|_| SyncError::new("云盘接口地址无效"))?,
        )
    } else {
        (authority.to_owned(), 443)
    };
    if host.is_empty() {
        return Err(SyncError::new("云盘接口地址无效"));
    }
    Ok((host, port, path.to_owned()))
}

fn query_raw_headers(req: *mut c_void) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut len: u32 = 0;
    // SAFETY: 第一次只取所需缓冲区大小。
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            null(),
            null_mut(),
            &mut len,
            null_mut(),
        )
    };
    if ok != 0 || len == 0 {
        return out;
    }
    let mut buf = vec![0u16; (len as usize / 2).max(256) + 2];
    let mut real_len = (buf.len() * 2) as u32;
    // SAFETY: 缓冲区长度已告知。
    let ok = unsafe {
        WinHttpQueryHeaders(
            req,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            null(),
            buf.as_mut_ptr().cast(),
            &mut real_len,
            null_mut(),
        )
    };
    if ok == 0 {
        return out;
    }
    let chars = (real_len as usize / 2).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..chars]);
    for line in text.split(['\r', '\n']) {
        let line = line.trim();
        if line.is_empty() || line.starts_with("HTTP/") {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            out.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    out
}

/// 单次 HTTP 请求（不自动跟随重定向）。
#[allow(clippy::too_many_arguments)]
pub fn request_once(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    limit: usize,
) -> Result<HttpResponse> {
    let (host, port, path) = split_url(url)?;
    let mut header_text = format!(
        "User-Agent: Mozilla/5.0 Echo/{}\r\n",
        env!("CARGO_PKG_VERSION")
    );
    for (k, v) in headers {
        header_text.push_str(k);
        header_text.push_str(": ");
        header_text.push_str(v);
        header_text.push_str("\r\n");
    }
    let agent = wide("EchoSync (Windows)");
    let host_w = wide(&host);
    let verb = wide(method);
    let path_w = wide(&path);
    let headers_w = wide(&header_text);
    let body_len = body.map_or(0, |b| b.len()) as u32;
    let body_ptr = match body {
        Some(b) if !b.is_empty() => b.as_ptr().cast::<c_void>(),
        _ => null(),
    };
    // SAFETY: 所有宽字符串与请求体在调用期间有效；RAII 关闭句柄。
    unsafe {
        let session = check_handle(WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            null(),
            null(),
            0,
        ))?;
        WinHttpSetTimeouts(session.0, 20_000, 20_000, 30_000, 45_000);
        let conn = check_handle(WinHttpConnect(session.0, host_w.as_ptr(), port, 0))?;
        let req = check_handle(WinHttpOpenRequest(
            conn.0,
            verb.as_ptr(),
            path_w.as_ptr(),
            null(),
            null(),
            null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let never: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        check_bool(WinHttpSetOption(
            req.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            (&raw const never).cast(),
            size_of::<u32>() as u32,
        ))?;
        check_bool(WinHttpSendRequest(
            req.0,
            headers_w.as_ptr(),
            u32::MAX,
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
            return Err(SyncError::new("云盘响应缺少状态码"));
        }
        let headers = query_raw_headers(req.0);
        let mut body = Vec::new();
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
            if body.len() + n as usize > limit {
                return Err(SyncError::new("云盘响应超过大小限制"));
            }
            body.extend_from_slice(&buf[..n as usize]);
        }
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

fn origin_of(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    Some(authority.to_ascii_lowercase())
}

fn resolve_redirect(base: &str, location: &str) -> Option<String> {
    if location.starts_with("https://") || location.starts_with("http://") {
        return Some(location.to_owned());
    }
    let rest = base.strip_prefix("https://")?;
    let slash = rest.find('/').unwrap_or(rest.len());
    let origin = &base[..8 + slash];
    if let Some(path) = location.strip_prefix('/') {
        Some(format!("{origin}/{path}"))
    } else {
        // 相对当前目录解析
        let path = &rest[slash..];
        let dir = path.rfind('/').map_or("/", |i| &path[..=i]);
        Some(format!("{origin}{dir}{location}"))
    }
}

/// 通用请求；GET 可按需跟随最多 5 次重定向，跨 origin 时剥离认证类请求头。
pub fn request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    limit: usize,
    follow_redirects: bool,
) -> Result<HttpResponse> {
    let mut current_url = url.to_owned();
    let mut id = 0usize;
    let mut current_headers: Vec<(String, String)> = headers.to_vec();
    loop {
        let response = request_once(method, &current_url, &current_headers, body, limit)?;
        if !follow_redirects
            || method != "GET"
            || !matches!(response.status, 301 | 302 | 303 | 307 | 308)
            || id >= 5
        {
            return Ok(response);
        }
        let Some(location) = response.header("location") else {
            return Ok(response);
        };
        let Some(next) = resolve_redirect(&current_url, location) else {
            return Ok(response);
        };
        if origin_of(&current_url) != origin_of(&next) {
            current_headers.retain(|(k, _)| {
                let lower = k.to_ascii_lowercase();
                !matches!(
                    lower.as_str(),
                    "authorization" | "cookie" | "wyheader" | "origin"
                )
            });
        }
        current_url = next;
        id += 1;
    }
}

pub fn get_bytes(url: &str, headers: &[(String, String)]) -> Result<Vec<u8>> {
    let response = request("GET", url, headers, None, MAX_RESPONSE, true)?;
    if !(200..300).contains(&response.status) {
        return Err(SyncError::new(format!(
            "下载同步文件失败（HTTP {}）",
            response.status
        )));
    }
    Ok(response.body)
}

/// 校验下载 / 上传地址的 host 属于允许的域名（含子域）。
pub fn host_matches(url: &str, allowed: &[&str]) -> bool {
    let Ok((host, _, _)) = split_url(url) else {
        return false;
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    allowed.iter().any(|domain| {
        let d = domain.to_ascii_lowercase();
        host == d || host.ends_with(&format!(".{d}"))
    })
}

/// `application/x-www-form-urlencoded` 编码。
pub fn form_encode(params: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in params.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(k, b"-._~"));
        out.push('=');
        out.push_str(&percent_encode(v, b"-._~"));
    }
    out
}

/// 百分号编码；`safe` 里的额外字节保持原样。
pub fn percent_encode(input: &str, safe: &[u8]) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || safe.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn basic_auth(username: &str, password: &str) -> String {
    let raw = format!("{username}:{password}");
    format!(
        "Basic {}",
        crate::webdav::base64_encode_pub(&raw.into_bytes())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_and_redirect_helpers() {
        assert_eq!(
            split_url("https://api.alipan.com/v2/user/get").unwrap(),
            ("api.alipan.com".into(), 443, "/v2/user/get".into())
        );
        assert_eq!(
            split_url("https://h.example.com:8443/a?b=1").unwrap(),
            ("h.example.com".into(), 8443, "/a?b=1".into())
        );
        assert!(split_url("http://h/x").is_err());
        assert_eq!(
            resolve_redirect("https://a.com/dir/x?q=1", "/next").unwrap(),
            "https://a.com/next"
        );
        assert_eq!(
            resolve_redirect("https://a.com/dir/x", "y").unwrap(),
            "https://a.com/dir/y"
        );
        assert!(host_matches(
            "https://open-api-drive.quark.cn/x",
            &["quark.cn"]
        ));
        assert!(!host_matches("https://evilquark.cn/x", &["quark.cn"]));
        assert_eq!(percent_encode("a b/中", b"-._~"), "a%20b%2F%E4%B8%AD");
    }
}

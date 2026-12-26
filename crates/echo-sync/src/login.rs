//! 云盘一键网页登录的共用逻辑：Token 规范化、凭据校验和网页登录地址。
//!
//! 网页窗口本身由界面进程的 WebView2 登录助手负责；这里只保留可测试的纯逻辑与
//! 夸克 / 微云的远程登录轮询，供登录助手和设置页共用。

use echo_core::config::{Sync as SyncSettings, SyncProvider};
use serde_json::{Value, json};

use crate::cloud_http::{self, MAX_RESPONSE};
use crate::error::{Result, SyncError};
use crate::store::Credentials;

/// 支持网页自动取 Token 的云盘渠道。
pub const WEB_LOGIN_PROVIDERS: [SyncProvider; 5] = [
    SyncProvider::Ali,
    SyncProvider::Quark,
    SyncProvider::Tianyi,
    SyncProvider::Mobile139,
    SyncProvider::Weiyun,
];

pub fn supports_web_login(provider: SyncProvider) -> bool {
    WEB_LOGIN_PROVIDERS.contains(&provider)
}

/// 阿里 / 天翼 / 移动的固定登录入口；夸克和微云需要先申请动态授权地址。
pub fn login_initial_url(provider: SyncProvider) -> Option<&'static str> {
    match provider {
        SyncProvider::Ali => Some("https://www.alipan.com/sign/in"),
        SyncProvider::Tianyi => Some(
            "https://api.cloud.189.cn/open/oauth2/ssoH5.action?redirectURL=https%3A%2F%2Fh5.cloud.189.cn%2Fmain.html",
        ),
        SyncProvider::Mobile139 => Some("https://yun.139.com/w/"),
        _ => None,
    }
}

/// 把网页 / 接口取到的值规范化为 Echo 凭据格式。
pub fn normalize_login_token(provider: SyncProvider, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SyncError::new("登录未返回 Token"));
    }
    match provider {
        SyncProvider::Ali => {
            let value = parse_json_string_or_value(trimmed);
            let object = value
                .as_object()
                .ok_or_else(|| SyncError::new("阿里云盘登录未返回有效 Token JSON"))?;
            if object
                .get("access_token")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(SyncError::new("阿里云盘登录 Token 缺少 access_token"));
            }
            serde_json::to_string(&value).map_err(|_| SyncError::new("阿里云盘 Token 序列化失败"))
        }
        SyncProvider::Quark => {
            let value = parse_json_string_or_value(trimmed);
            let object = value
                .as_object()
                .ok_or_else(|| SyncError::new("夸克网盘授权未返回有效凭据 JSON"))?;
            if object
                .get("access_token")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(SyncError::new("夸克网盘授权凭据缺少 access_token"));
            }
            serde_json::to_string(&value).map_err(|_| SyncError::new("夸克网盘凭据序列化失败"))
        }
        SyncProvider::Tianyi => {
            let value = parse_json_string_or_value(trimmed);
            if let Some(object) = value.as_object() {
                if object
                    .get("access_token")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    return Err(SyncError::new("天翼云盘登录凭据缺少 access_token"));
                }
                serde_json::to_string(&value).map_err(|_| SyncError::new("天翼云盘凭据序列化失败"))
            } else {
                let token = trimmed.trim_matches('"');
                if token.is_empty() || token.len() > 32768 {
                    return Err(SyncError::new("天翼云盘登录未返回有效 Token"));
                }
                serde_json::to_string(&json!({"access_token": token}))
                    .map_err(|_| SyncError::new("天翼云盘凭据序列化失败"))
            }
        }
        SyncProvider::Mobile139 => {
            let value = parse_json_string_or_value(trimmed);
            let auth = if let Some(object) = value.as_object() {
                object
                    .get("access_token")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            } else {
                trimmed.trim_matches('"').to_owned()
            };
            if !auth.starts_with("Basic ") || auth.len() > 32768 {
                return Err(SyncError::new("移动云盘登录未返回有效 Authorization"));
            }
            serde_json::to_string(&json!({"access_token": auth}))
                .map_err(|_| SyncError::new("移动云盘凭据序列化失败"))
        }
        SyncProvider::Weiyun => {
            let token = if let Some(pos) = trimmed.find("MCP_TOKEN") {
                let after = trimmed[pos + "MCP_TOKEN".len()..].trim_start();
                if let Some(rest) = after.strip_prefix(['=', ':']) {
                    rest.trim_start()
                        .trim_start_matches(['"', '\''])
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
                        .collect::<String>()
                } else {
                    String::new()
                }
            } else {
                trimmed.trim_matches('"').to_owned()
            };
            if token.len() < 16
                || token.len() > 2048
                || !token
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            {
                return Err(SyncError::new("微云登录未返回有效 API Key"));
            }
            Ok(token)
        }
        _ => Err(SyncError::new("该存储服务不需要网页登录")),
    }
}

fn parse_json_string_or_value(input: &str) -> Value {
    if input.starts_with('"')
        && let Ok(Value::String(inner)) = serde_json::from_str::<Value>(input)
    {
        return serde_json::from_str::<Value>(&inner).unwrap_or(Value::String(inner));
    }
    serde_json::from_str::<Value>(input).unwrap_or_else(|_| Value::String(input.to_owned()))
}

/// 用云盘客户端轻量列目录一次，确认登录凭据真实可用（不会在云端创建同步目录）。
pub fn validate_credentials(provider: SyncProvider, password: &str) -> Result<()> {
    if !supports_web_login(provider) {
        return Err(SyncError::new("该存储服务不需要网页登录"));
    }
    let settings = SyncSettings {
        provider,
        directory: "Echo-云同步".to_owned(),
        ..Default::default()
    };
    let creds = Credentials {
        username: String::new(),
        password: password.to_owned(),
    };
    let store = crate::providers::create_store(&settings, &creds)?;
    store.list().map(|_| ())
}

/// 从 URL 查询串取出指定参数（百分号解码）。
pub fn query_param(url: &str, name: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next().unwrap_or_default();
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key) == name {
            return Some(percent_decode(value));
        }
    }
    None
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(a), Some(b)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((a << 4) | b);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 生成 36 位 UUID 形式的请求标识（不依赖额外随机库）。
pub fn uuid_v4() -> String {
    let mut hex = crate::new_id();
    if hex.len() < 32 {
        hex.push_str(&"0".repeat(32 - hex.len()));
    }
    let mut chars: Vec<char> = hex.chars().take(32).collect();
    // 设置版本号 4 和 variant 10xx，保证格式符合通用 UUID 解析器。
    chars[12] = '4';
    chars[16] = match chars[16] {
        '0'..='3' => '8',
        '4'..='7' => '9',
        '8'..='b' => 'a',
        'c'..='f' => 'b',
        _ => '8',
    };
    let s: String = chars.into_iter().collect();
    format!(
        "{}-{}-{}-{}-{}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

/// 微信微云网页登录的一次性授权码（16 位十六进制）。
pub fn weiyun_login_code() -> String {
    crate::new_id()
        .chars()
        .take(16)
        .collect::<String>()
        .to_lowercase()
}

/// 微云网页登录授权码轮询：拿到 token 前返回 `Ok(None)`。
pub fn poll_weiyun_login(code: &str) -> Result<Option<String>> {
    if code.is_empty() || !code.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(SyncError::new("微云授权码无效"));
    }
    let body = serde_json::to_vec(&json!({"code": code})).unwrap_or_default();
    let headers = vec![("Content-Type".into(), "application/json".into())];
    let response = cloud_http::request(
        "POST",
        "https://www.weiyun.com/api/v3/mcp/token/code",
        &headers,
        Some(&body),
        65536,
        false,
    )?;
    if !(200..300).contains(&response.status) {
        return Ok(None);
    }
    let value: Value = match response.json() {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if token.is_empty() {
        return Ok(None);
    }
    Ok(Some(token.to_owned()))
}

/// 微云授权地址。
pub fn weiyun_login_url(code: &str) -> String {
    format!("https://www.weiyun.com/authorize/token?code={code}")
}

/// 夸克 Skill / Agent 网页授权地址与轮询。
///
/// 平台通过官方 Agent 客户端开放设备授权：先申请一次性授权页，用户在页面确认后用
/// `page_code` 换取 `agent_auth_code`，再到 `agent_auth_code` 接口领取 Token。
pub mod quark_agent {
    use super::*;

    pub const CLIENT: &str = "third_party_agent";
    pub const AGENT: &str = "echo";
    pub const DEVICE_NAME: &str = "Echo Windows";
    pub const SCOPE: &str = "clouddrive.base clouddrive.netdisk";

    #[derive(Debug, Clone)]
    pub struct Session {
        pub device_id: String,
        pub client_device_id: String,
        pub page_code: String,
        pub url: String,
        pub device_name: String,
        pub work_dir: String,
    }

    fn now_millis() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    }

    fn api(
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let mut url = format!("https://open-api-drive.quark.cn{path}?req_id={}", uuid_v4());
        if !query.is_empty() {
            url.push('&');
            url.push_str(&cloud_http::form_encode(query));
        }
        let time = now_millis().to_string();
        let signed = format!("{method}&{path}&{time}&{}", crate::providers::quark::SIGN);
        let headers = vec![
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "application/json".into()),
            ("x-pan-client-id".into(), CLIENT.into()),
            ("x-pan-tm".into(), time),
            (
                "x-pan-token".into(),
                crate::json::sha256_hex(signed.as_bytes()),
            ),
        ];
        let body_bytes = body.and_then(|b| serde_json::to_vec(b).ok());
        let response = cloud_http::request(
            method,
            &url,
            &headers,
            body_bytes.as_deref(),
            MAX_RESPONSE,
            false,
        )?;
        if response.status != 200 {
            return Err(SyncError::new("夸克网盘授权接口请求失败，请稍后重试"));
        }
        let value = response
            .json()
            .map_err(|_| SyncError::new("夸克网盘授权接口返回无效"))?;
        if value.get("status").and_then(Value::as_i64).unwrap_or(-1) != 0 {
            return Err(SyncError::new(
                value
                    .get("agent_msg")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("夸克网盘授权暂不可用，请稍后重试"),
            ));
        }
        Ok(value.get("data").cloned().unwrap_or_else(|| json!({})))
    }

    /// 申请一次性授权页地址。
    pub fn begin(device_name: &str, work_dir: &str) -> Result<Session> {
        let uuid = uuid_v4();
        let client_device_id = format!("echo-{uuid}");
        let body = json!({
            "client_device_id": client_device_id,
            "device_name": device_name,
            "agent_id": AGENT,
            "client_id": CLIENT,
            "work_dir": work_dir,
            "is_cloud_agent": "false",
            "is_unsure_agent": "true",
        });
        let data = api("POST", "/agent/v1/get_authorize_page_url", &[], Some(&body))?;
        let raw_url = data
            .get("authorize_page_url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let page_code = data
            .get("page_code")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let device_id = data
            .get("device_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if page_code.is_empty() || device_id.is_empty() {
            return Err(SyncError::new("夸克网盘授权接口返回内容不完整"));
        }
        validate_authorize_url(raw_url)?;
        let mut url = raw_url.to_owned();
        let sep = if url.contains('?') { '&' } else { '?' };
        url.push(sep);
        url.push_str(&cloud_http::form_encode(&[
            ("client_id", CLIENT),
            ("scope", SCOPE),
            ("client_device_id", &client_device_id),
            ("device_name", device_name),
            ("agent_id", AGENT),
        ]));
        if query_param(raw_url, "device_id").is_none() {
            url.push('&');
            url.push_str(&cloud_http::form_encode(&[("device_id", &device_id)]));
        }
        Ok(Session {
            device_id,
            client_device_id,
            page_code,
            url,
            device_name: device_name.to_owned(),
            work_dir: work_dir.to_owned(),
        })
    }

    fn validate_authorize_url(raw: &str) -> Result<()> {
        let rest = raw
            .strip_prefix("https://")
            .ok_or_else(|| SyncError::new("夸克网盘授权地址无效"))?;
        let (authority, path_query) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let host = authority.split(':').next().unwrap_or_default();
        let path = path_query.split('?').next().unwrap_or_default();
        if host != "pan.quark.cn" || path != "/open/v1/oauth/agent" {
            return Err(SyncError::new("夸克网盘授权地址无效"));
        }
        Ok(())
    }

    /// 轮询授权结果；用户还未确认时返回 `Ok(None)`。
    pub fn poll(session: &Session) -> Result<Option<String>> {
        let data = api(
            "GET",
            "/agent/v1/oauth/get_aac_by_pagecode",
            &[("page_code", &session.page_code)],
            None,
        )?;
        if data.get("status").and_then(Value::as_str) != Some("success") {
            return Ok(None);
        }
        let auth_code = data
            .get("agent_auth_code")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if auth_code.is_empty() {
            return Ok(None);
        }
        let data = api(
            "GET",
            "/agent/v1/oauth/agent_auth_code",
            &[
                ("agent_auth_code", auth_code),
                ("client_device_id", &session.client_device_id),
                ("device_name", &session.device_name),
                ("agent_id", AGENT),
                ("work_dir", &session.work_dir),
            ],
            None,
        )?;
        if data
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(SyncError::new("夸克网盘授权未返回 access_token"));
        }
        let mut token = data;
        if let Some(object) = token.as_object_mut() {
            object
                .entry("client_device_id".to_owned())
                .or_insert_with(|| Value::String(session.client_device_id.clone()));
            if object
                .get("device_id")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                object.insert(
                    "device_id".to_owned(),
                    Value::String(session.device_id.clone()),
                );
            }
            let expires_at = [
                "access_token_expires_at",
                "expires_at",
                "expire_at",
                "expire_time",
            ]
            .iter()
            .find_map(|key| {
                object
                    .get(*key)
                    .and_then(Value::as_i64)
                    .filter(|v| *v > 0)
                    .map(normalize_expires)
            })
            .or_else(|| {
                object
                    .get("expires_in")
                    .and_then(Value::as_i64)
                    .or_else(|| object.get("expire_in").and_then(Value::as_i64))
                    .filter(|s| *s > 0)
                    .map(|s| now_millis() + s * 1000)
            })
            .unwrap_or_else(|| now_millis() + 7_200_000);
            object.insert(
                "access_token_expires_at".to_owned(),
                Value::from(expires_at),
            );
        }
        let encoded =
            serde_json::to_string(&token).map_err(|_| SyncError::new("夸克网盘凭据序列化失败"))?;
        normalize_login_token(SyncProvider::Quark, &encoded).map(Some)
    }

    fn normalize_expires(value: i64) -> i64 {
        if value < 100_000_000_000 {
            value * 1000
        } else {
            value
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_initial_urls() {
        assert_eq!(
            login_initial_url(SyncProvider::Ali),
            Some("https://www.alipan.com/sign/in")
        );
        assert!(login_initial_url(SyncProvider::Quark).is_none());
    }

    #[test]
    fn normalize_tokens_per_provider() {
        let ali = normalize_login_token(
            SyncProvider::Ali,
            r#""{\"access_token\":\"a\",\"refresh_token\":\"r\"}""#,
        )
        .unwrap();
        assert!(ali.contains("\"access_token\""));
        assert!(normalize_login_token(SyncProvider::Ali, "{}").is_err());

        let quark = normalize_login_token(
            SyncProvider::Quark,
            r#"{"access_token":"q","refresh_token":"r","device_id":"d"}"#,
        )
        .unwrap();
        assert!(quark.contains("\"access_token\":\"q\""));
        assert!(normalize_login_token(SyncProvider::Quark, "{}").is_err());

        assert_eq!(
            normalize_login_token(SyncProvider::Tianyi, "tok").unwrap(),
            r#"{"access_token":"tok"}"#
        );
        assert_eq!(
            normalize_login_token(SyncProvider::Tianyi, r#"{"access_token":"x"}"#).unwrap(),
            r#"{"access_token":"x"}"#
        );

        assert_eq!(
            normalize_login_token(SyncProvider::Mobile139, "Basic abc").unwrap(),
            r#"{"access_token":"Basic abc"}"#
        );
        assert!(normalize_login_token(SyncProvider::Mobile139, r#"{"access_token":"x"}"#).is_err());

        let key = "abcdefghijklmnopqrstuvwxyz012345";
        assert_eq!(
            normalize_login_token(SyncProvider::Weiyun, &format!("MCP_TOKEN=\"{key}\"")).unwrap(),
            key
        );
        assert_eq!(
            normalize_login_token(SyncProvider::Weiyun, key).unwrap(),
            key
        );
        assert!(normalize_login_token(SyncProvider::Weiyun, "short").is_err());
    }

    #[test]
    fn query_and_uuid_helpers() {
        assert_eq!(
            query_param(
                "https://h5.cloud.189.cn/main.html?x=1&accessToken=a%2Bb",
                "accessToken"
            )
            .as_deref(),
            Some("a+b")
        );
        assert_eq!(percent_decode("Basic%20abc%3D"), "Basic abc=");
        let uuid = uuid_v4();
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.as_bytes()[14], b'4');
        assert_eq!(weiyun_login_code().len(), 16);
        assert!(weiyun_login_url("abcd").ends_with("?code=abcd"));
    }
}

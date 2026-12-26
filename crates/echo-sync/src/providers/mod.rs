//! 存储渠道适配：WebDAV 两模式 + 云盘（阿里 / 夸克 / 天翼 / 移动 / 微云）+ FTP / FTPS / SMB。
//!
//! `RemoteStore` 只负责“按文件名读写一个目录里的快照”，合并语义统一由
//! [`crate::exchange`] 提供；每个渠道内部负责认证、令牌刷新、目录解析与覆盖策略。

pub mod ali;
pub mod ftp;
pub mod mobile139;
pub mod quark;
pub mod smb;
pub mod tianyi;
pub mod weiyun;

use echo_core::config::{Sync as SyncSettings, SyncProvider};

use crate::error::{Result, SyncError};
use crate::store::Credentials;
use crate::webdav::{RemoteStore, WebDavClient};

/// 按渠道创建设置对应的远端存储。
pub fn create_store(settings: &SyncSettings, creds: &Credentials) -> Result<Box<dyn RemoteStore>> {
    match settings.provider {
        SyncProvider::WebDav => Ok(Box::new(WebDavClient::new(
            &settings.endpoint,
            &creds.username,
            &creds.password,
            settings.allow_insecure_tls,
            false,
        )?)),
        SyncProvider::WebDavCompat => Ok(Box::new(WebDavClient::new(
            &settings.endpoint,
            &creds.username,
            &creds.password,
            settings.allow_insecure_tls,
            true,
        )?)),
        SyncProvider::Ali => Ok(Box::new(ali::AliStore::new(settings, creds)?)),
        SyncProvider::Quark => Ok(Box::new(quark::QuarkStore::new(settings, creds)?)),
        SyncProvider::Tianyi => Ok(Box::new(tianyi::TianyiStore::new(settings, creds)?)),
        SyncProvider::Mobile139 => Ok(Box::new(mobile139::MobileStore::new(settings, creds)?)),
        SyncProvider::Weiyun => Ok(Box::new(weiyun::WeiyunStore::new(settings, creds)?)),
        SyncProvider::Ftp | SyncProvider::Ftps => {
            Ok(Box::new(ftp::FtpStore::new(settings, creds)?))
        }
        SyncProvider::Smb => Ok(Box::new(smb::SmbStore::new(settings, creds)?)),
    }
}

/// 云盘同步目录名：空时使用默认目录名。
pub(crate) fn sync_folder(settings: &SyncSettings) -> String {
    let name = settings.directory.trim();
    if name.is_empty() {
        "Echo-云同步".to_owned()
    } else {
        name.trim_matches('/').to_owned()
    }
}

pub(crate) fn require_slot_name(name: &str) -> Result<()> {
    if crate::document::is_slot_name(name) {
        Ok(())
    } else {
        Err(SyncError::new("同步文件名无效"))
    }
}

pub(crate) fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut i = 0;
    while i < clean.len() {
        if clean[i] == b'=' {
            break;
        }
        if i + 1 >= clean.len() {
            return Err(SyncError::new("Base64 数据无效"));
        }
        let a = val(clean[i]).ok_or_else(|| SyncError::new("Base64 数据无效"))?;
        let b = val(clean[i + 1]).ok_or_else(|| SyncError::new("Base64 数据无效"))?;
        out.push((a << 2) | (b >> 4));
        if i + 2 < clean.len() && clean[i + 2] != b'=' {
            let c = val(clean[i + 2]).ok_or_else(|| SyncError::new("Base64 数据无效"))?;
            out.push((b << 4) | (c >> 2));
            if i + 3 < clean.len() && clean[i + 3] != b'=' {
                let d = val(clean[i + 3]).ok_or_else(|| SyncError::new("Base64 数据无效"))?;
                out.push((c << 6) | d);
            }
        }
        i += 4;
    }
    Ok(out)
}

pub(crate) fn base64_encode(input: &[u8]) -> String {
    crate::webdav::base64_encode_pub(input)
}

pub(crate) fn bytes(text: &str) -> Vec<u8> {
    text.bytes().collect()
}

pub(crate) fn sha256_text(text: &str) -> String {
    crate::json::sha256_hex(&bytes(text))
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn md5_bytes(input: &[u8]) -> Vec<u8> {
    use md5::Digest as _;
    md5::Md5::digest(input).to_vec()
}

pub(crate) fn md5_hex(input: &[u8]) -> String {
    hex_lower(&md5_bytes(input))
}

pub(crate) fn sha1_hex(input: &[u8]) -> String {
    use sha1::Digest as _;
    let digest = sha1::Sha1::digest(input);
    hex_lower(&digest)
}

pub(crate) fn hmac_sha1(key: &[u8], data: &[u8]) -> Vec<u8> {
    use hmac::Mac as _;
    let mut mac = hmac::Hmac::<sha1::Sha1>::new_from_slice(key).expect("HMAC any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// AES-128-ECB + PKCS#5 padding（只用于天翼上传参数加密）。
pub(crate) fn aes128_ecb_encrypt(key: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    use aes::cipher::{BlockEncrypt, KeyInit};
    let cipher = aes::Aes128::new(key.into());
    let mut data = plain.to_vec();
    let pad = 16 - (data.len() % 16);
    data.extend(std::iter::repeat_n(pad as u8, pad));
    for chunk in data.chunks_exact_mut(16) {
        let block = aes::Block::from_mut_slice(chunk);
        cipher.encrypt_block(block);
    }
    data
}

struct SimpleRng(u64);
impl rand_core::RngCore for SimpleRng {
    fn next_u32(&mut self) -> u32 {
        self.next_u64() as u32
    }
    fn next_u64(&mut self) -> u64 {
        // splitmix64，足够用于 PKCS#1 v1.5 填充的随机非零字节。
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(8) {
            let n = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&n[..chunk.len()]);
        }
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> std::result::Result<(), rand_core::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}
impl rand_core::CryptoRng for SimpleRng {}

/// 用 X.509 SubjectPublicKeyInfo（PEM 或 Base64 DER）做 RSA PKCS#1 v1.5 公钥加密。
pub(crate) fn rsa_pkcs1_encrypt(public_key: &str, data: &[u8]) -> Result<Vec<u8>> {
    use rsa::pkcs8::DecodePublicKey;
    use rsa::{Pkcs1v15Encrypt, RsaPublicKey};
    let cleaned: String = public_key
        .replace("-----BEGIN PUBLIC KEY-----", "")
        .replace("-----END PUBLIC KEY-----", "")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let der = base64_decode(&cleaned)?;
    let key = RsaPublicKey::from_public_key_der(&der)
        .map_err(|_| SyncError::new("云盘返回的公钥无效"))?;
    let mut rng = SimpleRng(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64 | 1),
    );
    key.encrypt(&mut rng, Pkcs1v15Encrypt, data)
        .map_err(|_| SyncError::new("云盘上传加密失败"))
}

/// 刷新后的凭据：保持 username 不变，替换 password。
pub(crate) fn rotated_credentials(base: &Credentials, password: String) -> Credentials {
    Credentials {
        username: base.username.clone(),
        password,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crypto_primitives_match_known_vectors() {
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        // RFC 2202 HMAC-SHA1 test case 2
        assert_eq!(
            hex_lower(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        // AES-128 ECB 已知向量（NIST）：第一块输出应与标准文档一致
        let key: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let plain: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let encrypted = aes128_ecb_encrypt(&key, &plain);
        assert_eq!(encrypted.len(), 32);
        assert_eq!(
            hex_lower(&encrypted[..16]),
            "69c4e0d86a7b0430d8cdb78070b4c55a"
        );
        let encoded = base64_encode(b"user:pass");
        assert_eq!(base64_decode(&encoded).unwrap(), b"user:pass");
        assert!(base64_decode("not base64 !!!").is_err());
    }
}

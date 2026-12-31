//! 导出文件口令加密：Argon2id 派生密钥 + AES-256-GCM，JSON 封装。
//!
//! 输出 JSON 结构：
//! `{"version":2,"kdf":"argon2id","salt":"<hex>","nonce":"<hex>","ciphertext":"<hex>"}`
//! 其中 ciphertext 为 AES-GCM 密文与认证标签拼接后的 hex 文本，任何篡改/错误口令都会解密失败。

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::Argon2;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const EXPORT_VERSION: u32 = 2;
const KDF_ARGON2ID: &str = "argon2id";
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
/// 关联数据：绑定封装格式版本，防止元数据被替换。
const EXPORT_AAD: &[u8] = b"jokershell:export:v2";

#[derive(Debug, Serialize, Deserialize)]
struct ExportEnvelope {
    version: u32,
    kdf: String,
    salt: String,
    nonce: String,
    ciphertext: String,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn hex_decode(text: &str) -> Result<Vec<u8>, String> {
    if text.len() % 2 != 0 || !text.is_ascii() {
        return Err("导出密文十六进制长度错误或含非 ASCII 字符".to_string());
    }
    let invalid = || "导出密文含非法十六进制字符".to_string();
    text.as_bytes()
        .chunks_exact(2)
        .map(|chunk| {
            let hi = (chunk[0] as char).to_digit(16).ok_or_else(invalid)?;
            let lo = (chunk[1] as char).to_digit(16).ok_or_else(invalid)?;
            Ok(((hi << 4) | lo) as u8)
        })
        .collect()
}

fn derive_key(passphrase: &str, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, String> {
    let mut key = Zeroizing::new([0u8; 32]);
    Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut *key)
        .map_err(|e| format!("口令派生密钥失败: {e}"))?;
    Ok(key)
}

/// 用口令加密导出 JSON 文本，返回带盐/nonce/密文的 JSON 字符串。
pub fn encrypt_export_json(passphrase: &str, plaintext: &str) -> Result<String, String> {
    let salt: [u8; SALT_LEN] = rand::random();
    let nonce: [u8; NONCE_LEN] = rand::random();
    let key = derive_key(passphrase, &salt)?;
    let cipher =
        Aes256Gcm::new_from_slice(&*key).map_err(|e| format!("初始化导出加密失败: {e}"))?;
    let sealed = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: plaintext.as_bytes(),
                aad: EXPORT_AAD,
            },
        )
        .map_err(|_| "加密导出数据失败".to_string())?;
    let envelope = ExportEnvelope {
        version: EXPORT_VERSION,
        kdf: KDF_ARGON2ID.to_string(),
        salt: hex_encode(&salt),
        nonce: hex_encode(&nonce),
        ciphertext: hex_encode(&sealed),
    };
    serde_json::to_string(&envelope).map_err(|e| format!("序列化导出密文失败: {e}"))
}

/// 用口令解密 [`encrypt_export_json`] 的输出；口令错误或数据被篡改返回错误。
pub fn decrypt_export_json(passphrase: &str, data: &str) -> Result<String, String> {
    let envelope: ExportEnvelope =
        serde_json::from_str(data).map_err(|e| format!("解析导出密文失败: {e}"))?;
    if envelope.version != EXPORT_VERSION {
        return Err(format!("不支持的导出密文版本: {}", envelope.version));
    }
    if !envelope.kdf.eq_ignore_ascii_case(KDF_ARGON2ID) {
        return Err(format!("不支持的密钥派生算法: {}", envelope.kdf));
    }
    let salt = hex_decode(&envelope.salt)?;
    let nonce_bytes = hex_decode(&envelope.nonce)?;
    let ciphertext = hex_decode(&envelope.ciphertext)?;
    if salt.len() != SALT_LEN {
        return Err("导出密文盐长度错误".to_string());
    }
    let nonce: [u8; NONCE_LEN] = nonce_bytes
        .as_slice()
        .try_into()
        .map_err(|_| "导出密文 nonce 长度错误".to_string())?;
    if ciphertext.len() < TAG_LEN {
        return Err("导出密文格式错误".to_string());
    }
    let key = derive_key(passphrase, &salt)?;
    let cipher =
        Aes256Gcm::new_from_slice(&*key).map_err(|e| format!("初始化导出解密失败: {e}"))?;
    let plain = cipher
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &ciphertext,
                aad: EXPORT_AAD,
            },
        )
        .map_err(|_| "导出文件解密失败：口令错误或数据已损坏".to_string())?;
    String::from_utf8(plain).map_err(|_| "导出文件内容不是有效 UTF-8".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_roundtrip_and_no_plaintext_substring() {
        let plaintext = r#"{"profiles":[{"host":"prod","password":"super-secret-password"}]}"#;
        let enc = encrypt_export_json("correct-horse-battery", plaintext).unwrap();
        assert!(!enc.contains("super-secret-password"));
        assert!(!enc.contains("prod"));
        let value: serde_json::Value = serde_json::from_str(&enc).unwrap();
        assert_eq!(value["version"], 2);
        assert_eq!(value["kdf"], "argon2id");
        assert!(value["salt"].as_str().unwrap().len() == 32);
        assert!(value["nonce"].as_str().unwrap().len() == 24);
        assert!(!value["ciphertext"].as_str().unwrap().is_empty());

        let dec = decrypt_export_json("correct-horse-battery", &enc).unwrap();
        assert_eq!(dec, plaintext);
    }

    #[test]
    fn export_rejects_wrong_passphrase_and_corruption() {
        let enc = encrypt_export_json("passphrase-one", "{\"a\":1}").unwrap();
        assert!(decrypt_export_json("passphrase-two", &enc).is_err());

        // 篡改密文（GCM 认证失败）。
        let mut value: serde_json::Value = serde_json::from_str(&enc).unwrap();
        let ct = value["ciphertext"].as_str().unwrap().to_string();
        let mut chars: Vec<char> = ct.chars().collect();
        chars[0] = if chars[0] == '0' { '1' } else { '0' };
        value["ciphertext"] = serde_json::Value::String(chars.into_iter().collect());
        let tampered = serde_json::to_string(&value).unwrap();
        assert!(decrypt_export_json("passphrase-one", &tampered).is_err());

        // 损坏 JSON / 错误版本。
        assert!(decrypt_export_json("passphrase-one", "not json").is_err());
        let mut value: serde_json::Value = serde_json::from_str(&enc).unwrap();
        value["version"] = serde_json::Value::from(1);
        let wrong_version = serde_json::to_string(&value).unwrap();
        assert!(decrypt_export_json("passphrase-one", &wrong_version).is_err());
    }
}

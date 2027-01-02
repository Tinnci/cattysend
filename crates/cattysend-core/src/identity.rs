//! 设备身份持久化
//!
//! CatShare / 互传联盟协议里，对端设备用两个东西来识别一台机器：
//! - BLE 广播里的 2 字节 sender id（`random_data`）
//! - GATT STATUS 特征里的 ECDH P-256 公钥（`DeviceInfo.key`）
//!
//! 如果每次启动/每次进入收发模式都随机生成，手机就会把本机当成一台陌生设备，
//! 每次都要求重新配对。本模块把两者保存到 `~/.local/share/cattysend/identity.json`
//! （Unix 下权限 0600），使设备身份跨进程、跨重试保持稳定。

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose};
use log::{info, warn};
use p256::SecretKey;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 持久化的设备身份
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceIdentity {
    /// 4 位小写十六进制字符串，对应 BLE 广播里的 2 字节 sender id
    pub sender_id: String,
    /// PKCS#8 DER 编码的 P-256 私钥（Base64）
    pub secret_key_pkcs8: String,
}

impl DeviceIdentity {
    /// 身份文件默认路径：`~/.local/share/cattysend/identity.json`
    ///
    /// 身份属于设备状态而非用户配置，因此放在 `data_local_dir()`（XDG_DATA_HOME）下。
    pub fn path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("cattysend")
            .join("identity.json")
    }

    /// 从默认路径加载身份；不存在则生成新的并落盘。
    pub fn load_or_create() -> Result<Self> {
        Self::load_or_create_at(&Self::path())
    }

    /// 从指定路径加载身份；不存在或损坏则重新生成并覆盖保存。
    pub fn load_or_create_at(path: &Path) -> Result<Self> {
        if path.exists() {
            match Self::load_from(path) {
                Ok(identity) => {
                    info!(
                        "已加载持久化设备身份: {:?} (sender_id={})",
                        path, identity.sender_id
                    );
                    return Ok(identity);
                }
                Err(e) => {
                    warn!("设备身份文件 {:?} 无效（{}），将重新生成", path, e);
                }
            }
        }

        let identity = Self::generate()?;
        identity.save_to(path)?;
        info!(
            "已生成新的设备身份并保存到 {:?} (sender_id={})",
            path, identity.sender_id
        );
        Ok(identity)
    }

    /// 生成一份全新的身份（随机 P-256 私钥 + 随机 2 字节 sender id）
    pub fn generate() -> Result<Self> {
        let secret_key = SecretKey::random(&mut rand::rngs::OsRng);
        let der = secret_key
            .to_pkcs8_der()
            .map_err(|e| anyhow!("Failed to encode secret key as PKCS#8: {}", e))?;
        let mut random_data = [0u8; 2];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut random_data);
        let sender_id = format!("{:02x}{:02x}", random_data[0], random_data[1]);

        Ok(Self {
            sender_id,
            secret_key_pkcs8: general_purpose::STANDARD.encode(der.as_bytes()),
        })
    }

    /// 解析出私钥
    pub fn secret_key(&self) -> Result<SecretKey> {
        let der = general_purpose::STANDARD
            .decode(&self.secret_key_pkcs8)
            .context("private key is not valid base64")?;
        SecretKey::from_pkcs8_der(&der)
            .map_err(|e| anyhow!("Failed to parse PKCS#8 secret key: {}", e))
    }

    /// 2 字节 sender id（与 BLE 广播里的保持一致）
    pub fn sender_id_bytes(&self) -> Result<[u8; 2]> {
        let bytes = self.sender_id.as_bytes();
        if bytes.len() != 4 || !bytes.iter().all(|c| c.is_ascii_hexdigit()) {
            bail!("invalid sender_id (expect 4 hex chars): {}", self.sender_id);
        }
        let hi = u8::from_str_radix(&self.sender_id[0..2], 16)?;
        let lo = u8::from_str_radix(&self.sender_id[2..4], 16)?;
        Ok([hi, lo])
    }

    fn load_from(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)?;
        let identity: Self = serde_json::from_str(&content)?;
        // 校验字段有效，避免把损坏的身份带去握手
        identity.sender_id_bytes()?;
        identity.secret_key()?;
        Ok(identity)
    }

    /// 保存身份（先写临时文件再原子替换，Unix 下权限 0600）
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        write_private(&tmp, content.as_bytes())?;
        fs::rename(&tmp, path).with_context(|| format!("Failed to replace {:?}", path))?;
        Ok(())
    }
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_identity_path(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "cattysend-identity-test-{}-{}.json",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn generated_identity_roundtrips() {
        let id = DeviceIdentity::generate().unwrap();
        assert_eq!(id.sender_id.len(), 4);
        let bytes = id.sender_id_bytes().unwrap();
        assert_eq!(format!("{:02x}{:02x}", bytes[0], bytes[1]), id.sender_id);
        assert!(id.secret_key().is_ok());
    }

    #[test]
    fn identity_survives_reload() {
        let path = temp_identity_path("reload");
        let first = DeviceIdentity::load_or_create_at(&path).unwrap();
        let second = DeviceIdentity::load_or_create_at(&path).unwrap();
        assert_eq!(first, second);

        // 第二次加载必须与磁盘内容一致
        let on_disk: DeviceIdentity =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(first, on_disk);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn corrupted_identity_is_regenerated_and_rewritten() {
        let path = temp_identity_path("corrupt");
        fs::write(&path, b"not-json").unwrap();
        let id = DeviceIdentity::load_or_create_at(&path).unwrap();
        // 损坏文件应被新的有效身份覆盖，再次加载保持稳定
        let reloaded = DeviceIdentity::load_or_create_at(&path).unwrap();
        assert_eq!(id, reloaded);
        let _ = fs::remove_file(&path);
    }
}

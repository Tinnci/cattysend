//! GATT Server - 接收端 BLE 广播和服务
//!
//! 提供与 CatShare (Android) 兼容的 BLE GATT 服务器实现。
//!
//! # 功能
//!
//! - 发布 BLE 广播（与 CatShare 广播格式兼容）
//! - 提供 GATT 服务包含 STATUS 和 P2P 特征
//! - 处理发送端的 P2P 信息写入
//!
//! # 广播数据格式
//!
//! CatShare 兼容的广播包含：
//! - Service UUID: `00003331-0000-1000-8000-008123456789`
//! - Service Data (0x01FF): 6 字节身份数据
//! - Scan Response (0xFFFF): 27 字节，包含设备名称和协议版本

use log::{debug, error, info, trace};

use crate::ble::{
    ADV_SERVICE_UUID, DeviceInfo, MAIN_SERVICE_UUID, P2P_CHAR_UUID, STATUS_CHAR_UUID,
};
use crate::config::{AppSettings, BrandId};
use crate::crypto::BleSecurityPersistent;
use crate::wifi::P2pInfo;
use bluer::{
    adv::Advertisement,
    gatt::local::{
        Application, Characteristic, CharacteristicRead, CharacteristicWrite,
        CharacteristicWriteMethod, ReqError, Service,
    },
};
use futures_util::FutureExt;
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};

/// 从随机数据生成 sender ID
fn sender_id_from_random_data(random_data: &[u8; 2]) -> String {
    format!("{:02x}{:02x}", random_data[0], random_data[1])
}

/// P2P 信息接收事件
#[derive(Debug, Clone)]
pub struct P2pReceiveEvent {
    pub p2p_info: P2pInfo,
    pub sender_public_key: Option<String>,
}

/// GATT Server 状态
pub struct GattServerState {
    pub device_info: DeviceInfo,
    pub device_info_bytes: Vec<u8>,
}

impl GattServerState {
    pub fn new(mac_address: String, public_key: String) -> anyhow::Result<Self> {
        let device_info = DeviceInfo::new(public_key, mac_address);
        let device_info_bytes = serde_json::to_vec(&device_info)?;

        Ok(Self {
            device_info,
            device_info_bytes,
        })
    }

    pub fn update_mac(&mut self, mac: String) -> anyhow::Result<()> {
        self.device_info.mac = mac;
        self.device_info_bytes = serde_json::to_vec(&self.device_info)?;
        Ok(())
    }
}

/// GATT Server
pub struct GattServer {
    state: Arc<Mutex<GattServerState>>,
    p2p_tx: mpsc::Sender<P2pReceiveEvent>,
    p2p_rx: Option<mpsc::Receiver<P2pReceiveEvent>>,
    /// 随机数据 (2 bytes)，用于 sender ID 和广播身份
    random_data: [u8; 2],
    sender_id: String,
    device_name: String,
    security: Option<Arc<BleSecurityPersistent>>,
    /// 厂商 ID
    brand_id: BrandId,
    /// 是否支持 5GHz
    supports_5ghz: bool,
}

impl GattServer {
    /// 创建新的 GATT Server
    pub fn new(
        mac_address: String,
        device_name: String,
        public_key: String,
    ) -> anyhow::Result<Self> {
        let state = GattServerState::new(mac_address, public_key)?;

        let (p2p_tx, p2p_rx) = mpsc::channel(16);
        // 生成随机数据 (2 bytes)，在整个 GATT Server 生命周期内保持不变
        let random_data: [u8; 2] = rand::random();
        let sender_id = sender_id_from_random_data(&random_data);

        Ok(Self {
            state: Arc::new(Mutex::new(state)),
            p2p_tx,
            p2p_rx: Some(p2p_rx),
            random_data,
            sender_id,
            device_name,
            security: None,
            brand_id: BrandId::Linux,
            supports_5ghz: true,
        })
    }

    /// 从 AppSettings 创建 GattServer
    pub fn from_settings(
        mac_address: String,
        public_key: String,
        settings: &AppSettings,
    ) -> anyhow::Result<Self> {
        let mut server = Self::new(mac_address, settings.device_name.clone(), public_key)?;
        server.brand_id = settings.brand_id;
        server.supports_5ghz = settings.supports_5ghz;
        Ok(server)
    }

    /// 设置固定的 sender ID（2 字节），用于让对端把本机识别为同一设备
    ///
    /// 默认构造时会随机生成，只适合一次性会话；正式路径应由持久化身份传入。
    pub fn with_sender_id(mut self, random_data: [u8; 2]) -> Self {
        self.random_data = random_data;
        self.sender_id = sender_id_from_random_data(&random_data);
        self
    }

    /// 设置安全上下文，用于自动解密 P2P 信息
    pub fn with_security(mut self, security: Arc<BleSecurityPersistent>) -> Self {
        self.security = Some(security);
        self
    }

    /// 设置厂商 ID
    pub fn with_brand(mut self, brand_id: BrandId) -> Self {
        self.brand_id = brand_id;
        self
    }

    /// 设置 5GHz 支持
    pub fn with_5ghz_support(mut self, supports_5ghz: bool) -> Self {
        self.supports_5ghz = supports_5ghz;
        self
    }

    /// 获取 sender ID
    pub fn sender_id(&self) -> &str {
        &self.sender_id
    }

    /// 获取 P2P 信息接收通道
    pub fn take_p2p_receiver(&mut self) -> Option<mpsc::Receiver<P2pReceiveEvent>> {
        self.p2p_rx.take()
    }

    /// 启动 GATT 服务
    pub async fn start(&self) -> anyhow::Result<GattServerHandle> {
        debug!("Initializing BLE session...");
        let session = bluer::Session::new().await?;

        debug!("Getting default adapter...");
        let adapter = session.default_adapter().await?;

        let adapter_name = adapter.name().to_string();
        debug!("Powering on adapter: {}", adapter_name);
        adapter.set_powered(true).await?;

        let state = self.state.clone();
        let p2p_tx = self.p2p_tx.clone();

        // STATUS 特征 - 只读，返回 DeviceInfo JSON
        let state_for_read = state.clone();
        let status_char = Characteristic {
            uuid: STATUS_CHAR_UUID,
            read: Some(CharacteristicRead {
                read: true,
                fun: Box::new(move |req| {
                    let state = state_for_read.clone();
                    async move {
                        let s = state.lock().await;
                        let offset = req.offset as usize;
                        debug!(
                            "STATUS characteristic read: offset={}, data_len={}",
                            offset,
                            s.device_info_bytes.len()
                        );
                        if offset >= s.device_info_bytes.len() {
                            return Ok(vec![]);
                        }
                        Ok(s.device_info_bytes[offset..].to_vec())
                    }
                    .boxed()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        // P2P 特征 - 可写，接收 P2pInfo JSON
        let p2p_tx_clone = p2p_tx.clone();
        let security_clone = self.security.clone();
        let p2p_char = Characteristic {
            uuid: P2P_CHAR_UUID,
            write: Some(CharacteristicWrite {
                write: true,
                write_without_response: true,
                method: CharacteristicWriteMethod::Fun(Box::new(move |data, _req| {
                    let p2p_tx = p2p_tx_clone.clone();
                    let security = security_clone.clone();
                    async move {
                        match process_p2p_write(&data, security.as_deref()) {
                            Ok(event) => {
                                let _ = p2p_tx.send(event).await;
                                Ok(())
                            }
                            Err(e) => {
                                error!("Failed to process P2P write: {}", e);
                                Err(ReqError::Failed)
                            }
                        }
                    }
                    .boxed()
                })),
                ..Default::default()
            }),
            ..Default::default()
        };

        // 创建 GATT 应用
        let app = Application {
            services: vec![Service {
                uuid: MAIN_SERVICE_UUID,
                primary: true,
                characteristics: vec![status_char, p2p_char],
                ..Default::default()
            }],
            ..Default::default()
        };

        debug!(
            "Registering GATT application with service_uuid={}",
            MAIN_SERVICE_UUID
        );
        let _app_handle = adapter.serve_gatt_application(app).await?;
        debug!("GATT application registered successfully");

        // 构造 Legacy BLE 广播
        // 关键: secondary_channel: None 强制使用 Legacy Advertising PDUs
        let random_data = self.random_data;

        let mut service_uuids = BTreeSet::new();
        service_uuids.insert(ADV_SERVICE_UUID);

        // ========== 主广播包数据 (31 bytes max) ==========
        // 构造身份数据 (Service Data, 约 10 bytes)
        let flag_5ghz: u8 = if self.supports_5ghz { 0x01 } else { 0x00 };
        let brand = self.brand_id.id();
        let capability_short = ((flag_5ghz as u16) << 8) | (brand as u16);
        let ident_uuid = uuid::Uuid::from_u128(
            ((capability_short as u128) << 96) | 0x0000_1000_8000_0080_5f9b_34fb_u128,
        );

        let mut ident_payload = vec![0u8; 6];
        ident_payload[0] = random_data[0];
        ident_payload[1] = random_data[1];

        let mut service_data = std::collections::BTreeMap::new();
        service_data.insert(ident_uuid, ident_payload);

        // ========== 扫描响应包数据 (31 bytes max) ==========
        // 构造 Name Service Data (27 bytes)
        // CatShare 格式:
        //   Byte 0-7:   协议头 (固定为 0)
        //   Byte 8-9:   Sender ID (与 random_data 相同)
        //   Byte 10-25: 设备名 (UTF-8, 最多 16 字节, null 填充)
        //   Byte 26:    协议尾 (0)
        let mut name_payload = vec![0u8; 27];
        // 设置 Sender ID (byte 8-9)
        name_payload[8] = random_data[0];
        name_payload[9] = random_data[1];
        // 设置设备名 (byte 10-25, 最多 16 字节)
        let name_bytes = self.device_name.as_bytes();
        let name_len = name_bytes.len().min(16);
        name_payload[10..10 + name_len].copy_from_slice(&name_bytes[..name_len]);
        // 如果名字被截断，添加 tab 字符标记 (CatShare 会显示 "...")
        if name_bytes.len() > 16 {
            name_payload[25] = b'\t';
        }

        // Name Service Data 使用 UUID 0xFFFF (标准蓝牙基底)
        let name_uuid = uuid::Uuid::from_u128(0x0000_ffff_0000_1000_8000_0080_5f9b_34fb_u128);
        let mut scan_response_service_data = std::collections::BTreeMap::new();
        scan_response_service_data.insert(name_uuid, name_payload);

        let adv = Advertisement {
            advertisement_type: bluer::adv::Type::Peripheral,
            service_uuids,
            service_data,
            // ⭐ 使用 scan_response_service_data 而不是 local_name
            // 这需要 BlueZ experimental 功能 (Experimental = true in /etc/bluetooth/main.conf)
            scan_response_service_data,
            // 不再使用 local_name，因为 CatShare 不读取它
            // local_name: Some(self.device_name.clone()),
            discoverable: Some(true),
            // 关键: secondary_channel: None 强制 Legacy Advertising
            // 不设置辅助信道 = 使用主信道 = Legacy PDUs
            secondary_channel: None,
            ..Default::default()
        };

        debug!(
            "Starting Legacy BLE advertisement: service={}, ident=0x{:04x}, name='{}'",
            ADV_SERVICE_UUID, capability_short, self.device_name
        );
        let adv_handle = adapter.advertise(adv).await?;
        debug!("Legacy BLE advertisement started successfully");

        info!(
            "GATT Server started, sender_id={}, device_name='{}'",
            self.sender_id, self.device_name
        );

        Ok(GattServerHandle {
            _adv_handle: adv_handle,
            _app_handle,
            _session: session,
        })
    }
}

/// 处理 P2P 特征写入
///
/// 如果提供 security 且 P2pInfo 包含发送端公钥 (key 字段)，则自动解密 SSID/PSK/MAC 字段。
fn process_p2p_write(
    data: &[u8],
    security: Option<&BleSecurityPersistent>,
) -> anyhow::Result<P2pReceiveEvent> {
    let json_str = std::str::from_utf8(data)?;
    let mut p2p_info: P2pInfo = serde_json::from_str(json_str)?;

    let is_encrypted = p2p_info.key.is_some();
    let sender_public_key = p2p_info.key.clone();

    if let (Some(sender_key), Some(sec)) = (&sender_public_key, security) {
        debug!("Sender provided public key, decrypting P2P info...");
        match sec.derive_session_key(sender_key) {
            Ok(cipher) => {
                p2p_info.ssid = cipher.decrypt(&p2p_info.ssid).unwrap_or(p2p_info.ssid);
                p2p_info.psk = cipher.decrypt(&p2p_info.psk).unwrap_or(p2p_info.psk);
                p2p_info.mac = cipher.decrypt(&p2p_info.mac).unwrap_or(p2p_info.mac);
                p2p_info.key = None; // 表示已解密
                info!("Successfully decrypted P2P info");
            }
            Err(e) => {
                error!("Failed to derive session key: {}", e);
            }
        }
    }

    info!(
        "Received P2P info from sender, ssid='{}', port={}, decrypted={}",
        p2p_info.ssid,
        p2p_info.port,
        is_encrypted && p2p_info.key.is_none()
    );
    trace!("Full P2P info: {:?}", p2p_info);

    Ok(P2pReceiveEvent {
        p2p_info,
        sender_public_key,
    })
}

/// GATT Server Handle - 保持服务运行
pub struct GattServerHandle {
    _adv_handle: bluer::adv::AdvertisementHandle,
    _app_handle: bluer::gatt::local::ApplicationHandle,
    _session: bluer::Session,
}

impl GattServerHandle {
    /// 等待服务关闭信号
    pub async fn wait_for_shutdown(&self) {
        // 永远等待，直到被 drop
        std::future::pending::<()>().await;
    }
}

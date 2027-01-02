//! HTTP/HTTPS 接收客户端
//!
//! 与 CatShare 兼容的文件接收客户端。
//!
//! # 功能
//!
//! - 连接发送端的 HTTPS WebSocket
//! - 协商版本和处理发送请求
//! - 下载 ZIP 文件并解压
//!
//! # 安全性
//!
//! - 使用 HTTPS 传输（跳过证书验证，因为发送端使用自签名证书）
//! - WebSocket 协议用于状态同步

use log::{debug, error, info, warn};

use crate::transfer::protocol::{SendRequest, WsMessage};
use futures_util::{SinkExt, StreamExt};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tokio::fs::{File, create_dir_all};
use tokio::io::AsyncWriteExt;
use tokio_tungstenite::tungstenite::Message;

/// 接收事件回调
pub trait ReceiverCallback: Send + Sync {
    /// 收到发送请求，返回是否接受
    fn on_send_request(&self, request: &SendRequest) -> bool;

    /// 进度更新
    fn on_progress(&self, received: u64, total: u64);

    /// 接收完成
    fn on_complete(&self, files: Vec<PathBuf>);

    /// 接收失败
    fn on_error(&self, error: String);
}

/// 文件接收客户端
pub struct ReceiverClient {
    host: String,
    port: u16,
    output_dir: PathBuf,
}

impl ReceiverClient {
    pub fn new(host: &str, port: u16, output_dir: PathBuf) -> Self {
        Self {
            host: host.to_string(),
            port,
            output_dir,
        }
    }

    /// 开始接收
    pub async fn start<C: ReceiverCallback>(&self, callback: &C) -> anyhow::Result<Vec<PathBuf>> {
        // 创建输出目录
        create_dir_all(&self.output_dir).await?;

        // 连接 WebSocket (不验证证书)
        let ws_url = format!("wss://{}:{}/websocket", self.host, self.port);
        info!("Connecting to WebSocket: {}", ws_url);

        // 使用不验证证书的 TLS 配置
        let connector = native_tls::TlsConnector::builder()
            .danger_accept_invalid_certs(true)
            .build()?;
        let connector = tokio_native_tls::TlsConnector::from(connector);

        // 建立 TCP 连接
        let tcp_stream =
            tokio::net::TcpStream::connect(format!("{}:{}", self.host, self.port)).await?;

        // TLS 握手
        let tls_stream = connector.connect(&self.host, tcp_stream).await?;

        // WebSocket 握手
        let (ws_stream, _) = tokio_tungstenite::client_async(&ws_url, tls_stream).await?;

        let (mut write, mut read) = ws_stream.split();

        let mut msg_id: u32 = 0;
        let mut task_id: Option<String> = None;
        let mut total_size: u64 = 0;

        // 消息循环
        while let Some(msg) = read.next().await {
            let msg = match msg {
                Ok(Message::Text(text)) => text.to_string(),
                Ok(Message::Close(_)) => break,
                Err(e) => {
                    callback.on_error(format!("WebSocket error: {}", e));
                    return Err(e.into());
                }
                _ => continue,
            };

            let ws_msg = match WsMessage::parse(&msg) {
                Some(m) => m,
                None => {
                    warn!("Invalid WebSocket message: {}", msg);
                    continue;
                }
            };

            debug!(
                "WS received: type={}, name={}",
                ws_msg.msg_type, ws_msg.name
            );

            match ws_msg.name.as_str() {
                "versionNegotiation" => {
                    // 版本协商
                    let ack = WsMessage::ack(
                        ws_msg.id,
                        "versionNegotiation",
                        Some(serde_json::json!({
                            "version": 1,
                            "threadLimit": 5
                        })),
                    );
                    write.send(Message::Text(ack.to_string())).await?;
                }

                "sendRequest" => {
                    if let Some(payload) = ws_msg.payload {
                        debug!("sendRequest payload: {}", payload);
                        let request: SendRequest = match serde_json::from_value(payload.clone()) {
                            Ok(req) => req,
                            Err(e) => {
                                error!("Failed to parse sendRequest: {}. Payload: {}", e, payload);
                                return Err(anyhow::anyhow!("Protocol error: {}", e));
                            }
                        };
                        total_size = request.total_size;

                        // 获取任务 ID
                        let req_task_id = request.get_task_id();

                        // 询问用户是否接受
                        if callback.on_send_request(&request) {
                            task_id = Some(req_task_id.clone());

                            // 发送 ACK
                            let ack = WsMessage::ack(ws_msg.id, "sendRequest", None);
                            write.send(Message::Text(ack.to_string())).await?;

                            // 开始下载
                            break;
                        } else {
                            // 拒绝
                            msg_id += 1;
                            let status = WsMessage::status(msg_id, &req_task_id, 3, "user refuse");
                            write.send(Message::Text(status.to_string())).await?;
                            return Err(anyhow::anyhow!("User rejected transfer"));
                        }
                    }
                }

                _ => {
                    // 发送 ACK
                    let ack = WsMessage::ack(ws_msg.id, &ws_msg.name, None);
                    write.send(Message::Text(ack.to_string())).await?;
                }
            }
        }

        // 下载文件
        let task_id = task_id.ok_or_else(|| anyhow::anyhow!("No task ID received"))?;
        let download_url = format!(
            "https://{}:{}/download?taskId={}",
            self.host, self.port, task_id
        );

        info!("Downloading file from: {}", download_url);

        // 使用不验证证书的 HTTP 客户端
        let client = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()?;

        let mut response = client.get(&download_url).send().await?;
        if !response.status().is_success() {
            return Err(anyhow::anyhow!(
                "Download failed: HTTP {}",
                response.status()
            ));
        }

        // 流式写入下载目录内的隐藏临时文件（不把整个 ZIP 读进内存）。
        // 放在下载目录而非 /tmp 或 ~/.cache：/tmp 常是 tmpfs（会占内存），
        // 放同一目录还能避免跨文件系统搬移，传输过程直接落在目标磁盘上。
        let temp_path = temp_zip_path(&self.output_dir, "incoming");
        let download_result: anyhow::Result<()> = async {
            let mut file = File::create(&temp_path).await?;
            while let Some(chunk) = response.chunk().await? {
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        if let Err(e) = download_result {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(e);
        }

        // 从磁盘流式解压 ZIP，每个文件按块写入磁盘
        let extract_result = self.extract_zip(&temp_path, callback, total_size).await;
        let _ = tokio::fs::remove_file(&temp_path).await;
        let files = extract_result?;

        // 发送完成状态
        msg_id += 1;
        let status = WsMessage::status(msg_id, &task_id, 1, "ok");
        write.send(Message::Text(status.to_string())).await?;

        callback.on_complete(files.clone());

        Ok(files)
    }

    async fn extract_zip<C: ReceiverCallback>(
        &self,
        zip_path: &Path,
        callback: &C,
        total_size: u64,
    ) -> anyhow::Result<Vec<PathBuf>> {
        let zip_path = zip_path.to_path_buf();
        let output_dir = self.output_dir.clone();
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<u64>(64);

        let mut handle = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<PathBuf>> {
            let file = std::fs::File::open(&zip_path)?;
            let mut archive = zip::ZipArchive::new(file)?;

            let mut received: u64 = 0;
            let mut files = Vec::new();
            let mut buf = vec![0u8; 256 * 1024];

            for i in 0..archive.len() {
                let mut entry = archive.by_index(i)?;
                if entry.is_dir() {
                    continue;
                }

                let name = entry.name().to_string();
                let filename = name.split('/').next_back().unwrap_or(&name).to_string();
                // 只取文件名部分，拒绝空名与 "." / ".."，避免路径穿越
                if filename.is_empty() || filename == "." || filename == ".." {
                    continue;
                }

                let output_path = output_dir.join(&filename);
                let mut out = std::fs::File::create(&output_path)?;

                loop {
                    let n = entry.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    out.write_all(&buf[..n])?;
                    received += n as u64;
                    // 接收端已关闭时忽略发送错误，避免阻塞解压
                    let _ = progress_tx.try_send(received);
                }
                out.flush()?;
                files.push(output_path);
            }

            Ok(files)
        });

        loop {
            tokio::select! {
                res = &mut handle => {
                    let files = res??;
                    while let Ok(received) = progress_rx.try_recv() {
                        callback.on_progress(received, total_size.max(received));
                    }
                    callback.on_progress(total_size, total_size.max(total_size));
                    return Ok(files);
                }
                Some(received) = progress_rx.recv() => {
                    callback.on_progress(received, total_size.max(received));
                }
            }
        }
    }
}

/// 下载目录内的隐藏临时 ZIP 文件路径（传输完成后删除）
fn temp_zip_path(dir: &Path, prefix: &str) -> PathBuf {
    dir.join(format!(
        ".cattysend-{}-{}.zip.part",
        prefix,
        uuid::Uuid::new_v4()
    ))
}

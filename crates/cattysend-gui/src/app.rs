//! 主应用组件

use dioxus::prelude::*;
use futures_util::StreamExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::components::{DeviceList, Header, ModeSelector, TransferPanel};
use crate::state::{AppMode, DiscoveredDeviceInfo, TransferStatus};
use crate::styles::GLOBAL_CSS;

use cattysend_core::{
    AppSettings, BleScanner, BrandId, ChannelScanCallback, DiscoveredDevice, LogEntry, LogLevel,
    ReceiveEvent, ReceiveOptions, Receiver, SendEvent, SendOptions, Sender, SimpleReceiveCallback,
    SimpleSendCallback,
};

/// 异步事件，用于从后台任务更新 UI
#[derive(Debug, Clone)]
enum GuiEvent {
    DeviceFound(DiscoveredDevice),
    ScanFinished,
    TransferStatusUpdate(TransferStatus),
    ReceiveStatusUpdate(ReceiveState),
    Log(LogLevel, String),
    Error(String),
}

/// 接收状态
#[derive(Debug, Clone, PartialEq)]
pub enum ReceiveState {
    Idle,
    #[expect(dead_code, reason = "接收流程中间状态，保留用于未来状态机完善")]
    Starting,
    Advertising {
        device_name: String,
    },
    #[expect(dead_code, reason = "Wi-Fi连接中间状态，保留用于未来连接状态显示")]
    Connecting {
        ssid: String,
    },
    Receiving {
        progress: f32,
        file_name: String,
    },
    Completed {
        files: Vec<PathBuf>,
    },
    Error(String),
}

/// 主应用
#[component]
pub fn App() -> Element {
    // === 核心状态 ===
    let mut mode = use_signal(|| AppMode::Home);
    let mut status = use_signal(|| TransferStatus::Idle);
    let mut devices = use_signal(Vec::<DiscoveredDeviceInfo>::new);
    let mut selected_device = use_signal(|| Option::<String>::None);
    let mut selected_files = use_signal(Vec::<PathBuf>::new);
    let mut settings = use_signal(AppSettings::load);

    // === 接收 & 日志状态 ===
    let mut receive_state = use_signal(|| ReceiveState::Idle);
    let mut logs = use_signal(Vec::<LogEntry>::new);
    let log_filter = use_signal(|| LogLevel::Info);

    // === 任务管理 ===
    let mut active_receive_task = use_signal(|| Option::<dioxus::prelude::Task>::None);
    let mut active_send_task = use_signal(|| Option::<dioxus::prelude::Task>::None);

    // === 事件处理循环 (协程) ===
    let event_handler = use_coroutine(move |mut rx: UnboundedReceiver<GuiEvent>| async move {
        while let Some(event) = rx.next().await {
            match event {
                GuiEvent::DeviceFound(device) => {
                    devices.with_mut(|devs| {
                        if !devs.iter().any(|d| d.address == device.address) {
                            devs.push(DiscoveredDeviceInfo {
                                name: device.name.clone(),
                                address: device.address.clone(),
                                rssi: device.rssi.unwrap_or(-100),
                                brand: Some(device.brand.clone()),
                                brand_id: device.brand_id,
                                sender_id: device.sender_id.clone(),
                                supports_5ghz: device.supports_5ghz,
                            });
                        }
                    });
                }
                GuiEvent::ScanFinished => {
                    status.set(TransferStatus::Idle);
                }
                GuiEvent::TransferStatusUpdate(s) => {
                    status.set(s);
                }
                GuiEvent::ReceiveStatusUpdate(s) => {
                    receive_state.set(s);
                }
                GuiEvent::Log(level, msg) => {
                    logs.with_mut(|l| {
                        l.push(LogEntry {
                            level,
                            message: msg,
                        });
                        if l.len() > 100 {
                            l.remove(0);
                        }
                    });
                }
                GuiEvent::Error(msg) => {
                    status.set(TransferStatus::Error(msg.clone()));
                    logs.with_mut(|l| {
                        l.push(LogEntry {
                            level: LogLevel::Error,
                            message: msg,
                        })
                    });
                }
            }
        }
    });

    // 初始化日志
    use_effect(move || {
        event_handler.send(GuiEvent::Log(
            LogLevel::Info,
            "Cattysend GUI 已启动".to_string(),
        ));
    });

    // === 扫描逻辑 ===
    let on_refresh_devices = move |_| {
        devices.set(vec![]);
        status.set(TransferStatus::Scanning);

        let tx_coroutine = event_handler;
        spawn(async move {
            let (tx_mpsc, mut rx_mpsc) = mpsc::channel(100);

            // 使用核心提供的通用回调，消除样板代码
            let callback = ChannelScanCallback::new(tx_mpsc, GuiEvent::DeviceFound);

            let tx_fwd = tx_coroutine;
            spawn(async move {
                while let Some(ev) = rx_mpsc.recv().await {
                    tx_fwd.send(ev);
                }
            });

            match BleScanner::new().await {
                Ok(scanner) => {
                    let _ = scanner
                        .scan(Duration::from_secs(10), Some(Arc::new(callback)))
                        .await;
                    tx_coroutine.send(GuiEvent::ScanFinished);
                }
                Err(e) => tx_coroutine.send(GuiEvent::Error(format!("扫描失败: {}", e))),
            }
        });
    };

    // === 文件选择逻辑 ===
    let on_select_files = move |_| {
        spawn(async move {
            if let Some(files) = rfd::AsyncFileDialog::new()
                .set_title("选择文件")
                .pick_files()
                .await
            {
                let paths: Vec<PathBuf> = files.iter().map(|f| f.path().to_path_buf()).collect();
                selected_files.set(paths);
            }
        });
    };

    // === 发送逻辑 ===
    let on_send = move |_| {
        // 检查是否正在传输中
        if status.read().is_busy() {
            event_handler.send(GuiEvent::Log(
                LogLevel::Warn,
                "正在传输中，请等待完成".to_string(),
            ));
            return;
        }

        if let (Some(addr), false) = (
            selected_device.read().clone(),
            selected_files.read().is_empty(),
        ) {
            let files = selected_files.read().clone();
            let tx = event_handler;
            let current_settings = settings.read().clone();
            let device_info = devices.read().iter().find(|d| d.address == *addr).cloned();

            if let Some(dev) = device_info {
                // 清除之前的发送任务
                active_send_task.set(None);

                status.set(TransferStatus::Connecting);

                event_handler.send(GuiEvent::Log(
                    LogLevel::Info,
                    format!("正在连接设备: {} ({})", dev.name, dev.address),
                ));

                let handle = spawn(async move {
                    let options = SendOptions {
                        wifi_interface: current_settings.wifi_interface.clone(),
                        use_5ghz: current_settings.supports_5ghz,
                        sender_name: current_settings.device_name.clone(),
                    };

                    let (callback, mut rx) = SimpleSendCallback::new();
                    let tx_ev = tx;
                    let files_for_events = files.clone();

                    spawn(async move {
                        while let Some(event) = rx.recv().await {
                            match event {
                                SendEvent::Status(s) => {
                                    tx_ev.send(GuiEvent::Log(LogLevel::Info, s))
                                }
                                SendEvent::Progress { sent, total, .. } => {
                                    tx_ev.send(GuiEvent::TransferStatusUpdate(
                                        TransferStatus::Transferring {
                                            current: sent,
                                            total,
                                            file_name: files_for_events
                                                .first()
                                                .map(|p| {
                                                    p.file_name()
                                                        .unwrap_or_default()
                                                        .to_string_lossy()
                                                        .into_owned()
                                                })
                                                .unwrap_or_default(),
                                        },
                                    ));
                                }
                                SendEvent::Complete => {
                                    tx_ev.send(GuiEvent::TransferStatusUpdate(
                                        TransferStatus::Completed {
                                            files: files_for_events.clone(),
                                        },
                                    ));
                                }
                                SendEvent::Error(e) => tx_ev.send(GuiEvent::Error(e)),
                            }
                        }
                    });

                    let target = DiscoveredDevice {
                        address: dev.address.clone(),
                        name: dev.name.clone(),
                        rssi: Some(dev.rssi),
                        brand: dev.brand.clone().unwrap_or_else(|| "Unknown".to_string()),
                        brand_id: dev.brand_id,
                        sender_id: dev.sender_id.clone(),
                        supports_5ghz: dev.supports_5ghz,
                    };

                    match Sender::new(options) {
                        Ok(sender) => {
                            match sender.send_to_device(&target, files, &callback).await {
                                Ok(_) => {
                                    tx.send(GuiEvent::Log(
                                        LogLevel::Info,
                                        "文件发送完成".to_string(),
                                    ));
                                }
                                Err(e) => {
                                    tx.send(GuiEvent::Error(format!("发送失败: {}", e)));
                                }
                            }
                        }
                        Err(e) => {
                            tx.send(GuiEvent::Error(format!("无法初始化发送器: {}", e)));
                        }
                    }
                });

                // 保存任务句柄
                active_send_task.set(Some(handle));
            }
        }
    };

    // === 接收逻辑 ===
    let mut on_mode_change = move |new_mode: AppMode| {
        // 如果切换到接收模式
        if new_mode == AppMode::Receiving {
            // 检查是否已经在接收模式（防止重复启动）
            if *mode.read() == AppMode::Receiving {
                event_handler.send(GuiEvent::Log(
                    LogLevel::Warn,
                    "已在接收模式中，忽略重复请求".to_string(),
                ));
                return;
            }

            // 清除之前的任务引用（Task drop时会取消）
            active_receive_task.set(None);

            mode.set(AppMode::Receiving);

            let tx = event_handler;
            let current_settings = settings.read().clone();

            event_handler.send(GuiEvent::Log(
                LogLevel::Info,
                format!(
                    "正在启动接收模式，设备名: '{}'",
                    current_settings.device_name
                ),
            ));

            // 启动新的接收任务
            let handle = spawn(async move {
                let options = ReceiveOptions {
                    device_name: current_settings.device_name.clone(),
                    wifi_interface: current_settings.wifi_interface.clone(),
                    output_dir: current_settings.download_dir.clone(),
                    auto_accept: current_settings.auto_accept,
                    brand_id: current_settings.brand_id,
                    supports_5ghz: current_settings.supports_5ghz,
                };

                match Receiver::new(options) {
                    Ok(receiver) => {
                        let (callback, mut rx) = SimpleReceiveCallback::new(true);

                        tx.send(GuiEvent::ReceiveStatusUpdate(ReceiveState::Advertising {
                            device_name: current_settings.device_name.clone(),
                        }));

                        tx.send(GuiEvent::Log(
                            LogLevel::Info,
                            "GATT Server 已启动，等待连接...".to_string(),
                        ));

                        let tx_ev = tx;
                        spawn(async move {
                            while let Some(event) = rx.recv().await {
                                match event {
                                    ReceiveEvent::Status(s) => {
                                        tx_ev.send(GuiEvent::Log(LogLevel::Info, s))
                                    }
                                    ReceiveEvent::Progress { received, total } => {
                                        tx_ev.send(GuiEvent::ReceiveStatusUpdate(
                                            ReceiveState::Receiving {
                                                progress: if total > 0 {
                                                    (received as f32 / total as f32) * 100.0
                                                } else {
                                                    0.0
                                                },
                                                file_name: "正在接收...".to_string(),
                                            },
                                        ));
                                    }
                                    ReceiveEvent::Complete(files) => {
                                        tx_ev.send(GuiEvent::ReceiveStatusUpdate(
                                            ReceiveState::Completed { files },
                                        ));
                                    }
                                    ReceiveEvent::Error(e) => tx_ev.send(
                                        GuiEvent::ReceiveStatusUpdate(ReceiveState::Error(e)),
                                    ),
                                    _ => {}
                                }
                            }
                        });

                        let _ = receiver.start(&callback).await;
                    }
                    Err(e) => {
                        tx.send(GuiEvent::Error(format!("无法启动接收器: {}", e)));
                        tx.send(GuiEvent::ReceiveStatusUpdate(ReceiveState::Error(format!(
                            "初始化失败: {}",
                            e
                        ))));
                    }
                }
            });

            // 保存任务句柄
            active_receive_task.set(Some(handle));
        } else {
            // 切换到其他模式时，清除任务引用（Task drop时会取消）
            active_receive_task.set(None);
            receive_state.set(ReceiveState::Idle);
            event_handler.send(GuiEvent::Log(LogLevel::Info, "已停止接收模式".to_string()));
            mode.set(new_mode);
        }
    };

    let filtered_logs = use_memo(move || {
        let filter = *log_filter.read();
        logs.read()
            .iter()
            .filter(|e| e.level <= filter)
            .cloned()
            .collect::<Vec<LogEntry>>()
    });

    rsx! {
        style { "{GLOBAL_CSS}" }
        div { class: "app-container",
            div { class: "bento-tile header-tile", Header { status: status.read().clone() } }
            if *mode.read() == AppMode::Home {
                div { class: "mode-tile", ModeSelector { current_mode: mode.read().clone(), on_change: on_mode_change } }
            }
            match *mode.read() {
                AppMode::Home | AppMode::Sending => rsx! {
                    div { class: "bento-tile main-left",
                        DeviceList {
                            devices: devices.read().clone(),
                            selected: selected_device.read().clone(),
                            on_select: move |a| selected_device.set(Some(a)),
                            on_refresh: on_refresh_devices,
                            is_scanning: matches!(*status.read(), TransferStatus::Scanning),
                        }
                    }
                    div { class: "bento-tile main-right",
                        TransferPanel {
                            status: status.read().clone(),
                            selected_files: selected_files.read().clone(),
                            on_select_files: on_select_files,
                            on_send: on_send,
                            on_cancel: move |_| status.set(TransferStatus::Idle),
                        }
                    }
                },
                AppMode::Receiving => rsx! {
                    div { class: "bento-tile", style: "grid-column: span 12; display: flex; flex-direction: column; overflow: hidden;",
                        div { class: "card-header", h2 { "📥 接收模式" } button { class: "btn btn-secondary", onclick: move |_| on_mode_change(AppMode::Home), "停止" } }
                        div { class: "receive-wrapper",
                            match receive_state.read().clone() {
                                ReceiveState::Idle | ReceiveState::Starting => rsx! {
                                    div { class: "receive-container",
                                        div { class: "spinner" }
                                        div { class: "status-pill", "正在初始化服务..." }
                                    }
                                },
                                ReceiveState::Advertising { device_name } => rsx! {
                                    div { class: "receive-container",
                                        div { class: "radar-box",
                                            div { class: "radar-ring animating" }
                                            div { class: "radar-ring animating" }
                                            div { class: "radar-ring animating" }
                                            div { class: "radar-emitter", "📡" }
                                        }
                                        div { class: "status-pill",
                                            span { style: "color: var(--secondary); font-size: 24px; line-height: 0;", "●" }
                                            span { "等待连接: {device_name}" }
                                        }
                                        p { style: "margin-top: 16px; font-weight: 500; color: #64748B;", "在发送端选择此设备即可开始传输" }
                                    }
                                },
                                ReceiveState::Connecting { ssid } => rsx! {
                                    div { class: "receive-container",
                                        div { class: "spinner", style: "border-color: #cbd5e1; border-top-color: var(--accent);" }
                                        div { class: "status-pill", "正在连接到 Wi-Fi: {ssid}" }
                                    }
                                },
                                ReceiveState::Receiving { progress, file_name } => rsx! {
                                    div { class: "receive-container",
                                        div { class: "rx-file-card",
                                            div { class: "rx-file-header",
                                                div { class: "rx-file-icon", "📥" }
                                                div { class: "rx-file-details",
                                                    div { class: "rx-file-name", "{file_name}" }
                                                    div { class: "rx-file-status", "正在高速接收中..." }
                                                }
                                            }
                                            div { class: "progress-container",
                                                div { class: "progress-fill", style: "width: {progress}%;" }
                                                div { class: "progress-text", "{progress:.1}%" }
                                            }
                                        }
                                    }
                                },
                                ReceiveState::Completed { files } => rsx! {
                                    div { class: "receive-container",
                                        div { class: "radar-emitter", style: "background: var(--success); font-size: 36px; margin-bottom: 24px; animation: bounce-subtle 2s infinite;", "🎉" }
                                        div { class: "status-pill", style: "border-color: var(--success); color: #166534; background: #f0fdf4;", "传输完成 ({files.len()} 个文件)" }
                                        div { style: "margin-top: 24px; width: 100%; max-width: 400px; display: flex; flex-direction: column; gap: 10px;",
                                            for file in files {
                                                div { style: "background: white; padding: 12px 16px; border: 2px solid var(--border); font-weight: 600; display: flex; align-items: center; gap: 10px; box-shadow: 2px 2px 0px rgba(0,0,0,0.05);",
                                                    span { "📄" }
                                                    span { style: "overflow: hidden; text-overflow: ellipsis; white-space: nowrap;", "{file.file_name().unwrap_or_default().to_string_lossy()}" }
                                                }
                                            }
                                        }
                                    }
                                },
                                ReceiveState::Error(e) => rsx! {
                                    div { class: "receive-container", style: "border-color: var(--error); background: #fff1f2;",
                                        div { style: "font-size: 64px; margin-bottom: 20px;", "❌" }
                                        div { class: "status-pill error", "{e}" }
                                        p { style: "margin-top: 16px; width: 100%; text-align: center; color: var(--error);", "请检查网络或重试" }
                                    }
                                },
                            }
                            div { class: "receive-log", for log in filtered_logs.read().iter().rev().take(5) { p { "{log.level.icon()} {log.message}" } } }
                        }
                    }
                },

                AppMode::Settings => {
                    let s = settings.read();
                    let brands = BrandId::all();

                    rsx! {
                        div { class: "bento-tile", style: "grid-column: span 12; display: flex; flex-direction: column; gap: 20px;",
                            div { class: "card-header", h2 { "⚙️ 配置中心" } }

                            div { style: "display: grid; grid-template-columns: 1fr 1fr; gap: 24px;",
                                // 左侧：基本信息
                                div { style: "display: flex; flex-direction: column; gap: 16px;",
                                    div { class: "form-group",
                                        label { style: "display: block; font-weight: 700; margin-bottom: 8px;", "设备名称" }
                                        input {
                                            class: "input-field",
                                            style: "width: 100%; padding: 12px; border: 2px solid var(--border); font-size: 16px; font-weight: 600;",
                                            value: "{s.device_name}",
                                            oninput: move |e| settings.write().device_name = e.value()
                                        }
                                        p { style: "font-size: 12px; color: #666; margin-top: 4px;", "其他设备扫描时将显示此名称" }
                                    }

                                    div { class: "form-group",
                                        label { style: "display: block; font-weight: 700; margin-bottom: 8px;", "设备品牌 (Vendor ID)" }
                                        select {
                                            class: "input-field",
                                            style: "width: 100%; padding: 12px; border: 2px solid var(--border); font-size: 16px; font-weight: 600; background: white;",
                                            onchange: move |e| {
                                                if let Ok(id) = e.value().parse::<u8>() {
                                                    settings.write().brand_id = BrandId::from_id(id);
                                                }
                                            },
                                            for brand in brands {
                                                option {
                                                    value: "{brand.id()}",
                                                    selected: s.brand_id == *brand,
                                                    "{brand.name()}"
                                                }
                                            }
                                        }
                                        p { style: "font-size: 12px; color: #666; margin-top: 4px;", "用于伪装成特定品牌以提高互传兼容性" }
                                    }
                                }

                                // 右侧：高级选项
                                div { style: "display: flex; flex-direction: column; gap: 16px;",
                                    div { class: "form-group",
                                        label { style: "display: flex; align-items: center; gap: 12px; font-weight: 700; cursor: pointer;",
                                            input {
                                                type: "checkbox",
                                                style: "width: 20px; height: 20px; accent-color: var(--primary);",
                                                checked: s.supports_5ghz,
                                                onchange: move |e| settings.write().supports_5ghz = e.checked()
                                            }
                                            "启用 5GHz Wi-Fi 广播"
                                        }
                                        p { style: "font-size: 12px; color: #666; margin-left: 32px; margin-top: 4px;", "开启后传输速度更快，但部分旧设备可能无法发现" }
                                    }
                                }
                            }

                            div { style: "margin-top: auto; padding-top: 20px; border-top: 2px solid #eee; display: flex; justify-content: flex-end; gap: 12px;",
                                button {
                                    class: "btn",
                                    onclick: move |_| {
                                        // RELOAD implies cancel
                                        settings.set(AppSettings::load());
                                        mode.set(AppMode::Home);
                                    },
                                    "取消"
                                }
                                button {
                                    class: "btn btn-primary",
                                    onclick: move |_| {
                                        if let Err(e) = settings.read().save() {
                                            event_handler.send(GuiEvent::Error(format!("保存设置失败: {}", e)));
                                        } else {
                                            event_handler.send(GuiEvent::Log(LogLevel::Info, "设置已保存".to_string()));
                                            mode.set(AppMode::Home);
                                        }
                                    },
                                    "保存更改"
                                }
                            }
                        }
                    }
                },
            }
        }
    }
}

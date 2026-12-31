/**
 * Iroh P2P通信器
 * 基于Iroh真实API的P2P通信实现
 * 提供可靠的端到端通信，与PubSub系统互补
 */

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

// Iroh核心组件 - 基于真实API (iroh 1.4)
use iroh::{Endpoint, EndpointAddr, PublicKey, endpoint::presets};

/// 单条消息上限。以前 listener 只读 1024 字节 —— HTTP 信封/卡片一超就截断。
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;

/// Iroh通信器配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrohConfig {
    /// 监听地址
    pub listen_addr: Option<std::net::SocketAddr>,
    /// 数据存储目录
    pub data_dir: Option<std::path::PathBuf>,
    /// 最大连接数
    pub max_connections: Option<usize>,
    /// 连接超时时间（秒）
    pub connection_timeout: Option<u64>,
    /// 是否启用中继
    pub enable_relay: Option<bool>,
    /// 是否启用NAT穿透
    pub enable_nat_traversal: Option<bool>,
}

impl Default for IrohConfig {
    fn default() -> Self {
        Self {
            listen_addr: Some("0.0.0.0:0".parse().unwrap()),
            data_dir: None,
            max_connections: Some(100),
            connection_timeout: Some(30),
            enable_relay: Some(true),
            enable_nat_traversal: Some(true),
        }
    }
}

/// Iroh消息类型
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IrohMessageType {
    /// 身份验证请求
    AuthRequest,
    /// 身份验证响应
    AuthResponse,
    /// 资源请求
    ResourceRequest,
    /// 资源响应
    ResourceResponse,
    /// 心跳消息
    Heartbeat,
    /// 自定义消息
    Custom(String),
}

/// Iroh通信消息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrohMessage {
    /// 消息ID
    pub message_id: String,
    /// 消息类型
    pub message_type: IrohMessageType,
    /// 发送者DID
    pub from_did: String,
    /// 接收者DID（可选，用于直接通信）
    pub to_did: Option<String>,
    /// 消息内容
    pub content: String,
    /// 时间戳
    pub timestamp: u64,
    /// 签名（可选）
    pub signature: Option<String>,
    /// 元数据
    pub metadata: HashMap<String, String>,
}

/// Iroh连接信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrohConnection {
    /// 远程节点ID
    pub remote_node_id: String,
    /// 远程地址
    pub remote_addr: String,
    /// 连接状态
    pub connected: bool,
    /// 连接时间
    pub connected_at: u64,
    /// 最后心跳时间
    pub last_heartbeat: u64,
    /// 数据哈希（用于验证）
    pub data_hash: Option<String>,
}

/// Iroh通信器
pub struct IrohCommunicator {
    /// 网络端点
    endpoint: Endpoint,
    /// 配置
    _config: IrohConfig,
    /// 活跃连接（使用EndpointId字符串作为键）
    connections: HashMap<String, (IrohConnection, EndpointAddr)>,
    /// 消息接收通道（Arc<Mutex> 才能在 Send+Sync 的异步上下文里共享，
    /// 否则 `receive_message(&mut self)` 会长期霸占 &mut，无法与发送并发）
    message_receiver: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<IrohMessage>>>,
    /// 消息发送通道
    message_sender: mpsc::UnboundedSender<IrohMessage>,
    /// 本机端点地址
    node_addr: EndpointAddr,
}

// ALPN是Iroh约定的应用协议
const ALPN: &[u8] = b"diap-iroh/communication/1";

impl IrohCommunicator {
    /// 创建新的Iroh通信器
    pub async fn new(config: IrohConfig) -> Result<Self> {
        log::info!("🚀 创建Iroh通信器");

        // 构建节点端点，配置ALPN支持（iroh 1.4: builder 需 preset）
        let endpoint = Endpoint::builder(presets::N0)
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .map_err(|e| anyhow!("Failed to bind endpoint: {e}"))?;

        // 2026-11-11: 必须等 relay/discovery 就绪再返回。否则调用方拿到 NodeId 立刻 send
        // 会报 "No addressing information available"(地址还没发布)。最多等 10s;
        // 超时也放行(LAN/直连仍可能可用), 但如实告警, 不假装在线。
        if tokio::time::timeout(std::time::Duration::from_secs(10), endpoint.online())
            .await
            .is_err()
        {
            log::warn!(
                "iroh relay/discovery 10s 内未就绪: 只能靠已知直连地址, NodeId 发现可能失败"
            );
        }

        // 获取本机端点地址（iroh 1.4: addr()/id()）
        let node_id = endpoint.id();
        let node_addr = endpoint.addr();

        // 创建消息通道
        let (message_sender, message_receiver) = mpsc::unbounded_channel();

        log::info!("✅ Iroh通信器创建成功，节点ID: {}", node_id);

        Ok(Self {
            endpoint,
            _config: config,
            connections: HashMap::new(),
            message_receiver: Arc::new(tokio::sync::Mutex::new(message_receiver)),
            message_sender,
            node_addr,
        })
    }

    /// 获取节点地址
    pub fn get_node_addr(&self) -> Result<String> {
        // EndpointAddr/PublicKey 实现 Display，返回节点 ID 的字符串表示
        Ok(self.node_addr.id.to_string())
    }

    /// 本机 iroh 节点 ID（直接给对方用，不必再解析 display 字符串）
    pub fn node_id(&self) -> String {
        self.node_addr.id.to_string()
    }

    /// 完整端点地址（JSON 可交换）: 含 NodeId + 已探测到的 IP/relay。
    ///
    /// 2026-11-11: 只交换 NodeId 时，没有 relay/discovery 会报
    /// "No addressing information available"；交换这个地址串即可直连（同网段/公网可达）。
    pub fn address_json(&self) -> serde_json::Value {
        serde_json::to_value(&self.node_addr).unwrap_or(serde_json::Value::Null)
    }

    /// 用对方给来的完整地址 JSON 建连。
    pub async fn connect_to_addr_json(&mut self, addr: serde_json::Value) -> Result<String> {
        let a: EndpointAddr =
            serde_json::from_value(addr).map_err(|e| anyhow!("EndpointAddr JSON 不合法: {e}"))?;
        self.connect_to_node_with_addr(a).await
    }

    /// 用对方给来的完整地址 JSON 直接发消息（不要求预先 connect）。
    pub async fn send_to_addr_json(
        &self,
        addr: serde_json::Value,
        message: IrohMessage,
    ) -> Result<()> {
        let a: EndpointAddr =
            serde_json::from_value(addr).map_err(|e| anyhow!("EndpointAddr JSON 不合法: {e}"))?;
        self.send_message_with_addr(a, message).await
    }

    /// 连接到远程节点（使用 EndpointAddr 对象, iroh 1.4 API）
    pub async fn connect_to_node_with_addr(&mut self, remote_addr: EndpointAddr) -> Result<String> {
        let remote_node_id = remote_addr.id.to_string();

        log::info!("🔗 连接到节点: {}", remote_node_id);

        // 连接到目标节点（iroh 1.4: connect(endpoint_addr, alpn)）
        let _conn = self.endpoint.connect(remote_addr.clone(), ALPN).await
            .map_err(|e| anyhow!("Failed to connect to node: {}", e))?;

        // 记录连接：节点 ID 字符串只分配 3 次（2 个字段 + 1 个 map key），
        // 时间戳只取一次，避免重复 SystemTime::now()
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let connection_info = IrohConnection {
            remote_node_id: remote_node_id.clone(),
            remote_addr: remote_node_id.clone(),
            connected: true,
            connected_at: now,
            last_heartbeat: now,
            data_hash: None,
        };

        // 存储连接信息和 EndpointAddr
        self.connections.insert(remote_node_id.clone(), (connection_info, remote_addr));

        log::info!("✅ 已连接到节点: {}", remote_node_id);
        Ok(remote_node_id)
    }

    /// 连接到远程节点（只给 NodeId 即可；地址由 iroh 的 discovery/relay 解析）
    pub async fn connect_to_node(&mut self, node_id: &str) -> Result<String> {
        let id: PublicKey = node_id
            .trim()
            .parse()
            .map_err(|e| anyhow!("node_id 不是合法的 iroh 公钥: {e}"))?;
        self.connect_to_node_with_addr(EndpointAddr::new(id)).await
    }

    /// 断开连接
    pub async fn disconnect_from_node(&mut self, node_id: &str) -> Result<()> {
        if let Some((mut connection, _node_addr)) = self.connections.remove(node_id) {
            connection.connected = false;
            log::info!("🔌 已断开与节点的连接: {} ({})", node_id, connection.remote_addr);
        }
        Ok(())
    }

    /// 发送消息到指定节点
    ///
    /// 2026-11-11: 未显式连接时不再直接报「节点未连接」—— 用 NodeId 构造 EndpointAddr，
    /// 交给 iroh 的 discovery/relay 打洞。这才是「给个 NodeId 就能发」的语义。
    pub async fn send_message(&self, node_id: &str, message: IrohMessage) -> Result<()> {
        if let Some((_connection, node_addr)) = self.connections.get(node_id) {
            return self.send_message_with_addr(node_addr.clone(), message).await;
        }
        let id: PublicKey = node_id
            .trim()
            .parse()
            .map_err(|e| anyhow!("node_id 不是合法的 iroh 公钥: {e}"))?;
        self.send_message_with_addr(EndpointAddr::new(id), message).await
    }

    /// 使用 EndpointAddr 对象发送消息到指定节点
    pub async fn send_message_with_addr(&self, remote_addr: EndpointAddr, message: IrohMessage) -> Result<()> {
        // 序列化消息
        let message_data = serde_json::to_vec(&message)?;

        // BLAKE3 哈希仅用于 debug 日志：未开 debug 时跳过整消息哈希与 hex 字符串分配
        let data_hash = if log::log_enabled!(log::Level::Debug) {
            Some(blake3::hash(&message_data).to_string())
        } else {
            None
        };

        // 连接到目标节点并建立QUIC双向流
        let conn = self.endpoint.connect(remote_addr, ALPN).await
            .map_err(|e| anyhow!("Failed to connect for message sending: {}", e))?;
        let (mut send_stream, mut recv_stream) = conn.open_bi().await
            .map_err(|e| anyhow!("Failed to open bidirectional stream: {}", e))?;
        
        // 2026-11-11: 4 字节大端长度前缀 + body。以前只 write + finish，
        // 对端 read_to_end 依赖 EOF 通知，实测会一直挂起；长度帧让接收端按长度读。
        // 分两次 write_all 写入前缀与 body，线格式完全一致，但省掉一次整消息
        // 拷贝与最多 8 MiB 的额外峰值缓冲。
        let len_prefix = (message_data.len() as u32).to_be_bytes();
        send_stream.write_all(&len_prefix).await
            .map_err(|e| anyhow!("Failed to write message length: {}", e))?;
        send_stream.write_all(&message_data).await
            .map_err(|e| anyhow!("Failed to write message data: {}", e))?;
        send_stream.finish()
            .map_err(|e| anyhow!("Failed to finish stream: {}", e))?;

        // 2026-11-11: 等对端 ack 再 drop 连接。以前写完立刻返回, 连接被关,
        // 接收侧 accept_bi() 拿不到这条流 (不报错也不投递)。
        let mut ack = [0u8; 1];
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            recv_stream.read_exact(&mut ack),
        )
        .await;

        if let Some(ref data_hash) = data_hash {
            log::debug!("📤 消息已发送 (消息ID: {}, 哈希: {})",
                       message.message_id, data_hash);
        } else {
            log::trace!("📤 消息已发送 (消息ID: {})", message.message_id);
        }
        Ok(())
    }

    /// 创建认证请求消息
    pub fn create_auth_request(&self, from_did: &str, to_did: &str, challenge: &str) -> IrohMessage {
        let mut metadata = HashMap::new();
        metadata.insert("challenge".to_string(), challenge.to_string());

        IrohMessage {
            message_id: uuid::Uuid::new_v4().to_string(),
            message_type: IrohMessageType::AuthRequest,
            from_did: from_did.to_string(),
            to_did: Some(to_did.to_string()),
            content: format!("认证请求: {}", challenge),
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            signature: None,
            metadata,
        }
    }

    /// 创建认证响应消息
    pub fn create_auth_response(&self, from_did: &str, to_did: &str, response: &str) -> IrohMessage {
        let mut metadata = HashMap::new();
        metadata.insert("response".to_string(), response.to_string());

        IrohMessage {
            message_id: uuid::Uuid::new_v4().to_string(),
            message_type: IrohMessageType::AuthResponse,
            from_did: from_did.to_string(),
            to_did: Some(to_did.to_string()),
            content: format!("认证响应: {}", response),
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            signature: None,
            metadata,
        }
    }

    /// 创建心跳消息
    pub fn create_heartbeat(&self, from_did: &str) -> IrohMessage {
        IrohMessage {
            message_id: uuid::Uuid::new_v4().to_string(),
            message_type: IrohMessageType::Heartbeat,
            from_did: from_did.to_string(),
            to_did: None,
            content: "心跳".to_string(),
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            signature: None,
            metadata: HashMap::new(),
        }
    }

    /// 创建自定义消息
    pub fn create_custom_message(&self, from_did: &str, to_did: Option<&str>, content: &str, message_type: &str) -> IrohMessage {
        IrohMessage {
            message_id: uuid::Uuid::new_v4().to_string(),
            message_type: IrohMessageType::Custom(message_type.to_string()),
            from_did: from_did.to_string(),
            to_did: to_did.map(|s| s.to_string()),
            content: content.to_string(),
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
            signature: None,
            metadata: HashMap::new(),
        }
    }

    /// 获取活跃连接列表
    pub fn get_connections(&self) -> HashMap<String, &IrohConnection> {
        self.connections.iter().map(|(k, (conn, _))| (k.clone(), conn)).collect()
    }

    /// 检查连接状态
    pub fn is_connected(&self, node_id: &str) -> bool {
        self.connections.get(node_id).map_or(false, |(conn, _)| conn.connected)
    }

    /// 获取连接统计信息
    pub fn get_connection_stats(&self) -> HashMap<String, u64> {
        let mut stats = HashMap::new();
        stats.insert("total_connections".to_string(), self.connections.len() as u64);
        stats.insert("active_connections".to_string(), 
            self.connections.values().filter(|(conn, _)| conn.connected).count() as u64);
        stats
    }

    /// 启动心跳监控
    pub async fn start_heartbeat_monitor(&self, from_did: &str, interval: Duration) {
        let message_sender = self.message_sender.clone();
        let from_did = from_did.to_string();

        tokio::spawn(async move {
            let mut interval_timer = tokio::time::interval(interval);
            loop {
                interval_timer.tick().await;
                
                let heartbeat = IrohMessage {
                    message_id: uuid::Uuid::new_v4().to_string(),
                    message_type: IrohMessageType::Heartbeat,
                    from_did: from_did.clone(),
                    to_did: None,
                    content: "心跳".to_string(),
                    timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs(),
                    signature: None,
                    metadata: HashMap::new(),
                };

                if let Err(e) = message_sender.send(heartbeat) {
                    log::error!("发送心跳失败: {}", e);
                    break;
                }
            }
        });
    }

    /// 接收消息（&self：内部 channel 加锁，可与发送并发）
    pub async fn receive_message(&self) -> Option<IrohMessage> {
        self.message_receiver.lock().await.recv().await
    }

    /// 非阻塞取一条消息（后台轮询用，不占住接收通道）
    pub fn try_receive_message(&self) -> Option<IrohMessage> {
        let mut g = self.message_receiver.try_lock().ok()?;
        g.try_recv().ok()
    }

    /// 启动消息监听器
    pub async fn start_message_listener(&self) -> Result<()> {
        log::info!("🎧 启动Iroh消息监听器");
        log::debug!("[diap] listener started");
        
        // 监听传入的连接
        while let Some(incoming) = self.endpoint.accept().await {
            log::debug!("[diap] incoming accepted");
            // iroh 1.4: Incoming 必须显式 accept() 才完成握手; 直接 .await 会一直挂起。
            let accepting = match incoming.accept() {
                Ok(a) => a,
                Err(e) => {
                    log::debug!("[diap] accept() err: {e}");
                    continue;
                }
            };
            let conn_future = match accepting.await {
                Ok(c) => c,
                Err(e) => {
                    log::debug!("[diap] handshake err: {e}");
                    continue;
                }
            };
            log::debug!("[diap] handshake ok");

            let remote_node_id = conn_future.remote_id();
            log::info!("📨 新连接建立，节点ID: {}", remote_node_id);

            // 逐连接独立任务：慢 peer 或较大消息不再阻塞 accept 循环（队头阻塞）
            let message_sender = self.message_sender.clone();
            tokio::spawn(async move {
                // 处理传入的双向流
                if let Ok((mut send_stream, mut recv_stream)) = conn_future.accept_bi().await {
                    log::info!("📡 接受双向流");

                    // 按长度帧读（4 字节大端 + body），不依赖对端 EOF。
                    // 使用 take().read_to_end 按需增长缓冲，避免 vec![0u8; len]
                    // 对声明长度做全量零初始化（最坏 8 MiB 无谓分配）。
                    let mut len_buf = [0u8; 4];
                    let mut data = Vec::new();
                    let read_ok = match recv_stream.read_exact(&mut len_buf).await {
                        Ok(()) => {
                            let len = u32::from_be_bytes(len_buf) as usize;
                            if len > 0 && len <= MAX_MESSAGE_BYTES {
                                use tokio::io::AsyncReadExt;
                                data.reserve(len.min(64 * 1024));
                                (&mut recv_stream)
                                    .take(len as u64)
                                    .read_to_end(&mut data)
                                    .await
                                    .is_ok_and(|n| n == len)
                            } else {
                                false
                            }
                        }
                        Err(_) => false,
                    };

                    if read_ok {
                        log::info!("📥 收到消息: {} 字节", data.len());
                        log::debug!("[diap] read {} bytes", data.len());

                        // 反序列化消息
                        if let Ok(message) = serde_json::from_slice::<IrohMessage>(&data) {
                            log::info!("📨 收到消息: {} 来自节点: {}",
                                      message.message_id, remote_node_id);

                            // 通过内部通道发送消息
                            if let Err(e) = message_sender.send(message) {
                                log::error!("Failed to forward message: {}", e);
                            }

                            // 发送响应
                            let response = b"Message received successfully!";
                            if let Err(e) = send_stream.write_all(response).await {
                                log::error!("Failed to send response: {}", e);
                            }
                        }
                    }

                    // 关闭流
                    send_stream.finish().map_err(|e| log::error!("Failed to finish stream: {}", e)).ok();
                }
            });
        }
        
        Ok(())
    }

    /// 关闭通信器
    pub async fn shutdown(&mut self) -> Result<()> {
        // 直接 drain 断开所有连接：避免克隆整张 connections 表与二次哈希查找
        for (node_id, (mut connection, _)) in self.connections.drain() {
            connection.connected = false;
            log::info!("🔌 已断开与节点的连接: {} ({})", node_id, connection.remote_addr);
        }

        // 注：原 `drop(self.message_sender.clone())` 为空操作（原 sender 仍存活），已移除。

        log::info!("🔌 Iroh通信器已关闭");
        Ok(())
    }

    /// 获取节点地址对象
    pub fn get_node_addr_object(&self) -> EndpointAddr {
        self.node_addr.clone()
    }

    /// 获取连接的节点列表
    pub fn get_connected_nodes(&self) -> Vec<String> {
        self.connections.keys().cloned().collect()
    }

    /// 检查节点是否已连接
    pub fn is_node_connected(&self, node_id: &str) -> bool {
        self.connections.contains_key(node_id)
    }
}

impl Drop for IrohCommunicator {
    fn drop(&mut self) {
        log::debug!("🧹 Iroh通信器正在清理资源");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_iroh_communicator_creation() {
        let config = IrohConfig::default();
        let communicator = IrohCommunicator::new(config).await;
        assert!(communicator.is_ok());
    }

    #[tokio::test]
    async fn test_message_creation() {
        let config = IrohConfig::default();
        let communicator = IrohCommunicator::new(config).await.unwrap();
        
        let auth_req = communicator.create_auth_request("did:alice", "did:bob", "challenge123");
        assert_eq!(auth_req.from_did, "did:alice");
        assert_eq!(auth_req.to_did, Some("did:bob".to_string()));
        
        let heartbeat = communicator.create_heartbeat("did:alice");
        assert_eq!(heartbeat.from_did, "did:alice");
        assert_eq!(heartbeat.to_did, None);
    }
}
#[cfg(test)]
mod upgrade_guards {
    use super::*;

    /// 0.3.1: 必须能直接拿到本机 NodeId，且与 get_node_addr 同源。
    #[tokio::test]
    async fn node_id_is_exposed_and_consistent() {
        let c = IrohCommunicator::new(IrohConfig::default())
            .await
            .expect("iroh endpoint 应能 bind");
        let id = c.node_id();
        assert_eq!(id, c.get_node_addr().unwrap());
        assert!(id.len() >= 32, "NodeId 应是完整公钥串, 实得 {id}");
    }

    /// 0.3.1: 非法 NodeId 必须如实报错，不许 panic；未预连接也不再报「节点未连接」。
    #[tokio::test]
    async fn invalid_node_id_is_error_not_panic() {
        let mut c = IrohCommunicator::new(IrohConfig::default()).await.unwrap();
        assert!(c.connect_to_node("not-a-key").await.is_err());
        let msg = c.create_custom_message("did:a", None, "x", "upgrade-test");
        let err = c.send_message("not-a-key", msg).await.unwrap_err().to_string();
        assert!(err.contains("不是合法的 iroh 公钥"), "错误要能定位, 实得: {err}");
    }
}

#[cfg(test)]
mod address_guards {
    use super::*;

    /// 0.3.4: 地址 JSON 必须带 id（可交换），垃圾 JSON 必须报错而不是 panic。
    #[tokio::test]
    async fn address_json_roundtrip_and_rejects_garbage() {
        let mut c = IrohCommunicator::new(IrohConfig::default()).await.unwrap();
        let j = c.address_json();
        assert!(j["id"].is_string(), "地址 JSON 缺 id: {j}");
        assert!(c
            .connect_to_addr_json(serde_json::json!({ "bad": 1 }))
            .await
            .is_err());
        let msg = c.create_custom_message("did:a", None, "x", "t");
        assert!(c
            .send_to_addr_json(serde_json::json!({ "bad": 1 }), msg)
            .await
            .is_err());
    }
}

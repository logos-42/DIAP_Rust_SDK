# DIAP Rust SDK
# Decentralized Interstellar Agent Protocol
[![Crates.io](https://img.shields.io/crates/v/diap-rs-sdk.svg)](https://crates.io/crates/diap-rs-sdk)
[![Documentation](https://docs.rs/diap-rs-sdk/badge.svg)](https://docs.rs/diap-rs-sdk)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

基于零知识证明的去中心化智能体身份协议 Rust SDK，支持跨平台零依赖部署。

## 📦 两个版本

本项目提供两个分支，针对不同的部署场景：

### 🔷 Kubo分支（云服务器版本）
**适用于**：云服务器、完整节点部署

- ✅ 使用Kubo（go-ipfs）作为完整IPFS节点
- ✅ 自动启动和管理本地IPFS守护进程
- ✅ 支持完整的IPFS DHT网络
- ✅ 适合部署在云服务器上
- ✅ 提供最佳的去中心化体验

### 🔷 Helia分支（边缘服务器版本）
**适用于**：边缘计算、资源受限环境

- ✅ 轻量级HTTP客户端，无需本地IPFS守护进程
- ✅ 仅使用HTTP API连接到远程IPFS节点
- ✅ 适合边缘服务器、IoT设备
- ✅ 资源占用小，启动快速
- ✅ 可配置使用公共网关或自定义IPFS节点

> **注意**: 当前分支为 **Helia分支**（轻量级版本）

## 快速开始

### 安装

```toml
[dependencies]
diap-rs-sdk = "0.3.8"
tokio = { version = "1.0", features = ["full"] }
env_logger = "0.10"
```

### 基本使用

```rust
use diap_rs_sdk::{UniversalNoirManager, AgentAuthManager};
use anyhow::Result;

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::init();
    
    // 1. 创建智能体
    let auth_manager = AgentAuthManager::new().await?;
    let (agent_info, keypair, peer_id) = auth_manager.create_agent("MyAgent", None)?;
    
    println!("智能体创建成功: {}", agent_info.name);
    println!("DID: {}", keypair.did);
    println!("PeerID: {}", peer_id);
    
    // 2. 使用Noir ZKP
    let mut noir_manager = UniversalNoirManager::new().await?;
    
    let inputs = diap_rs_sdk::noir_universal::NoirProverInputs {
        expected_did_hash: "test_hash".to_string(),
        public_key_hash: "pk_hash".to_string(),
        nonce_hash: "nonce_hash".to_string(),
        expected_output: "expected_output".to_string(),
    };
    
    // 生成证明
    let proof = noir_manager.generate_proof(&inputs).await?;
    println!("证明生成成功: {} bytes", proof.proof.len());
    
    // 验证证明
    let result = noir_manager.verify_proof(&proof.proof, &proof.public_inputs).await?;
    println!("验证结果: {}", if result.is_valid { "通过" } else { "失败" });
    
    Ok(())
}
```

### 手机号绑定身份

注册智能体时可以绑定手机号。号码会自动解析、校验并规范化为 E.164（`+8613800138000`），
作为 DID 文档的 `phone` 服务写入，因此绑定关系随 CID 固定，并由现有的 ZKP 覆盖：

```rust
use diap_rs_sdk::identity_manager::IdentityManager;

// registration.did_document 中会包含 type=phone 的服务端点
let registration = manager
    .register_identity_with_phone(
        &agent_info,
        &keypair,
        &peer_id,
        "+86 13800138000",
        Some("CN"), // 用于解析不含国际区号的输入；含 + 时忽略
    )
    .await?;
```

也可单独识别/规范化号码（也适用于从文本中提取）：

```rust
use diap_rs_sdk::phone::{extract_phone_numbers, normalize_phone_number};

let e164 = normalize_phone_number("138-0013-8000", Some("CN"))?;
let numbers = extract_phone_numbers("联系 13800138000", Some("CN"));
```

> 隐私提示：手机号会公开写入 DID 文档（网络上可见）。如需隐私，请不要把原始号码
> 放入公开文档，而应在应用层用加密/代理方式处理。

### 运行示例

```bash
# 跨平台兼容性演示
cargo run --example cross_platform_demo

# 智能体认证演示
cargo run --example complete_auth_demo

# 手机号识别演示（无需网络）
cargo run --example phone_recognition_demo

# IPFS双向验证演示
cargo run --example ipfs_bidirectional_verification_demo
```

## 核心特性

- ✅ **零依赖部署**: 无需安装WSL、Docker或nargo
- ✅ **跨平台支持**: Windows、Linux、macOS原生支持
- ✅ **自动环境适配**: 智能选择最佳后端
- ✅ **高性能**: 预编译电路，毫秒级响应
- ✅ **多种后端**: 嵌入、外部、arkworks、简化实现

## Kubo分支特性（零配置部署）

**适用于**：云服务器、完整节点部署

- ✅ **自动下载安装Kubo**: 首次运行自动下载并安装Kubo (go-ipfs) 二进制文件
- ✅ **智能端口分配**: 自动检测并分配可用端口，避免端口冲突
- ✅ **数据持久化**: 数据存储在 `~/.diap/ipfs`，重启不丢失
- ✅ **完全去中心化**: 运行完整IPFS节点，参与DHT网络
- ✅ **零配置**: 无需手动安装IPFS，开箱即用

**首次运行会下载约40MB的Kubo文件，请确保网络连接正常。**

## 技术栈

- **密码学**: Ed25519, AES-256-GCM, Blake2s
- **ZKP**: Noir电路，4个约束，3-5ms验证
- **存储**: IPFS去中心化存储
- **网络**: libp2p, Iroh P2P通信

## Hermes Agent 平台插件

[`integrations/hermes-diap/`](integrations/hermes-diap/README.md) 提供 Hermes Agent 的 DIAP 平台插件（Hermes Python Plugin SDK，`kind: platform`），把 DIAP 点对点智能体网络接入 Hermes Gateway：入站 DIAP gossip 消息作为 Hermes 对话处理，回复通过同一 gossip 网络发回对端节点。

```bash
hermes plugins install logos-42/DIAP_Rust_SDK/integrations/hermes-diap
```

插件使用 `iroh==0.31.0` 原生 gossip，线协议兼容 DIAP Python SDK（`diap-sdk` 的 topic 派生与消息 envelope）；与 Rust SDK 的 iroh 1.4 传输栈不互通。安装、配置、协议格式与测试说明见 [`integrations/hermes-diap/README.md`](integrations/hermes-diap/README.md)。

## 许可证

MIT License

## 链接

- [GitHub](https://github.com/logos-42/DIAP_Rust_SDK)
- [Crates.io](https://crates.io/crates/diap-rs-sdk)

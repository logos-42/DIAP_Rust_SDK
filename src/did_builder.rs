// DIAP Rust SDK - 简化DID文档构建模块
// 使用did:key格式 + ZKP绑定验证（无需IPNS）

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use crate::key_manager::KeyPair;
use crate::ipfs_client::{IpfsClient, IpfsUploadResult};
use crate::encrypted_peer_id::{EncryptedPeerID, encrypt_peer_id};
use libp2p::PeerId;
use ed25519_dalek::SigningKey;
use base64::{Engine as _, engine::general_purpose};

/// 将 serde_json 的流式输出直接喂给哈希器的 Write 适配器。
/// 用于「只为计算哈希而序列化」的场景，省去整份 JSON String 的堆分配与拷贝。
pub(crate) struct DigestWriter<D>(pub(crate) D);

impl<D: sha2::digest::Update> std::io::Write for DigestWriter<D> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// DID文档（简化版，使用did:key）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DIDDocument {
    #[serde(rename = "@context")]
    pub context: Vec<String>,
    
    /// DID标识符（did:key格式）
    pub id: String,
    
    /// 验证方法
    #[serde(rename = "verificationMethod")]
    pub verification_method: Vec<VerificationMethod>,
    
    /// 认证方法
    pub authentication: Vec<String>,
    
    /// 服务端点（包含加密的PeerID）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<Vec<Service>>,
    
    /// 创建时间
    pub created: String,
}

/// 验证方法
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationMethod {
    pub id: String,
    
    #[serde(rename = "type")]
    pub vm_type: String,
    
    pub controller: String,
    
    #[serde(rename = "publicKeyMultibase")]
    pub public_key_multibase: String,
}

/// 服务端点
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Service {
    pub id: String,
    
    #[serde(rename = "type")]
    pub service_type: String,
    
    #[serde(rename = "serviceEndpoint")]
    pub service_endpoint: serde_json::Value,
    
    /// PubSub主题列表
    #[serde(rename = "pubsubTopics", skip_serializing_if = "Option::is_none")]
    pub pubsub_topics: Option<Vec<String>>,
    
    /// 网络监听地址
    #[serde(rename = "networkAddresses", skip_serializing_if = "Option::is_none")]
    pub network_addresses: Option<Vec<String>>,
}

/// DID构建器
pub struct DIDBuilder {
    /// 服务端点列表
    services: Vec<Service>,
    
    /// IPFS客户端
    ipfs_client: IpfsClient,
}

/// DID发布结果
#[derive(Debug, Clone)]
pub struct DIDPublishResult {
    /// DID标识符（did:key格式）
    pub did: String,
    
    /// IPFS CID（DID文档的内容地址）
    pub cid: String,
    
    /// DID文档
    pub did_document: DIDDocument,
    
    /// 加密的PeerID
    pub encrypted_peer_id: EncryptedPeerID,
}

impl DIDBuilder {
    /// 创建新的DID构建器
    pub fn new(ipfs_client: IpfsClient) -> Self {
        Self {
            services: Vec::new(),
            ipfs_client,
        }
    }
    
    /// 添加服务端点
    pub fn add_service(&mut self, service_type: &str, endpoint: serde_json::Value) -> &mut Self {
        let service = Service {
            id: format!("#{}", service_type.to_lowercase()),
            service_type: service_type.to_string(),
            service_endpoint: endpoint,
            pubsub_topics: None,
            network_addresses: None,
        };
        self.services.push(service);
        self
    }
    
    /// 添加手机号服务（E.164 格式，写入 DID 文档后随 CID 固定）
    pub fn add_phone_service(&mut self, phone_number_e164: &str) -> &mut Self {
        // 避免重复的 phone 服务：同类型只保留最新绑定
        self.services.retain(|service| service.service_type != "phone");
        self.add_service(
            "phone",
            serde_json::json!({
                "phoneNumber": phone_number_e164,
                "scheme": "tel",
            }),
        )
    }

    /// 批量添加手机号服务（E.164，按出现顺序去重；首个 id 为 `#phone`，其余为 `#phone-2`...）
    pub fn add_phone_services(&mut self, phone_numbers_e164: &[String]) -> &mut Self {
        self.services.retain(|service| service.service_type != "phone");
        let mut seen = Vec::with_capacity(phone_numbers_e164.len());
        for phone in phone_numbers_e164 {
            if seen.iter().any(|p: &String| p == phone) {
                continue;
            }
            seen.push(phone.clone());
            let id = if seen.len() == 1 {
                "#phone".to_string()
            } else {
                format!("#phone-{}", seen.len())
            };
            self.services.push(Service {
                id,
                service_type: "phone".to_string(),
                service_endpoint: serde_json::json!({
                    "phoneNumber": phone,
                    "scheme": "tel",
                }),
                pubsub_topics: None,
                network_addresses: None,
            });
        }
        self
    }

    /// 添加PubSub服务端点
    pub fn add_pubsub_service(
        &mut self, 
        service_type: &str, 
        endpoint: serde_json::Value,
        pubsub_topics: Vec<String>,
        network_addresses: Vec<String>,
    ) -> &mut Self {
        let service = Service {
            id: format!("#{}", service_type.to_lowercase()),
            service_type: service_type.to_string(),
            service_endpoint: endpoint,
            pubsub_topics: Some(pubsub_topics),
            network_addresses: Some(network_addresses),
        };
        self.services.push(service);
        self
    }
    
    /// 创建并发布包含PubSub信息的DID
    pub async fn create_and_publish_with_pubsub(
        &self,
        keypair: &KeyPair,
        libp2p_peer_id: &PeerId,
        pubsub_topics: Vec<String>,
        network_addresses: Vec<String>,
    ) -> Result<DIDPublishResult> {
        log::info!("🚀 开始DID发布流程（包含PubSub信息）");
        
        // 步骤1: 加密PeerID
        log::info!("步骤1: 加密libp2p PeerID");
        let signing_key = SigningKey::from_bytes(&keypair.private_key);
        let encrypted_peer_id = encrypt_peer_id(&signing_key, libp2p_peer_id)?;
        log::info!("✓ PeerID已加密");
        
        // 步骤2: 构建包含PubSub信息的DID文档
        log::info!("步骤2: 构建包含PubSub信息的DID文档");
        let did_doc = self.build_did_document_with_pubsub(
            keypair, 
            &encrypted_peer_id, 
            pubsub_topics, 
            network_addresses
        )?;
        log::info!("✓ DID文档构建完成");
        log::info!("  DID: {}", did_doc.id);
        
        // 步骤3: 上传到IPFS
        log::info!("步骤3: 上传DID文档到IPFS");
        let upload_result = self.upload_did_document(&did_doc).await?;
        log::info!("✓ 上传完成");
        log::info!("  CID: {}", upload_result.cid);
        
        log::info!("✅ DID发布成功（包含PubSub信息）");
        log::info!("  DID: {}", keypair.did);
        log::info!("  CID: {}", upload_result.cid);
        log::info!("  PubSub主题: {:?}", did_doc.service.as_ref().and_then(|s| s.first().and_then(|svc| svc.pubsub_topics.as_ref())));
        log::info!("  网络地址: {:?}", did_doc.service.as_ref().and_then(|s| s.first().and_then(|svc| svc.network_addresses.as_ref())));
        
        Ok(DIDPublishResult {
            did: keypair.did.clone(),
            cid: upload_result.cid,
            did_document: did_doc,
            encrypted_peer_id: encrypted_peer_id,
        })
    }
    
    /// 创建并发布DID（简化流程：一次上传）
    pub async fn create_and_publish(
        &self,
        keypair: &KeyPair,
        libp2p_peer_id: &PeerId,
    ) -> Result<DIDPublishResult> {
        log::info!("🚀 开始DID发布流程（简化版）");
        
        // 步骤1: 加密PeerID
        log::info!("步骤1: 加密libp2p PeerID");
        let signing_key = SigningKey::from_bytes(&keypair.private_key);
        let encrypted_peer_id = encrypt_peer_id(&signing_key, libp2p_peer_id)?;
        log::info!("✓ PeerID已加密");
        
        // 步骤2: 构建DID文档
        log::info!("步骤2: 构建DID文档");
        let did_doc = self.build_did_document(keypair, &encrypted_peer_id)?;
        log::info!("✓ DID文档构建完成");
        log::info!("  DID: {}", did_doc.id);
        
        // 步骤3: 上传到IPFS（仅一次）
        log::info!("步骤3: 上传DID文档到IPFS");
        let upload_result = self.upload_did_document(&did_doc).await?;
        log::info!("✓ 上传完成");
        log::info!("  CID: {}", upload_result.cid);
        
        log::info!("✅ DID发布成功");
        log::info!("  DID: {}", keypair.did);
        log::info!("  CID: {}", upload_result.cid);
        log::info!("  绑定关系: 通过ZKP验证");
        
        Ok(DIDPublishResult {
            did: keypair.did.clone(),
            cid: upload_result.cid,
            did_document: did_doc,
            encrypted_peer_id,
        })
    }
    
    /// 构建DID文档
    fn build_did_document(
        &self,
        keypair: &KeyPair,
        encrypted_peer_id: &EncryptedPeerID,
    ) -> Result<DIDDocument> {
        // 编码公钥为multibase格式
        let public_key_multibase = format!("z{}", bs58::encode(&keypair.public_key).into_string());
        
        // 创建验证方法
        let verification_method = VerificationMethod {
            id: format!("{}#key-1", keypair.did),
            vm_type: "Ed25519VerificationKey2020".to_string(),
            controller: keypair.did.clone(),
            public_key_multibase,
        };
        
        // 添加加密的PeerID服务（隐私保护 - AES-256-GCM）
        // 预分配并按顺序 push，避免 insert(0) 对后续所有 Service 做 O(n) 元素搬移
        let mut services = Vec::with_capacity(self.services.len() + 1);
        services.push(Service {
            id: "#libp2p".to_string(),
            service_type: "LibP2PNode".to_string(),
            service_endpoint: serde_json::json!({
                "ciphertext": general_purpose::STANDARD.encode(&encrypted_peer_id.ciphertext),
                "nonce": general_purpose::STANDARD.encode(&encrypted_peer_id.nonce),
                "signature": general_purpose::STANDARD.encode(&encrypted_peer_id.signature),
                "method": encrypted_peer_id.method,
            }),
            pubsub_topics: None,
            network_addresses: None,
        });
        services.extend(self.services.iter().cloned());
        
        Ok(DIDDocument {
            context: vec![
                "https://www.w3.org/ns/did/v1".to_string(),
                "https://w3id.org/security/suites/ed25519-2020/v1".to_string(),
            ],
            id: keypair.did.clone(),
            verification_method: vec![verification_method],
            authentication: vec![format!("{}#key-1", keypair.did)],
            service: if services.is_empty() { None } else { Some(services) },
            created: chrono::Utc::now().to_rfc3339(),
        })
    }
    
    /// 构建包含PubSub信息的DID文档
    fn build_did_document_with_pubsub(
        &self,
        keypair: &KeyPair,
        encrypted_peer_id: &EncryptedPeerID,
        pubsub_topics: Vec<String>,
        network_addresses: Vec<String>,
    ) -> Result<DIDDocument> {
        // 构建验证方法
        let verification_method = VerificationMethod {
            id: format!("{}#key-1", keypair.did),
            vm_type: "Ed25519VerificationKey2020".to_string(),
            controller: keypair.did.clone(),
            public_key_multibase: format!("z{}", bs58::encode(&keypair.public_key).into_string()),
        };
        
        // 构建服务列表（预分配 + push，避免 insert(0) 的 O(n) 搬移）
        let mut services = Vec::with_capacity(self.services.len() + 1);

        // 添加libp2p服务（包含PubSub信息）
        services.push(Service {
            id: format!("{}#libp2p", keypair.did),
            service_type: "libp2p".to_string(),
            service_endpoint: serde_json::json!({
                "ciphertext": general_purpose::STANDARD.encode(&encrypted_peer_id.ciphertext),
                "nonce": general_purpose::STANDARD.encode(&encrypted_peer_id.nonce),
                "signature": general_purpose::STANDARD.encode(&encrypted_peer_id.signature),
                "method": encrypted_peer_id.method,
                "protocol": "libp2p",
                "version": "1.0.0"
            }),
            pubsub_topics: Some(pubsub_topics),
            network_addresses: Some(network_addresses),
        });
        services.extend(self.services.iter().cloned());
        
        Ok(DIDDocument {
            context: vec![
                "https://www.w3.org/ns/did/v1".to_string(),
                "https://w3id.org/security/suites/ed25519-2020/v1".to_string(),
            ],
            id: keypair.did.clone(),
            verification_method: vec![verification_method],
            authentication: vec![format!("{}#key-1", keypair.did)],
            service: if services.is_empty() { None } else { Some(services) },
            created: chrono::Utc::now().to_rfc3339(),
        })
    }
    
    /// 上传DID文档到IPFS
    async fn upload_did_document(&self, did_doc: &DIDDocument) -> Result<IpfsUploadResult> {
        let json = serde_json::to_string_pretty(did_doc)
            .context("序列化DID文档失败")?;
        
        self.ipfs_client
            .upload(&json, "did.json")
            .await
            .context("上传DID文档到IPFS失败")
    }
}

/// 从IPFS CID获取DID文档
pub async fn get_did_document_from_cid(
    ipfs_client: &IpfsClient,
    cid: &str,
) -> Result<DIDDocument> {
    log::info!("从IPFS获取DID文档: {}", cid);
    
    let content = ipfs_client.get(cid).await
        .context("从IPFS获取DID文档失败")?;
    
    let did_doc: DIDDocument = serde_json::from_str(&content)
        .context("解析DID文档失败")?;
    
    log::info!("✓ DID文档获取成功: {}", did_doc.id);
    
    Ok(did_doc)
}

/// 验证DID文档的完整性（改进版：支持多种哈希算法）
/// 验证DID文档的哈希是否与CID的multihash部分匹配
pub fn verify_did_document_integrity(
    did_doc: &DIDDocument,
    expected_cid: &str,
) -> Result<bool> {
    use sha2::{Sha256, Sha512, Digest};
    use blake2::{Blake2b512, Blake2s256};
    use cid::Cid;
    use std::str::FromStr;
    
    log::info!("验证DID文档完整性与CID绑定（支持多种哈希算法）");
    
    // 1. 不再分配完整 JSON 字符串：通过 DigestWriter 将序列化字节直接喂给哈希器，
    //    serde_json::to_writer 与 to_string 输出字节一致，哈希结果完全相同。
    log::debug!("  使用流式序列化计算DID文档哈希");

    // 2. 解析CID
    let cid = Cid::from_str(expected_cid)
        .context("解析CID失败")?;
    
    log::debug!("  CID版本: {:?}", cid.version());
    log::debug!("  CID codec: {:?}", cid.codec());
    
    // 3. 提取CID的multihash部分
    let multihash = cid.hash();
    let hash_code = multihash.code();
    let hash_digest = multihash.digest();
    
    log::debug!("  Multihash code: 0x{:x}", hash_code);
    log::debug!("  Multihash digest: {:?}", hash_digest);
    
    // 4. 根据哈希算法计算文档哈希（流式序列化 + 定长栈缓冲，零 JSON 堆分配）
    let mut buf = [0u8; 64];
    let computed_hash: &[u8] = match hash_code {
        0x12 => {
            // SHA-256
            log::debug!("  使用SHA-256计算哈希");
            let mut w = DigestWriter(Sha256::new());
            serde_json::to_writer(&mut w, did_doc).context("序列化DID文档失败")?;
            let d = w.0.finalize();
            buf[..d.len()].copy_from_slice(&d);
            &buf[..d.len()]
        }
        0x13 => {
            // SHA-512
            log::debug!("  使用SHA-512计算哈希");
            let mut w = DigestWriter(Sha512::new());
            serde_json::to_writer(&mut w, did_doc).context("序列化DID文档失败")?;
            let d = w.0.finalize();
            buf[..d.len()].copy_from_slice(&d);
            &buf[..d.len()]
        }
        0xb220 => {
            // Blake2b-512
            log::debug!("  使用Blake2b-512计算哈希");
            let mut w = DigestWriter(Blake2b512::new());
            serde_json::to_writer(&mut w, did_doc).context("序列化DID文档失败")?;
            let d = w.0.finalize();
            buf[..d.len()].copy_from_slice(&d);
            &buf[..d.len()]
        }
        0xb260 => {
            // Blake2s-256
            log::debug!("  使用Blake2s-256计算哈希");
            let mut w = DigestWriter(Blake2s256::new());
            serde_json::to_writer(&mut w, did_doc).context("序列化DID文档失败")?;
            let d = w.0.finalize();
            buf[..d.len()].copy_from_slice(&d);
            &buf[..d.len()]
        }
        _ => {
            log::warn!("  ⚠️ 不支持的哈希算法: 0x{:x}", hash_code);
            // 默认使用SHA-256
            log::debug!("  回退到SHA-256");
            let mut w = DigestWriter(Sha256::new());
            serde_json::to_writer(&mut w, did_doc).context("序列化DID文档失败")?;
            let d = w.0.finalize();
            buf[..d.len()].copy_from_slice(&d);
            &buf[..d.len()]
        }
    };

    log::debug!("  计算的哈希: {:?}", computed_hash);

    // 5. 比较哈希值
    let hashes_match = computed_hash == hash_digest;

    if hashes_match {
        log::info!("✅ DID文档哈希与CID匹配");
    } else {
        log::warn!("❌ DID文档哈希与CID不匹配");
        log::debug!("  预期: {:?}, 实际: {:?}, 哈希算法: 0x{:x}", hash_digest, computed_hash, hash_code);
    }
    
    Ok(hashes_match)
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::identity::Keypair as LibP2PKeypair;
    
    #[test]
    fn test_build_did_document() {
        let keypair = KeyPair::generate().unwrap();
        let libp2p_keypair = LibP2PKeypair::generate_ed25519();
        let peer_id = PeerId::from(libp2p_keypair.public());
        
        let ipfs_client = IpfsClient::new(None, None, None, None, 30);
        let builder = DIDBuilder::new(ipfs_client);
        
        let signing_key = SigningKey::from_bytes(&keypair.private_key);
        let encrypted_peer_id = encrypt_peer_id(&signing_key, &peer_id).unwrap();
        
        let did_doc = builder.build_did_document(&keypair, &encrypted_peer_id).unwrap();
        
        assert_eq!(did_doc.id, keypair.did);
        assert_eq!(did_doc.verification_method.len(), 1);
        assert!(did_doc.service.is_some());
        
        println!("✓ DID文档构建测试通过");
        println!("  DID: {}", did_doc.id);
    }

    #[test]
    fn test_phone_service_in_did_document() {
        let keypair = KeyPair::generate().unwrap();
        let libp2p_keypair = LibP2PKeypair::generate_ed25519();
        let peer_id = PeerId::from(libp2p_keypair.public());

        let ipfs_client = IpfsClient::new(None, None, None, None, 30);
        let mut builder = DIDBuilder::new(ipfs_client);
        builder.add_phone_service("+8613800138000");

        let signing_key = SigningKey::from_bytes(&keypair.private_key);
        let encrypted_peer_id = encrypt_peer_id(&signing_key, &peer_id).unwrap();
        let did_doc = builder.build_did_document(&keypair, &encrypted_peer_id).unwrap();

        let phone_service = did_doc
            .service
            .as_ref()
            .unwrap()
            .iter()
            .find(|service| service.service_type == "phone")
            .expect("DID 文档应包含 phone 服务");

        assert_eq!(
            phone_service.service_endpoint.get("phoneNumber").and_then(|v| v.as_str()),
            Some("+8613800138000")
        );
        assert_eq!(phone_service.id, "#phone");
    }

    #[test]
    fn test_multiple_phone_services_in_did_document() {
        let keypair = KeyPair::generate().unwrap();
        let libp2p_keypair = LibP2PKeypair::generate_ed25519();
        let peer_id = PeerId::from(libp2p_keypair.public());
        let ipfs_client = IpfsClient::new(None, None, None, None, 30);
        let mut builder = DIDBuilder::new(ipfs_client);
        builder.add_phone_services(&[
            "+8613800138000".to_string(),
            "+8613912345678".to_string(),
            "+8613800138000".to_string(),
        ]);

        let signing_key = SigningKey::from_bytes(&keypair.private_key);
        let encrypted = encrypt_peer_id(&signing_key, &peer_id).unwrap();
        let did_doc = builder.build_did_document(&keypair, &encrypted).unwrap();
        let phones: Vec<_> = did_doc
            .service
            .as_ref()
            .unwrap()
            .iter()
            .filter(|s| s.service_type == "phone")
            .collect();
        assert_eq!(phones.len(), 2);
        assert_eq!(phones[0].id, "#phone");
        assert_eq!(phones[0].service_endpoint["phoneNumber"], "+8613800138000");
        assert_eq!(phones[1].id, "#phone-2");
        assert_eq!(phones[1].service_endpoint["phoneNumber"], "+8613912345678");
    }

    #[test]
    fn test_digest_writer_matches_string_serialization() {
        use sha2::{Sha256, Digest};

        let keypair = KeyPair::generate().unwrap();
        let ipfs_client = IpfsClient::new(None, None, None, None, 30);
        let builder = DIDBuilder::new(ipfs_client);
        let libp2p_keypair = LibP2PKeypair::generate_ed25519();
        let peer_id = PeerId::from(libp2p_keypair.public());
        let signing_key = SigningKey::from_bytes(&keypair.private_key);
        let encrypted = encrypt_peer_id(&signing_key, &peer_id).unwrap();
        let doc = builder.build_did_document(&keypair, &encrypted).unwrap();

        let json = serde_json::to_string(&doc).unwrap();
        let expected = Sha256::digest(json.as_bytes());
        let mut w = DigestWriter(Sha256::new());
        serde_json::to_writer(&mut w, &doc).unwrap();
        assert_eq!(
            w.0.finalize().as_slice(),
            expected.as_slice(),
            "流式序列化哈希必须与先 to_string 再哈希完全一致"
        );
    }
}

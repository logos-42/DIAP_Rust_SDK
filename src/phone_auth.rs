//! 手机号账号登录闭环（OTP + 签名挑战 + 密钥恢复绑定）。
//!
//! 依赖 [`crate::phone_index::PhoneIndex`] 完成手机号 → DID 反查与唯一性约束。
//!
//! - **A（OTP 路径）**：[`PhoneAccountManager::register_with_otp`] 注册并写入索引；
//!   [`PhoneAccountManager::login_with_otp`] 用一次性验证码登录；
//!   [`PhoneAccountManager::recover_with_otp`] 用 OTP 证明手机号控制权后换绑新 DID/公钥。
//!   注意：换绑是「手机号账号接管」，**不能**恢复旧 DID 的私钥。
//! - **B（签名挑战路径）**：[`PhoneAccountManager::issue_login_challenge`] 反查 DID 并签发
//!   一次性挑战；[`PhoneAccountManager::verify_login_challenge`] 用 Ed25519 验签确认私钥归属。
//!
//! 验证码下发通过 [`OtpSender`] 抽象；内置 [`MemoryOtpSender`] 仅用于测试/本地开发，
//! 生产环境应实现真实短信网关。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use dashmap::DashMap;
use ed25519_dalek::{Signature, Signer, Verifier, SigningKey, VerifyingKey};
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::did_builder::{get_did_document_from_cid, DIDDocument};
use crate::identity_manager::{AgentInfo, IdentityManager, IdentityRegistration};
use crate::ipfs_client::IpfsClient;
use crate::key_manager::KeyPair;
use crate::phone::normalize_phone_number;
use crate::phone_index::{
    check_bindable, PhoneBinding, PhoneIndex, PhoneIndexError,
};

/// 手机号账号错误。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PhoneAuthError {
    #[error("手机号格式无效: {0}")]
    InvalidPhone(String),
    #[error("手机号未绑定: {0}")]
    NotFound(String),
    #[error("手机号已被其他 DID 绑定: {0}")]
    AlreadyBound(String),
    #[error("验证码无效、已过期或尝试次数过多")]
    InvalidOtp,
    #[error("验证码请求过于频繁，请稍后重试")]
    RateLimited,
    #[error("验证码发送失败: {0}")]
    OtpDelivery(String),
    #[error("登录挑战不存在、已过期或已使用")]
    InvalidChallenge,
    #[error("挑战签名验证失败")]
    SignatureInvalid,
    #[error("DID 与绑定记录不匹配")]
    DidMismatch,
    #[error("手机号索引错误: {0}")]
    Index(String),
    #[error("身份注册失败: {0}")]
    Registration(String),
}

impl From<PhoneIndexError> for PhoneAuthError {
    fn from(err: PhoneIndexError) -> Self {
        match err {
            PhoneIndexError::InvalidPhone(e) => Self::InvalidPhone(e),
            PhoneIndexError::AlreadyBound(e) => Self::AlreadyBound(e),
            PhoneIndexError::NotFound(e) => Self::NotFound(e),
            PhoneIndexError::DidMismatch => Self::DidMismatch,
            PhoneIndexError::Storage(e) => Self::Index(e),
        }
    }
}

/// 验证码目的（决定对索引绑定状态的预检方向）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OtpPurpose {
    /// 注册新手机号：要求索引中未绑定到其他 DID。
    Register,
    /// 登录或恢复：要求索引中已存在绑定。
    LoginOrRecover,
}

/// 验证码下发后端。
pub trait OtpSender: Send + Sync {
    /// 发送 `code` 到 `phone_e164`（E.164），`expires_in_secs` 为有效期。
    fn send_otp(
        &self,
        phone_e164: &str,
        code: &str,
        expires_in_secs: u64,
    ) -> Result<(), PhoneAuthError>;
}

/// 内存验证码下发器（仅用于测试/本地开发，验证码可从内存读取）。
///
/// 生产环境请实现 [`OtpSender`] 接入短信网关，切勿在服务端暴露验证码读取接口。
#[derive(Default)]
pub struct MemoryOtpSender {
    codes: DashMap<String, String>,
}

impl MemoryOtpSender {
    pub fn new() -> Self {
        Self::default()
    }

    /// 取出最近一次下发的验证码（仅测试/开发用）。
    pub fn take_code(&self, phone_e164: &str) -> Option<String> {
        self.codes.remove(phone_e164).map(|(_, code)| code)
    }
}

impl OtpSender for MemoryOtpSender {
    fn send_otp(
        &self,
        phone_e164: &str,
        code: &str,
        _expires_in_secs: u64,
    ) -> Result<(), PhoneAuthError> {
        self.codes.insert(phone_e164.to_string(), code.to_string());
        Ok(())
    }
}

/// 公开 DID 文档解析器（换绑旧号兜底反查用）。
///
/// 实现方可从 IPFS/网关/本地缓存读取指定 CID 的 DID 文档；
/// 只有文档中 `service[type=phone].serviceEndpoint.phoneNumber` 仍包含该号码时，
/// 旧号才允许通过兜底路径登录。
pub trait DidDocumentResolver: Send + Sync {
    fn resolve(&self, cid: &str) -> Result<DIDDocument, String>;
}

/// 基于 IPFS 客户端的 DID 文档解析器。
///
/// 首次兜底解析时懒创建一个专用单线程 Tokio 运行时，因此可在同步 API 与
/// Tokio 异步上下文中使用，不干扰调用方运行时。
pub struct IpfsDidDocumentResolver {
    ipfs_client: IpfsClient,
    runtime: std::sync::Mutex<Option<tokio::runtime::Runtime>>,
}

impl IpfsDidDocumentResolver {
    pub fn new(ipfs_client: IpfsClient) -> Self {
        Self {
            ipfs_client,
            runtime: std::sync::Mutex::new(None),
        }
    }
}

impl Drop for IpfsDidDocumentResolver {
    fn drop(&mut self) {
        // 异步上下文中不允许同步 drop Tokio Runtime，使用非阻塞关闭
        if let Ok(mut guard) = self.runtime.lock() {
            if let Some(runtime) = guard.take() {
                runtime.shutdown_background();
            }
        }
    }
}

impl DidDocumentResolver for IpfsDidDocumentResolver {
    fn resolve(&self, cid: &str) -> Result<DIDDocument, String> {
        let mut guard = self.runtime.lock().expect("DID 文档反查运行时锁已损坏");
        let runtime = guard.get_or_insert_with(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("无法创建 DID 文档反查运行时")
        });
        // 在独立线程中 block_on，避免在 Tokio 异步上下文内触发 runtime 嵌套限制
        let ipfs_client = &self.ipfs_client;
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    runtime.block_on(get_did_document_from_cid(ipfs_client, cid))
                })
                .join()
                .expect("DID 文档反查线程异常")
        })
        .map_err(|e| e.to_string())
    }
}

/// 手机号账号策略配置。
#[derive(Debug, Clone)]
pub struct PhoneAccountConfig {
    /// 验证码有效期（秒），默认 300。
    pub otp_ttl_secs: u64,
    /// 同号码重发冷却（秒），默认 60。
    pub otp_resend_cooldown_secs: u64,
    /// 验证码最大错误尝试次数，默认 5。
    pub otp_max_attempts: u32,
    /// 登录挑战有效期（秒），默认 300。
    pub challenge_ttl_secs: u64,
    /// 换绑旧号 DID 文档反查兜底的最大重试轮数（默认 2）。
    pub document_fallback_retries: u32,
}

impl Default for PhoneAccountConfig {
    fn default() -> Self {
        Self {
            otp_ttl_secs: 300,
            otp_resend_cooldown_secs: 60,
            otp_max_attempts: 5,
            challenge_ttl_secs: 300,
            document_fallback_retries: 2,
        }
    }
}

/// 验证码请求结果（不下发验证码明文给调用方）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtpRequest {
    pub phone_e164: String,
    pub purpose: OtpPurpose,
    pub expires_in_secs: u64,
}

/// 登录挑战（客户端用私钥对 [`challenge_signing_bytes`] 签名）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginChallenge {
    pub challenge_id: String,
    pub phone_e164: String,
    pub did: String,
    pub nonce_hex: String,
    pub expires_at: u64,
}

/// 登录方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoginMethod {
    /// OTP 验证码登录（证明手机号控制权）。
    Otp,
    /// Ed25519 签名挑战登录（证明 DID 私钥归属）。
    SignatureChallenge,
}

/// 登录会话（不含任何私密凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginSession {
    pub phone_e164: String,
    pub did: String,
    pub cid: String,
    pub public_key_hex: String,
    pub method: LoginMethod,
    pub logged_in_at: String,
}

/// 手机号注册/恢复结果。
#[derive(Debug, Clone)]
pub struct PhoneAccountRegistration {
    pub registration: IdentityRegistration,
    pub binding: PhoneBinding,
}

#[derive(Debug, Clone)]
struct OtpRecord {
    code: String,
    expires_at: u64,
    attempts: u32,
    last_sent_at: u64,
}

#[derive(Debug, Clone)]
struct ChallengeRecord {
    challenge: LoginChallenge,
    public_key_hex: String,
}

/// 换绑旧号的文档反查线索（仅公开信息，不含私钥；不含旧 CID 以避免旧文档永久有效）。
#[derive(Debug, Clone)]
struct ReplacedPhoneHint {
    did: String,
    public_key_hex: String,
}

/// 检查公开 DID 文档是否仍声明了指定 E.164 手机号。
fn did_document_contains_phone(doc: &DIDDocument, phone_e164: &str) -> bool {
    doc.service.as_ref().is_some_and(|services| {
        services.iter().any(|service| {
            service.service_type == "phone"
                && service
                    .service_endpoint
                    .get("phoneNumber")
                    .and_then(|value| value.as_str())
                    .and_then(|phone| normalize_phone_number(phone, None).ok())
                    .as_deref()
                    == Some(phone_e164)
        })
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// 无偏随机整数 `[0, n)`。
fn random_u32_below(n: u32) -> u32 {
    let limit = u32::MAX - (u32::MAX % n);
    loop {
        let mut buf = [0u8; 4];
        getrandom::fill(&mut buf).expect("OS randomness unavailable");
        let value = u32::from_le_bytes(buf);
        if value < limit {
            return value % n;
        }
    }
}

fn generate_otp() -> String {
    format!("{:06}", random_u32_below(1_000_000))
}

/// 常量时间比较（验证码与摘要均为定长 ASCII）。
fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 构造挑战签名消息（域分隔 + 换行分隔，字段均无换行，避免歧义）。
pub fn challenge_signing_bytes(challenge: &LoginChallenge) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(128);
    bytes.extend_from_slice(b"DIAP_PHONE_LOGIN_V1\n");
    bytes.extend_from_slice(challenge.challenge_id.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(challenge.phone_e164.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(challenge.did.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(challenge.nonce_hex.as_bytes());
    bytes
}

/// 客户端辅助：使用 DID 私钥对登录挑战签名。
pub fn sign_login_challenge(
    challenge: &LoginChallenge,
    keypair: &KeyPair,
) -> Result<Vec<u8>, PhoneAuthError> {
    let signing_key = SigningKey::from_bytes(&keypair.private_key);
    let signature: Signature = signing_key.sign(&challenge_signing_bytes(challenge));
    Ok(signature.to_bytes().to_vec())
}

/// 手机号账号管理器：统一 OTP 注册/登录/恢复与签名挑战登录。
pub struct PhoneAccountManager {
    index: Arc<dyn PhoneIndex>,
    otp_sender: Arc<dyn OtpSender>,
    identity_manager: Option<Arc<IdentityManager>>,
    config: PhoneAccountConfig,
    otp_codes: DashMap<String, OtpRecord>,
    challenges: DashMap<String, ChallengeRecord>,
    /// 换绑旧号的文档反查线索：phone_e164 -> ReplacedPhoneHint
    replaced_phones: DashMap<String, ReplacedPhoneHint>,
    /// 公开 DID 文档解析器；为空时不做文档反查兜底
    document_resolver: Option<Arc<dyn DidDocumentResolver>>,
}

impl PhoneAccountManager {
    /// 创建账号管理器。
    ///
    /// `identity_manager` 为 `None` 时仅支持索引绑定、登录与换绑，不支持发布 DID 文档；
    /// 若配置了 `identity_manager`，换绑旧号登录会自动以其 IPFS 客户端反查公开 DID 文档兜底。
    pub fn new(
        index: Arc<dyn PhoneIndex>,
        otp_sender: Arc<dyn OtpSender>,
        identity_manager: Option<Arc<IdentityManager>>,
        config: PhoneAccountConfig,
    ) -> Self {
        let document_resolver = identity_manager.as_ref().map(|im| {
            Arc::new(IpfsDidDocumentResolver::new(im.ipfs_client().clone()))
                as Arc<dyn DidDocumentResolver>
        });
        Self {
            index,
            otp_sender,
            identity_manager,
            config,
            otp_codes: DashMap::new(),
            challenges: DashMap::new(),
            replaced_phones: DashMap::new(),
            document_resolver,
        }
    }

    /// 使用默认策略创建账号管理器。
    pub fn with_defaults(
        index: Arc<dyn PhoneIndex>,
        otp_sender: Arc<dyn OtpSender>,
        identity_manager: Option<Arc<IdentityManager>>,
    ) -> Self {
        Self::new(index, otp_sender, identity_manager, PhoneAccountConfig::default())
    }

    /// 覆盖公开 DID 文档解析器（如接入本地缓存或自定义网关）。
    pub fn with_document_resolver(mut self, resolver: Arc<dyn DidDocumentResolver>) -> Self {
        self.document_resolver = Some(resolver);
        self
    }

    /// 底层手机号索引。
    pub fn index(&self) -> &dyn PhoneIndex {
        self.index.as_ref()
    }

    /// 解析手机号当前有效绑定。
    ///
    /// 先查主索引（正常路径零额外开销）；未命中且该号码属于换绑旧号时，
    /// 通过当前 DID 名下的公开 DID 文档反查兜底并做有界重试：
    /// 仅当文档仍声明该手机号时才返回绑定，文档重发移除旧号后自然失效。
    fn resolve_login_binding(&self, phone_e164: &str) -> Result<PhoneBinding, PhoneAuthError> {
        if let Some(binding) = self.index.get(phone_e164)? {
            return Ok(binding);
        }
        let hint = match self.replaced_phones.get(phone_e164) {
            Some(entry) => entry.clone(),
            None => return Err(PhoneAuthError::NotFound(phone_e164.to_string())),
        };
        let Some(resolver) = self.document_resolver.as_ref() else {
            return Err(PhoneAuthError::NotFound(phone_e164.to_string()));
        };
        // 只反查当前 DID 名下索引所指向的文档；绝不使用旧 CID（IPFS 内容不可变，旧文档会永久含旧号）
        let cids: Vec<String> = self
            .index
            .get_by_did(&hint.did)?
            .into_iter()
            .map(|binding| binding.cid)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if cids.is_empty() {
            return Err(PhoneAuthError::NotFound(phone_e164.to_string()));
        }

        let attempts = self.config.document_fallback_retries.max(1);
        let mut last_error = String::new();
        let mut resolved_doc = false;
        for _ in 0..attempts {
            for cid in &cids {
                match resolver.resolve(cid) {
                    Ok(doc) => {
                        resolved_doc = true;
                        if doc.id == hint.did && did_document_contains_phone(&doc, phone_e164) {
                            let now = Utc::now().to_rfc3339();
                            return Ok(PhoneBinding {
                                phone_e164: phone_e164.to_string(),
                                did: hint.did.clone(),
                                cid: cid.clone(),
                                public_key_hex: hint.public_key_hex.clone(),
                                bound_at: now.clone(),
                                updated_at: now,
                                recovery_count: 0,
                            });
                        }
                    }
                    Err(err) => last_error = err,
                }
            }
        }
        if resolved_doc {
            Err(PhoneAuthError::NotFound(phone_e164.to_string()))
        } else {
            Err(PhoneAuthError::Index(format!(
                "换绑旧号 DID 文档反查失败: {last_error}"
            )))
        }
    }

    /// 请求验证码；`default_region` 用于解析不含国际区号的输入（如 `"CN"`）。
    pub fn request_otp(
        &self,
        phone_input: &str,
        default_region: Option<&str>,
        purpose: OtpPurpose,
    ) -> Result<OtpRequest, PhoneAuthError> {
        let phone_e164 = normalize_phone_number(phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;

        match purpose {
            OtpPurpose::Register => {
                if let Some(existing) = self.index.get(&phone_e164)? {
                    return Err(PhoneAuthError::AlreadyBound(existing.phone_e164));
                }
            }
            OtpPurpose::LoginOrRecover => {
                // 允许换绑旧号在公开 DID 文档仍声明该号码时请求登录验证码
                self.resolve_login_binding(&phone_e164)?;
            }
        }

        let now = now_secs();
        if let Some(record) = self.otp_codes.get(&phone_e164) {
            if now.saturating_sub(record.last_sent_at) < self.config.otp_resend_cooldown_secs {
                return Err(PhoneAuthError::RateLimited);
            }
        }

        let code = generate_otp();
        self.otp_sender
            .send_otp(&phone_e164, &code, self.config.otp_ttl_secs)?;
        self.otp_codes.insert(
            phone_e164.clone(),
            OtpRecord {
                code,
                expires_at: now.saturating_add(self.config.otp_ttl_secs),
                attempts: 0,
                last_sent_at: now,
            },
        );

        Ok(OtpRequest {
            phone_e164,
            purpose,
            expires_in_secs: self.config.otp_ttl_secs,
        })
    }

    /// 验证并一次性消费验证码。
    pub fn verify_otp(
        &self,
        phone_input: &str,
        default_region: Option<&str>,
        code: &str,
    ) -> Result<(), PhoneAuthError> {
        let phone_e164 = normalize_phone_number(phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        self.verify_otp_e164(&phone_e164, code)
    }

    fn verify_otp_e164(&self, phone_e164: &str, code: &str) -> Result<(), PhoneAuthError> {
        let now = now_secs();
        let expired_or_exhausted = {
            let mut entry = self
                .otp_codes
                .get_mut(phone_e164)
                .ok_or(PhoneAuthError::InvalidOtp)?;
            if now > entry.expires_at || entry.attempts >= self.config.otp_max_attempts {
                true
            } else if constant_time_eq(&entry.code, code) {
                false
            } else {
                entry.attempts += 1;
                return Err(PhoneAuthError::InvalidOtp);
            }
        };
        // 先释放 DashMap 写锁，再删除同一 key，避免自死锁
        self.otp_codes.remove(phone_e164);
        if expired_or_exhausted {
            return Err(PhoneAuthError::InvalidOtp);
        }
        Ok(())
    }

    /// A：OTP 注册 —— 校验验证码、发布带 phone 服务的 DID 文档并写入手机号索引。
    pub async fn register_with_otp(
        &self,
        agent_info: &AgentInfo,
        keypair: &KeyPair,
        libp2p_peer_id: &PeerId,
        phone_input: &str,
        default_region: Option<&str>,
        otp: &str,
    ) -> Result<PhoneAccountRegistration, PhoneAuthError> {
        let identity = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| PhoneAuthError::Registration("未配置 IdentityManager".into()))?;
        let phone_e164 = normalize_phone_number(phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;

        self.verify_otp_e164(&phone_e164, otp)?;
        check_bindable(self.index.as_ref(), &phone_e164, &keypair.did)?;

        let registration = identity
            .register_identity_with_phone(
                agent_info,
                keypair,
                libp2p_peer_id,
                &phone_e164,
                None,
            )
            .await
            .map_err(|e| PhoneAuthError::Registration(e.to_string()))?;

        let binding = self.bind_verified_phone(&phone_e164, keypair, &registration.cid)?;
        Ok(PhoneAccountRegistration {
            registration,
            binding,
        })
    }

    /// A：仅写入索引绑定（需先完成 OTP 校验或由可信调用方保证所有权）。
    ///
    /// 适用于已有 DID 文档 CID、只需建立手机号索引的场景；同一手机号重复绑定不同 DID 会被拒绝。
    pub fn bind_verified_phone(
        &self,
        phone_e164: &str,
        keypair: &KeyPair,
        cid: &str,
    ) -> Result<PhoneBinding, PhoneAuthError> {
        let key = normalize_phone_number(phone_e164, None)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        let binding = PhoneBinding::new(key.clone(), keypair.did.clone(), cid.to_string(), hex::encode(keypair.public_key));
        self.index.bind(binding.clone())?;
        // 号码已被主索引重新绑定，清除旧的换绑兜底线索
        self.replaced_phones.remove(&key);
        Ok(binding)
    }

    /// A：OTP 登录 —— 校验验证码并通过索引反查 DID/CID（换绑旧号可走 DID 文档反查兜底）。
    pub fn login_with_otp(
        &self,
        phone_input: &str,
        default_region: Option<&str>,
        otp: &str,
    ) -> Result<LoginSession, PhoneAuthError> {
        let phone_e164 = normalize_phone_number(phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        self.verify_otp_e164(&phone_e164, otp)?;
        let binding = self.resolve_login_binding(&phone_e164)?;
        Ok(LoginSession {
            phone_e164,
            did: binding.did,
            cid: binding.cid,
            public_key_hex: binding.public_key_hex,
            method: LoginMethod::Otp,
            logged_in_at: Utc::now().to_rfc3339(),
        })
    }

    /// A：OTP 密钥恢复/换绑 —— 验证手机号所有权后把索引指向新 DID 与公钥。
    ///
    /// 注意：仅恢复「手机号 → 当前 DID」映射，不解密旧 DID 私钥；调用方应同时用新密钥
    /// 发布带 phone 服务的 DID 文档（或使用 [`Self::recover_with_otp`]）。
    pub fn recover_binding_with_otp(
        &self,
        phone_input: &str,
        default_region: Option<&str>,
        otp: &str,
        new_keypair: &KeyPair,
        new_cid: &str,
    ) -> Result<PhoneBinding, PhoneAuthError> {
        let phone_e164 = normalize_phone_number(phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        self.verify_otp_e164(&phone_e164, otp)?;
        // 确认手机号已绑定，避免未注册号码触发「恢复」
        if self.index.get(&phone_e164)?.is_none() {
            return Err(PhoneAuthError::NotFound(phone_e164));
        }
        let binding = self.index.update_binding(
            &phone_e164,
            &new_keypair.did,
            new_cid,
            &hex::encode(new_keypair.public_key),
        )?;
        Ok(binding)
    }

    /// A：完整密钥恢复 —— 用新密钥发布 DID 文档并把手机号索引换绑到新身份。
    pub async fn recover_with_otp(
        &self,
        agent_info: &AgentInfo,
        new_keypair: &KeyPair,
        libp2p_peer_id: &PeerId,
        phone_input: &str,
        default_region: Option<&str>,
        otp: &str,
    ) -> Result<PhoneAccountRegistration, PhoneAuthError> {
        let identity = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| PhoneAuthError::Registration("未配置 IdentityManager".into()))?;
        let phone_e164 = normalize_phone_number(phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;

        self.verify_otp_e164(&phone_e164, otp)?;
        if self.index.get(&phone_e164)?.is_none() {
            return Err(PhoneAuthError::NotFound(phone_e164));
        }

        let registration = identity
            .register_identity_with_phone(
                agent_info,
                new_keypair,
                libp2p_peer_id,
                &phone_e164,
                None,
            )
            .await
            .map_err(|e| PhoneAuthError::Registration(e.to_string()))?;

        let binding = self.index.update_binding(
            &phone_e164,
            &new_keypair.did,
            &registration.cid,
            &hex::encode(new_keypair.public_key),
        )?;
        Ok(PhoneAccountRegistration {
            registration,
            binding,
        })
    }

    /// C：为已有 DID 追加绑定手机号（需验证新手机号 OTP）。
    ///
    /// 同一 DID 可绑定多个号码，任一号码均可用于 OTP 登录与签名挑战登录；
    /// 手机号本身仍保持全局唯一（不能属于两个不同 DID）。
    pub fn attach_phone_with_otp(
        &self,
        keypair: &KeyPair,
        phone_input: &str,
        default_region: Option<&str>,
        otp: &str,
    ) -> Result<PhoneBinding, PhoneAuthError> {
        let phone_e164 = normalize_phone_number(phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        self.verify_otp_e164(&phone_e164, otp)?;

        let cid = match self.index.get(&phone_e164)? {
            Some(existing) if existing.did != keypair.did => {
                return Err(PhoneAuthError::AlreadyBound(phone_e164));
            }
            Some(existing) => existing.cid, // 同 DID 重复追加视为幂等刷新
            None => self
                .index
                .get_by_did(&keypair.did)?
                .first()
                .map(|b| b.cid.clone())
                .unwrap_or_default(),
        };
        self.bind_verified_phone(&phone_e164, keypair, &cid)
    }

    /// C：换手机绑定（需验证新手机号 OTP），原子解除旧号码并绑定新号码到同一 DID。
    ///
    /// 该方法只更新索引；若需同步更新公开 DID 文档，请使用
    /// [`Self::replace_phone_and_republish_with_otp`]。
    pub fn replace_phone_with_otp(
        &self,
        keypair: &KeyPair,
        old_phone_input: &str,
        new_phone_input: &str,
        default_region: Option<&str>,
        otp: &str,
    ) -> Result<PhoneBinding, PhoneAuthError> {
        let old_e164 = normalize_phone_number(old_phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        let new_e164 = normalize_phone_number(new_phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        self.verify_otp_e164(&new_e164, otp)?;

        let old_binding = self
            .index
            .get(&old_e164)?
            .ok_or_else(|| PhoneAuthError::NotFound(old_e164.clone()))?;
        if old_binding.did != keypair.did {
            return Err(PhoneAuthError::DidMismatch);
        }

        let pubkey_hex = hex::encode(keypair.public_key);
        let binding = self.index.replace_phone(
            &old_e164,
            &new_e164,
            &keypair.did,
            &old_binding.cid,
            &pubkey_hex,
        )?;
        // 记录旧号反查线索：若公开 DID 文档仍含旧号，旧号登录可兜底通过
        self.replaced_phones.insert(
            old_e164,
            ReplacedPhoneHint {
                did: keypair.did.clone(),
                public_key_hex: pubkey_hex,
            },
        );
        Ok(binding)
    }

    /// C：换手机绑定并重新发布 DID 文档（新号码集合不含旧号码，CID 同步刷新）。
    ///
    /// 新手机号 OTP 通过后，以该 DID 私钥重新发布包含全部当前手机号的 DID 文档，
    /// 再原子替换索引中的旧号码；其余手机号的索引 CID 同步刷新到新文档。
    pub async fn replace_phone_and_republish_with_otp(
        &self,
        agent_info: &AgentInfo,
        keypair: &KeyPair,
        libp2p_peer_id: &PeerId,
        old_phone_input: &str,
        new_phone_input: &str,
        default_region: Option<&str>,
        otp: &str,
    ) -> Result<PhoneAccountRegistration, PhoneAuthError> {
        let identity = self
            .identity_manager
            .as_ref()
            .ok_or_else(|| PhoneAuthError::Registration("未配置 IdentityManager".into()))?;
        let old_e164 = normalize_phone_number(old_phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        let new_e164 = normalize_phone_number(new_phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        self.verify_otp_e164(&new_e164, otp)?;

        let existing = self.index.get_by_did(&keypair.did)?;
        if !existing.iter().any(|b| b.phone_e164 == old_e164) {
            return Err(PhoneAuthError::NotFound(old_e164));
        }
        let mut phones: Vec<String> = existing
            .into_iter()
            .filter(|b| b.phone_e164 != old_e164)
            .map(|b| b.phone_e164)
            .collect();
        if !phones.contains(&new_e164) {
            phones.push(new_e164.clone());
        }
        let phone_refs: Vec<&str> = phones.iter().map(|s| s.as_str()).collect();
        let registration = identity
            .register_identity_with_phones(
                agent_info,
                keypair,
                libp2p_peer_id,
                &phone_refs,
                None,
            )
            .await
            .map_err(|e| PhoneAuthError::Registration(e.to_string()))?;

        let pubkey_hex = hex::encode(keypair.public_key);
        let binding = self.index.replace_phone(
            &old_e164,
            &new_e164,
            &keypair.did,
            &registration.cid,
            &pubkey_hex,
        )?;
        // 记录旧号线索；新文档不含旧号，后续文档反查会拒绝旧号登录
        self.replaced_phones.insert(
            old_e164,
            ReplacedPhoneHint {
                did: keypair.did.clone(),
                public_key_hex: pubkey_hex.clone(),
            },
        );
        // 同步其余手机号的 CID 到新发布的 DID 文档
        for other in self.index.get_by_did(&keypair.did)? {
            if other.phone_e164 != new_e164 {
                self.bind_verified_phone(&other.phone_e164, keypair, &registration.cid)?;
            }
        }
        Ok(PhoneAccountRegistration {
            registration,
            binding,
        })
    }

    /// C：按 DID 反查其名下所有手机号绑定。
    pub fn get_phones_by_did(&self, did: &str) -> Result<Vec<PhoneBinding>, PhoneAuthError> {
        Ok(self.index.get_by_did(did)?)
    }

    /// B：签发一次性签名挑战；手机号未绑定时返回 [`PhoneAuthError::NotFound`]。
    /// 换绑旧号若在公开 DID 文档中仍存在，可经文档反查兜底签发挑战。
    pub fn issue_login_challenge(
        &self,
        phone_input: &str,
        default_region: Option<&str>,
    ) -> Result<LoginChallenge, PhoneAuthError> {
        let phone_e164 = normalize_phone_number(phone_input, default_region)
            .map_err(|e| PhoneAuthError::InvalidPhone(e.to_string()))?;
        let binding = self.resolve_login_binding(&phone_e164)?;

        let mut nonce = [0u8; 32];
        getrandom::fill(&mut nonce).expect("OS randomness unavailable");
        let challenge = LoginChallenge {
            challenge_id: uuid::Uuid::new_v4().to_string(),
            phone_e164,
            did: binding.did,
            nonce_hex: hex::encode(nonce),
            expires_at: now_secs().saturating_add(self.config.challenge_ttl_secs),
        };
        self.challenges.insert(
            challenge.challenge_id.clone(),
            ChallengeRecord {
                challenge: challenge.clone(),
                public_key_hex: binding.public_key_hex,
            },
        );
        Ok(challenge)
    }

    /// B：验证挑战签名并返回登录会话；挑战一次性消费，重放会被拒绝。
    pub fn verify_login_challenge(
        &self,
        challenge_id: &str,
        signature: &[u8],
        public_key: &[u8],
    ) -> Result<LoginSession, PhoneAuthError> {
        let record = self
            .challenges
            .remove(challenge_id)
            .ok_or(PhoneAuthError::InvalidChallenge)?
            .1;
        let challenge = record.challenge;
        if now_secs() > challenge.expires_at {
            return Err(PhoneAuthError::InvalidChallenge);
        }

        let public_key_bytes: [u8; 32] = public_key
            .try_into()
            .map_err(|_| PhoneAuthError::SignatureInvalid)?;
        if hex::encode(public_key_bytes) != record.public_key_hex {
            return Err(PhoneAuthError::SignatureInvalid);
        }

        let binding = self.resolve_login_binding(&challenge.phone_e164)?;
        if binding.did != challenge.did || binding.public_key_hex != record.public_key_hex {
            return Err(PhoneAuthError::DidMismatch);
        }

        let verifying_key = VerifyingKey::from_bytes(&public_key_bytes)
            .map_err(|_| PhoneAuthError::SignatureInvalid)?;
        let sig_bytes: [u8; 64] = signature
            .try_into()
            .map_err(|_| PhoneAuthError::SignatureInvalid)?;
        verifying_key
            .verify(&challenge_signing_bytes(&challenge), &Signature::from_bytes(&sig_bytes))
            .map_err(|_| PhoneAuthError::SignatureInvalid)?;

        Ok(LoginSession {
            phone_e164: challenge.phone_e164,
            did: binding.did,
            cid: binding.cid,
            public_key_hex: binding.public_key_hex,
            method: LoginMethod::SignatureChallenge,
            logged_in_at: Utc::now().to_rfc3339(),
        })
    }

    /// 清理过期的验证码与挑战，返回清理条数。
    pub fn cleanup_expired(&self) -> usize {
        let now = now_secs();
        let mut removed = 0;
        self.otp_codes.retain(|_, record| {
            let keep = now <= record.expires_at;
            if !keep {
                removed += 1;
            }
            keep
        });
        self.challenges.retain(|_, record| {
            let keep = now <= record.challenge.expires_at;
            if !keep {
                removed += 1;
            }
            keep
        });
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::phone_index::{MemoryPhoneIndex, PhoneBinding};

    fn manager() -> (Arc<PhoneAccountManager>, Arc<MemoryOtpSender>, Arc<MemoryPhoneIndex>) {
        let index = Arc::new(MemoryPhoneIndex::new());
        let sender = Arc::new(MemoryOtpSender::new());
        let mgr = Arc::new(PhoneAccountManager::with_defaults(
            Arc::clone(&index) as Arc<dyn PhoneIndex>,
            Arc::clone(&sender) as Arc<dyn OtpSender>,
            None,
        ));
        (mgr, sender, index)
    }

    /// 无重发冷却的测试管理器（用于需要多次请求 OTP 的场景）。
    fn manager_no_cooldown() -> (Arc<PhoneAccountManager>, Arc<MemoryOtpSender>, Arc<MemoryPhoneIndex>) {
        let index = Arc::new(MemoryPhoneIndex::new());
        let sender = Arc::new(MemoryOtpSender::new());
        let mgr = Arc::new(PhoneAccountManager::new(
            Arc::clone(&index) as Arc<dyn PhoneIndex>,
            Arc::clone(&sender) as Arc<dyn OtpSender>,
            None,
            PhoneAccountConfig {
                otp_resend_cooldown_secs: 0,
                ..Default::default()
            },
        ));
        (mgr, sender, index)
    }

    fn preset_binding(index: &MemoryPhoneIndex, phone: &str, keypair: &KeyPair) {
        index
            .bind(PhoneBinding::new(
                phone.to_string(),
                keypair.did.clone(),
                "bafy-test-cid".to_string(),
                hex::encode(keypair.public_key),
            ))
            .unwrap();
    }

    struct MockResolver {
        calls: std::sync::atomic::AtomicUsize,
        fail_times: usize,
        doc: DIDDocument,
    }

    impl DidDocumentResolver for MockResolver {
        fn resolve(&self, _cid: &str) -> Result<DIDDocument, String> {
            let n = self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if n <= self.fail_times {
                return Err("transient ipfs error".into());
            }
            Ok(self.doc.clone())
        }
    }

    fn doc_with_phones(did: &str, phones: &[&str]) -> DIDDocument {
        use crate::did_builder::Service;
        DIDDocument {
            context: vec![],
            id: did.to_string(),
            verification_method: vec![],
            authentication: vec![],
            service: Some(
                phones
                    .iter()
                    .enumerate()
                    .map(|(idx, phone)| Service {
                        id: format!("#phone-{}", idx + 1),
                        service_type: "phone".to_string(),
                        service_endpoint: serde_json::json!({
                            "phoneNumber": phone,
                            "scheme": "tel",
                        }),
                        pubsub_topics: None,
                        network_addresses: None,
                    })
                    .collect(),
            ),
            created: String::new(),
        }
    }

    fn manager_with_resolver(
        resolver: Arc<dyn DidDocumentResolver>,
    ) -> (Arc<PhoneAccountManager>, Arc<MemoryOtpSender>, Arc<MemoryPhoneIndex>) {
        let index = Arc::new(MemoryPhoneIndex::new());
        let sender = Arc::new(MemoryOtpSender::new());
        let mgr = Arc::new(
            PhoneAccountManager::new(
                Arc::clone(&index) as Arc<dyn PhoneIndex>,
                Arc::clone(&sender) as Arc<dyn OtpSender>,
                None,
                PhoneAccountConfig {
                    otp_resend_cooldown_secs: 0,
                    ..Default::default()
                },
            )
            .with_document_resolver(resolver),
        );
        (mgr, sender, index)
    }

    #[test]
    fn otp_register_login_and_replay_protection() {
        let (mgr, sender, index) = manager();
        let kp = KeyPair::generate().unwrap();

        let req = mgr
            .request_otp("13800138000", Some("CN"), OtpPurpose::Register)
            .unwrap();
        assert_eq!(req.phone_e164, "+8613800138000");
        let code = sender.take_code("+8613800138000").unwrap();
        assert_eq!(code.len(), 6);

        // 冷却期内不可重发
        assert_eq!(
            mgr.request_otp("+8613800138000", Some("CN"), OtpPurpose::Register)
                .unwrap_err(),
            PhoneAuthError::RateLimited
        );
        // 错误验证码会导致 InvalidOtp，但不会消耗验证码
        assert_eq!(
            mgr.verify_otp("13800138000", Some("CN"), "000000")
                .unwrap_err(),
            PhoneAuthError::InvalidOtp
        );
        assert!(mgr.verify_otp("13800138000", Some("CN"), &code).is_ok());
        // 一次性：重放失败
        assert_eq!(
            mgr.verify_otp("13800138000", Some("CN"), &code)
                .unwrap_err(),
            PhoneAuthError::InvalidOtp
        );

        let binding = mgr
            .bind_verified_phone("+8613800138000", &kp, "bafy-test-cid")
            .unwrap();
        assert_eq!(binding.did, kp.did);
        assert!(index.get("+8613800138000").unwrap().is_some());
    }

    #[test]
    fn otp_login_and_signature_challenge_login() {
        let (mgr, sender, index) = manager();
        let kp = KeyPair::generate().unwrap();
        preset_binding(&index, "+8613800138000", &kp);

        // A：OTP 登录
        mgr.request_otp("13800138000", Some("CN"), OtpPurpose::LoginOrRecover)
            .unwrap();
        let code = sender.take_code("+8613800138000").unwrap();
        let otp_session = mgr
            .login_with_otp("13800138000", Some("CN"), &code)
            .unwrap();
        assert_eq!(otp_session.did, kp.did);
        assert_eq!(otp_session.method, LoginMethod::Otp);
        assert_eq!(otp_session.cid, "bafy-test-cid");

        // B：签名挑战登录
        let challenge = mgr
            .issue_login_challenge("13800138000", Some("CN"))
            .unwrap();
        let sig = sign_login_challenge(&challenge, &kp).unwrap();
        let session = mgr
            .verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
            .unwrap();
        assert_eq!(session.did, kp.did);
        assert_eq!(session.method, LoginMethod::SignatureChallenge);

        // 挑战一次性，重放失败
        assert_eq!(
            mgr.verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
                .unwrap_err(),
            PhoneAuthError::InvalidChallenge
        );
    }

    #[test]
    fn challenge_rejects_wrong_key_and_tampered_message() {
        let (mgr, _, index) = manager();
        let kp = KeyPair::generate().unwrap();
        let other = KeyPair::generate().unwrap();
        preset_binding(&index, "+8613800138000", &kp);

        let challenge = mgr
            .issue_login_challenge("+8613800138000", Some("CN"))
            .unwrap();
        let sig = sign_login_challenge(&challenge, &kp).unwrap();
        assert_eq!(
            mgr.verify_login_challenge(&challenge.challenge_id, &sig, &other.public_key)
                .unwrap_err(),
            PhoneAuthError::SignatureInvalid
        );

        let challenge2 = mgr
            .issue_login_challenge("+8613800138000", Some("CN"))
            .unwrap();
        let mut tampered = challenge2.clone();
        tampered.did = other.did.clone();
        let sig2 = sign_login_challenge(&tampered, &kp).unwrap();
        assert_eq!(
            mgr.verify_login_challenge(&challenge2.challenge_id, &sig2, &kp.public_key)
                .unwrap_err(),
            PhoneAuthError::SignatureInvalid
        );
    }

    #[test]
    fn otp_recovery_rebinds_to_new_did() {
        let (mgr, sender, index) = manager();
        let old_kp = KeyPair::generate().unwrap();
        let new_kp = KeyPair::generate().unwrap();
        preset_binding(&index, "+8613800138000", &old_kp);

        mgr.request_otp("13800138000", Some("CN"), OtpPurpose::LoginOrRecover)
            .unwrap();
        let code = sender.take_code("+8613800138000").unwrap();
        let binding = mgr
            .recover_binding_with_otp("13800138000", Some("CN"), &code, &new_kp, "bafy-new-cid")
            .unwrap();
        assert_eq!(binding.did, new_kp.did);
        assert_eq!(binding.cid, "bafy-new-cid");
        assert_eq!(binding.recovery_count, 1);
        assert!(index.get_by_did(&old_kp.did).unwrap().is_empty());

        // 换绑后，用旧 DID 签发挑战会被拒绝（DidMismatch）
        let stale_challenge = LoginChallenge {
            challenge_id: "stale".into(),
            phone_e164: "+8613800138000".into(),
            did: old_kp.did.clone(),
            nonce_hex: "00".into(),
            expires_at: now_secs() + 60,
        };
        mgr.challenges.insert(
            "stale".into(),
            ChallengeRecord {
                challenge: stale_challenge.clone(),
                public_key_hex: hex::encode(old_kp.public_key),
            },
        );
        let sig = sign_login_challenge(&stale_challenge, &old_kp).unwrap();
        assert_eq!(
            mgr.verify_login_challenge("stale", &sig, &old_kp.public_key)
                .unwrap_err(),
            PhoneAuthError::DidMismatch
        );
    }

    #[test]
    fn different_phones_map_to_distinct_accounts() {
        let (mgr, sender, index) = manager();
        let kp1 = KeyPair::generate().unwrap();
        let kp2 = KeyPair::generate().unwrap();
        // 两个不同号码互不影响，分别映射到独立 DID
        for (phone, kp, cid) in [
            ("+8613800138000", &kp1, "cid-1"),
            ("+8613912345678", &kp2, "cid-2"),
        ] {
            mgr.request_otp(phone, None, OtpPurpose::Register).unwrap();
            let code = sender.take_code(phone).unwrap();
            assert!(mgr.verify_otp(phone, None, &code).is_ok());
            mgr.bind_verified_phone(phone, kp, cid).unwrap();
        }

        assert_eq!(index.len(), 2);
        assert_eq!(index.get("+8613800138000").unwrap().unwrap().did, kp1.did);
        assert_eq!(index.get("+8613912345678").unwrap().unwrap().did, kp2.did);
        assert_eq!(
            mgr.request_otp("+8613800138000", None, OtpPurpose::Register)
                .unwrap_err(),
            PhoneAuthError::AlreadyBound("+8613800138000".into())
        );
    }

    #[test]
    fn attach_multiple_phones_and_replace_phone() {
        let (mgr, sender, index) = manager_no_cooldown();
        let kp = KeyPair::generate().unwrap();
        let other = KeyPair::generate().unwrap();
        preset_binding(&index, "+8613800138000", &kp);

        // 追加两个号码到同一 DID
        for phone in ["+8613912345678", "+8613700000000"] {
            mgr.request_otp(phone, None, OtpPurpose::Register).unwrap();
            let code = sender.take_code(phone).unwrap();
            let binding = mgr
                .attach_phone_with_otp(&kp, phone, None, &code)
                .unwrap();
            assert_eq!(binding.did, kp.did);
        }
        assert_eq!(mgr.get_phones_by_did(&kp.did).unwrap().len(), 3);
        assert_eq!(index.len(), 3);

        // 任一号码均可 OTP 登录与签名挑战登录
        for phone in ["+8613800138000", "+8613912345678", "+8613700000000"] {
            mgr.request_otp(phone, None, OtpPurpose::LoginOrRecover)
                .unwrap();
            let code = sender.take_code(phone).unwrap();
            assert_eq!(mgr.login_with_otp(phone, None, &code).unwrap().did, kp.did);
            let challenge = mgr.issue_login_challenge(phone, None).unwrap();
            let sig = sign_login_challenge(&challenge, &kp).unwrap();
            assert_eq!(
                mgr.verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
                    .unwrap()
                    .did,
                kp.did
            );
        }

        // 其他 DID 不能追加已占用的号码
        mgr.request_otp("+8613912345678", None, OtpPurpose::LoginOrRecover)
            .unwrap();
        let code = sender.take_code("+8613912345678").unwrap();
        assert_eq!(
            mgr.attach_phone_with_otp(&other, "+8613912345678", None, &code)
                .unwrap_err(),
            PhoneAuthError::AlreadyBound("+8613912345678".into())
        );

        // 换号：旧号解绑，新号绑定到同一 DID
        let new_phone = "+8613612345678";
        mgr.request_otp(new_phone, None, OtpPurpose::Register)
            .unwrap();
        let code = sender.take_code(new_phone).unwrap();
        let replaced = mgr
            .replace_phone_with_otp(&kp, "+8613800138000", new_phone, None, &code)
            .unwrap();
        assert_eq!(replaced.did, kp.did);
        assert!(index.get("+8613800138000").unwrap().is_none());
        assert_eq!(mgr.get_phones_by_did(&kp.did).unwrap().len(), 3);
        assert_eq!(mgr.get_phones_by_did(&kp.did).unwrap()[0].phone_e164, new_phone);

        // 旧号不再能登录，新号可以
        assert_eq!(
            mgr.issue_login_challenge("+8613800138000", None).unwrap_err(),
            PhoneAuthError::NotFound("+8613800138000".into())
        );
        let challenge = mgr.issue_login_challenge(new_phone, None).unwrap();
        let sig = sign_login_challenge(&challenge, &kp).unwrap();
        assert_eq!(
            mgr.verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
                .unwrap()
                .did,
            kp.did
        );

        // 非属主 DID 无法换号
        mgr.request_otp("+8613712345678", None, OtpPurpose::Register)
            .unwrap();
        let code = sender.take_code("+8613712345678").unwrap();
        assert_eq!(
            mgr.replace_phone_with_otp(&other, "+8613912345678", "+8613712345678", None, &code)
                .unwrap_err(),
            PhoneAuthError::DidMismatch
        );
    }

    #[test]
    fn expired_challenge_and_otp_are_rejected() {
        let (mgr, sender, index) = manager();
        let kp = KeyPair::generate().unwrap();
        preset_binding(&index, "+8613800138000", &kp);

        mgr.request_otp("+8613800138000", None, OtpPurpose::LoginOrRecover)
            .unwrap();
        let code = sender.take_code("+8613800138000").unwrap();
        if let Some(mut rec) = mgr.otp_codes.get_mut("+8613800138000") {
            rec.expires_at = now_secs().saturating_sub(1);
        }
        assert_eq!(
            mgr.verify_otp("+8613800138000", None, &code)
                .unwrap_err(),
            PhoneAuthError::InvalidOtp
        );

        let challenge = mgr
            .issue_login_challenge("+8613800138000", None)
            .unwrap();
        if let Some(mut rec) = mgr.challenges.get_mut(&challenge.challenge_id) {
            rec.challenge.expires_at = now_secs().saturating_sub(1);
        }
        let sig = sign_login_challenge(&challenge, &kp).unwrap();
        assert_eq!(
            mgr.verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
                .unwrap_err(),
            PhoneAuthError::InvalidChallenge
        );
        // 过期 OTP 与挑战在验证时均已即时删除；后台清理应无残留
        assert_eq!(mgr.cleanup_expired(), 0);

        // 未被消费的过期挑战由 cleanup_expired 清理
        let stale = LoginChallenge {
            challenge_id: "stale-expired".into(),
            phone_e164: "+8613800138000".into(),
            did: kp.did.clone(),
            nonce_hex: "aa".into(),
            expires_at: now_secs().saturating_sub(1),
        };
        mgr.challenges.insert(
            stale.challenge_id.clone(),
            ChallengeRecord {
                challenge: stale,
                public_key_hex: hex::encode(kp.public_key),
            },
        );
        assert_eq!(mgr.cleanup_expired(), 1);
    }

    #[test]
    fn replaced_phone_falls_back_to_did_document_and_retries() {
        let kp = KeyPair::generate().unwrap();
        let old_phone = "+8613800138000";
        let new_phone = "+8613912345678";
        // 公开 DID 文档仍声明旧号（仅索引换绑，未重发文档）
        let resolver = Arc::new(MockResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
            fail_times: 1, // 首次拉取瞬态失败，触发兜底重试
            doc: doc_with_phones(&kp.did, &[old_phone, new_phone]),
        });
        let (mgr, sender, index) = manager_with_resolver(
            Arc::clone(&resolver) as Arc<dyn DidDocumentResolver>
        );
        preset_binding(&index, old_phone, &kp);

        let req = mgr
            .request_otp(new_phone, None, OtpPurpose::Register)
            .unwrap();
        let code = sender.take_code(&req.phone_e164).unwrap();
        mgr.replace_phone_with_otp(&kp, old_phone, new_phone, None, &code)
            .unwrap();
        assert!(index.get(old_phone).unwrap().is_none());

        // 旧号仍可请求 OTP 并登录（经过 1 次瞬态失败后重试成功）
        let req = mgr
            .request_otp(old_phone, None, OtpPurpose::LoginOrRecover)
            .unwrap();
        assert!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
        let code = sender.take_code(&req.phone_e164).unwrap();
        let session = mgr.login_with_otp(old_phone, None, &code).unwrap();
        assert_eq!(session.did, kp.did);
        assert_eq!(session.method, LoginMethod::Otp);

        // 旧号签名挑战登录同样走文档反查兜底
        let challenge = mgr.issue_login_challenge(old_phone, None).unwrap();
        let sig = sign_login_challenge(&challenge, &kp).unwrap();
        let session = mgr
            .verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
            .unwrap();
        assert_eq!(session.did, kp.did);
        assert_eq!(session.method, LoginMethod::SignatureChallenge);
    }

    #[test]
    fn replaced_phone_denied_when_document_removes_old_number() {
        let kp = KeyPair::generate().unwrap();
        let old_phone = "+8613800138000";
        let new_phone = "+8613912345678";
        let resolver = Arc::new(MockResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
            fail_times: 0,
            doc: doc_with_phones(&kp.did, &[new_phone]), // 新文档已移除旧号
        });
        let (mgr, sender, index) = manager_with_resolver(
            Arc::clone(&resolver) as Arc<dyn DidDocumentResolver>
        );
        preset_binding(&index, old_phone, &kp);

        let req = mgr
            .request_otp(new_phone, None, OtpPurpose::Register)
            .unwrap();
        let code = sender.take_code(&req.phone_e164).unwrap();
        mgr.replace_phone_with_otp(&kp, old_phone, new_phone, None, &code)
            .unwrap();

        assert_eq!(
            mgr.request_otp(old_phone, None, OtpPurpose::LoginOrRecover)
                .unwrap_err(),
            PhoneAuthError::NotFound(old_phone.into())
        );
        assert_eq!(
            mgr.issue_login_challenge(old_phone, None).unwrap_err(),
            PhoneAuthError::NotFound(old_phone.into())
        );
    }

    #[test]
    fn primary_index_hit_skips_document_resolver() {
        let kp = KeyPair::generate().unwrap();
        let phone = "+8613800138000";
        let resolver = Arc::new(MockResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
            fail_times: 0,
            doc: doc_with_phones(&kp.did, &[phone]),
        });
        let (mgr, sender, index) = manager_with_resolver(
            Arc::clone(&resolver) as Arc<dyn DidDocumentResolver>
        );
        preset_binding(&index, phone, &kp);

        let req = mgr
            .request_otp(phone, None, OtpPurpose::LoginOrRecover)
            .unwrap();
        let code = sender.take_code(&req.phone_e164).unwrap();
        assert_eq!(mgr.login_with_otp(phone, None, &code).unwrap().did, kp.did);
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

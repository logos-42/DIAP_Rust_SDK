//! 手机号账号端到端测试：本地 mock IPFS 节点 + 真实 DID 发布 + A/B 登录闭环。

use std::sync::Arc;

use dashmap::DashMap;
use libp2p::identity::Keypair as LibP2PKeypair;
use libp2p::PeerId;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use diap_rs_sdk::did_builder::get_did_document_from_cid;
use diap_rs_sdk::identity_manager::{AgentInfo, IdentityManager};
use diap_rs_sdk::ipfs_client::IpfsClient;
use diap_rs_sdk::key_manager::KeyPair;
use diap_rs_sdk::phone_auth::{
    sign_login_challenge, LoginMethod, MemoryOtpSender, OtpPurpose, OtpSender,
    PhoneAccountConfig, PhoneAccountManager, PhoneAuthError,
};
use diap_rs_sdk::phone_index::{FilePhoneIndex, MemoryPhoneIndex, PhoneIndex};

fn agent_info(name: &str) -> AgentInfo {
    AgentInfo {
        name: name.to_string(),
        services: vec![],
        description: None,
        tags: None,
    }
}

fn peer_id() -> PeerId {
    PeerId::from(LibP2PKeypair::generate_ed25519().public())
}

/// 启动一个极简 IPFS HTTP API mock：POST /api/v0/add 计算真实 CIDv1(sha256,raw) 并保存内容，
/// GET /api/v0/cat?arg=<cid> 返回原文。
/// 独立运行时上的 mock IPFS 服务句柄，避免与同步 DID 文档反查共用运行时导致死锁。
struct MockServerHandle {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MockServerHandle {
    fn abort(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for MockServerHandle {
    fn drop(&mut self) {
        self.abort();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn start_mock_ipfs() -> (String, Arc<DashMap<String, String>>, MockServerHandle) {
    let store = Arc::new(DashMap::new());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    let store_clone = Arc::clone(&store);
    let stop_clone = Arc::clone(&stop);

    let thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let _ = addr_tx.send(addr);
            loop {
                if stop_clone.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let Ok(Ok((mut stream, _))) = tokio::time::timeout(
                    std::time::Duration::from_millis(100),
                    listener.accept(),
                )
                .await
                else {
                    continue;
                };
                let store = Arc::clone(&store_clone);
                tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let header_end = loop {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    if buf.len() > 4 * 1024 * 1024 {
                        return;
                    }
                };
                let header = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let first_line = header.lines().next().unwrap_or("");
                let content_length = header
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|l| l.split(':').nth(1))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while buf.len() - header_end < content_length {
                    let Ok(n) = stream.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let body = &buf[header_end..header_end + content_length];

                let (status, content_type, resp_body) = if first_line.starts_with("POST /api/v0/add") {
                    let boundary = header
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("content-type:"))
                        .and_then(|l| l.split("boundary=").nth(1))
                        .map(|s| s.trim().trim_matches('"').to_string())
                        .unwrap_or_default();
                    let body_str = String::from_utf8_lossy(body);
                    // 从 multipart/form-data 中取出 name="file" 的 DID 文档原文
                    let text = if boundary.is_empty() {
                        body_str.to_string()
                    } else {
                        let marker = format!("--{boundary}");
                        body_str
                            .split(&marker)
                            .find(|part| part.contains("name=\"file\""))
                            .and_then(|part| part.split_once("\r\n\r\n"))
                            .map(|(_, content)| content.trim_end_matches("\r\n").to_string())
                            .unwrap_or_default()
                    };
                    let digest = Sha256::digest(text.as_bytes());
                    let mh = multihash::Multihash::<64>::wrap(0x12, &digest).unwrap();
                    let cid = cid::Cid::new_v1(0x55, mh).to_string();
                    store.insert(cid.clone(), text.clone());
                    (
                        "200 OK",
                        "application/json",
                        serde_json::json!({ "Hash": cid, "Size": text.len().to_string() }).to_string(),
                    )
                } else if let Some(path) = first_line.split_whitespace().nth(1) {
                    let cid = path
                        .strip_prefix("/ipfs/")
                        .or_else(|| path.split("arg=").nth(1))
                        .unwrap_or("");
                    match store.get(cid) {
                        Some(content) => ("200 OK", "application/json", content.clone()),
                        None => ("404 Not Found", "text/plain", "not found".to_string()),
                    }
                } else {
                    ("400 Bad Request", "text/plain", "bad request".to_string())
                };

                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
    });
    let addr = addr_rx.await.unwrap();

    (format!("http://{addr}"), store, MockServerHandle { stop, thread: Some(thread) })
}

fn make_manager(
    api_url: String,
    index: Arc<dyn PhoneIndex>,
    sender: Arc<dyn OtpSender>,
) -> Arc<PhoneAccountManager> {
    let ipfs = IpfsClient::new_with_remote_node(api_url.clone(), api_url, 10);
    let identity = Arc::new(IdentityManager::new(ipfs));
    Arc::new(PhoneAccountManager::new(
        index,
        sender,
        Some(identity),
        PhoneAccountConfig {
            otp_resend_cooldown_secs: 0, // 便于测试多次请求
            ..Default::default()
        },
    ))
}

async fn request_code(mgr: &PhoneAccountManager, sender: &MemoryOtpSender, phone: &str, purpose: OtpPurpose) -> String {
    let req = mgr.request_otp(phone, None, purpose).unwrap();
    sender.take_code(&req.phone_e164).unwrap()
}

#[tokio::test]
async fn e2e_different_phones_register_login_and_recover() {
    let (api_url, _store, server) = start_mock_ipfs().await;
    let index = Arc::new(FilePhoneIndex::open(
        std::env::temp_dir().join(format!("diap_phone_e2e_{}.json", uuid::Uuid::new_v4())),
    )
    .unwrap());
    let sender = Arc::new(MemoryOtpSender::new());
    let mgr = make_manager(api_url.clone(), Arc::clone(&index) as Arc<dyn PhoneIndex>, Arc::clone(&sender) as Arc<dyn OtpSender>);

    let phone1 = "+8613800138000";
    let phone2 = "+8613912345678";
    let kp1 = KeyPair::generate().unwrap();
    let kp2 = KeyPair::generate().unwrap();

    // 1. 两个不同手机号分别注册为独立 DID 身份（A：OTP 注册）
    let code1 = request_code(&mgr, &sender, phone1, OtpPurpose::Register).await;
    let reg1 = mgr
        .register_with_otp(&agent_info("agent-1"), &kp1, &peer_id(), phone1, None, &code1)
        .await
        .unwrap();
    let code2 = request_code(&mgr, &sender, phone2, OtpPurpose::Register).await;
    let reg2 = mgr
        .register_with_otp(&agent_info("agent-2"), &kp2, &peer_id(), phone2, None, &code2)
        .await
        .unwrap();

    assert_eq!(reg1.registration.did, kp1.did);
    assert_eq!(reg2.registration.did, kp2.did);
    assert_ne!(reg1.registration.cid, reg2.registration.cid);
    for (reg, phone) in [(&reg1, phone1), (&reg2, phone2)] {
        let phone_service = reg
            .registration
            .did_document
            .service
            .as_ref()
            .unwrap()
            .iter()
            .find(|s| s.service_type == "phone")
            .unwrap();
        assert_eq!(phone_service.service_endpoint["phoneNumber"], phone);

        // 从 CID 拉回 DID 文档并校验内容寻址完整性
        let ipfs = IpfsClient::new_with_remote_node(api_url.clone(), api_url.clone(), 10);
        let fetched = get_did_document_from_cid(&ipfs, &reg.registration.cid)
            .await
            .unwrap();
        assert_eq!(fetched.id, reg.registration.did);
        assert_eq!(
            serde_json::to_value(&fetched).unwrap(),
            serde_json::to_value(&reg.registration.did_document).unwrap(),
            "CID 拉回的 DID 文档应与发布内容完全一致"
        );
    }

    // 2. 索引反查两个手机号 -> 两个不同 DID
    assert_eq!(index.get(phone1).unwrap().unwrap().did, kp1.did);
    assert_eq!(index.get(phone2).unwrap().unwrap().did, kp2.did);
    assert_eq!(index.len(), 2);

    // 3. A：OTP 登录
    let otp_code = request_code(&mgr, &sender, phone1, OtpPurpose::LoginOrRecover).await;
    let otp_session = mgr.login_with_otp(phone1, None, &otp_code).unwrap();
    assert_eq!(otp_session.did, kp1.did);
    assert_eq!(otp_session.cid, reg1.registration.cid);
    assert_eq!(otp_session.method, LoginMethod::Otp);

    // 4. B：签名挑战登录（两个账号互不干扰）
    for (phone, kp, reg) in [(phone1, &kp1, &reg1), (phone2, &kp2, &reg2)] {
        let challenge = mgr.issue_login_challenge(phone, None).unwrap();
        let sig = sign_login_challenge(&challenge, kp).unwrap();
        let session = mgr
            .verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
            .unwrap();
        assert_eq!(session.did, reg.registration.did);
        assert_eq!(session.cid, reg.registration.cid);
        assert_eq!(session.method, LoginMethod::SignatureChallenge);
        assert_eq!(
            mgr.verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
                .unwrap_err(),
            PhoneAuthError::InvalidChallenge
        );
    }

    // 5. A：密钥恢复绑定 —— phone1 换绑到新密钥
    let new_kp = KeyPair::generate().unwrap();
    let recover_code = request_code(&mgr, &sender, phone1, OtpPurpose::LoginOrRecover).await;
    let recovered = mgr
        .recover_with_otp(
            &agent_info("agent-1-recovered"),
            &new_kp,
            &peer_id(),
            phone1,
            None,
            &recover_code,
        )
        .await
        .unwrap();
    assert_eq!(recovered.binding.did, new_kp.did);
    assert_eq!(recovered.binding.recovery_count, 1);
    assert!(index.get_by_did(&kp1.did).unwrap().is_empty());
    assert_eq!(index.get(phone2).unwrap().unwrap().did, kp2.did); // phone2 不受影响

    // 新密钥可挑战登录，旧密钥被拒绝
    let challenge = mgr.issue_login_challenge(phone1, None).unwrap();
    let sig = sign_login_challenge(&challenge, &new_kp).unwrap();
    assert_eq!(
        mgr.verify_login_challenge(&challenge.challenge_id, &sig, &new_kp.public_key)
            .unwrap()
            .did,
        new_kp.did
    );
    let stale = mgr.issue_login_challenge(phone1, None).unwrap();
    let old_sig = sign_login_challenge(&stale, &kp1).unwrap();
    assert_eq!(
        mgr.verify_login_challenge(&stale.challenge_id, &old_sig, &kp1.public_key)
            .unwrap_err(),
        PhoneAuthError::SignatureInvalid
    );

    // 6. 文件索引持久化：重新打开后绑定仍在
    let reopened = FilePhoneIndex::open(index.path()).unwrap();
    assert_eq!(reopened.get(phone1).unwrap().unwrap().did, new_kp.did);
    assert_eq!(reopened.get(phone2).unwrap().unwrap().did, kp2.did);

    let _ = std::fs::remove_file(index.path());
    server.abort();
}

#[tokio::test]
async fn e2e_c_multiple_phones_and_change_phone() {
    let (api_url, _store, server) = start_mock_ipfs().await;
    let index = Arc::new(FilePhoneIndex::open(
        std::env::temp_dir().join(format!("diap_phone_c_{}.json", uuid::Uuid::new_v4())),
    )
    .unwrap());
    let sender = Arc::new(MemoryOtpSender::new());
    let mgr = make_manager(
        api_url.clone(),
        Arc::clone(&index) as Arc<dyn PhoneIndex>,
        Arc::clone(&sender) as Arc<dyn OtpSender>,
    );

    let kp = KeyPair::generate().unwrap();
    let phone_primary = "+8613800138000";
    let phone_second = "+8613912345678";
    let phone_third = "+8613700000000";
    let phone_new = "+8613612345678";

    // 1. 注册主号并追加两个手机号到同一 DID
    let code = request_code(&mgr, &sender, phone_primary, OtpPurpose::Register).await;
    let registered = mgr
        .register_with_otp(&agent_info("multi-phone"), &kp, &peer_id(), phone_primary, None, &code)
        .await
        .unwrap();
    for phone in [phone_second, phone_third] {
        let code = request_code(&mgr, &sender, phone, OtpPurpose::Register).await;
        let binding = mgr.attach_phone_with_otp(&kp, phone, None, &code).unwrap();
        assert_eq!(binding.did, kp.did);
    }
    assert_eq!(index.get_by_did(&kp.did).unwrap().len(), 3);

    // 2. 任一号码均可签名挑战登录
    for phone in [phone_primary, phone_second, phone_third] {
        let challenge = mgr.issue_login_challenge(phone, None).unwrap();
        let sig = sign_login_challenge(&challenge, &kp).unwrap();
        assert_eq!(
            mgr.verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
                .unwrap()
                .did,
            kp.did
        );
    }

    // 3. 换手机绑定 + 重新发布 DID 文档（旧号从索引与公开文档同时移除）
    let code = request_code(&mgr, &sender, phone_new, OtpPurpose::Register).await;
    let republished = mgr
        .replace_phone_and_republish_with_otp(
            &agent_info("multi-phone"),
            &kp,
            &peer_id(),
            phone_primary,
            phone_new,
            None,
            &code,
        )
        .await
        .unwrap();
    assert_eq!(republished.binding.phone_e164, phone_new);
    assert_eq!(republished.binding.did, kp.did);
    assert_ne!(republished.registration.cid, registered.registration.cid);

    let phone_numbers: Vec<&str> = republished
        .registration
        .did_document
        .service
        .as_ref()
        .unwrap()
        .iter()
        .filter(|s| s.service_type == "phone")
        .map(|s| s.service_endpoint["phoneNumber"].as_str().unwrap())
        .collect();
    assert_eq!(phone_numbers.len(), 3);
    assert!(phone_numbers.contains(&phone_new));
    assert!(phone_numbers.contains(&phone_second));
    assert!(phone_numbers.contains(&phone_third));
    assert!(!phone_numbers.contains(&phone_primary));

    // 从新 CID 拉回文档并确认内容一致
    let ipfs = IpfsClient::new_with_remote_node(api_url.clone(), api_url.clone(), 10);
    let fetched = get_did_document_from_cid(&ipfs, &republished.registration.cid)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&fetched).unwrap(),
        serde_json::to_value(&republished.registration.did_document).unwrap()
    );

    // 4. 索引中所有号码的 CID 均已刷新到新文档，旧号无法登录
    assert!(index.get(phone_primary).unwrap().is_none());
    let all = index.get_by_did(&kp.did).unwrap();
    assert_eq!(all.len(), 3);
    for binding in &all {
        assert_eq!(binding.cid, republished.registration.cid);
    }
    assert_eq!(
        mgr.issue_login_challenge(phone_primary, None).unwrap_err(),
        PhoneAuthError::NotFound(phone_primary.into())
    );

    // 新号与其他号均可 OTP + 签名挑战登录
    for phone in [phone_new, phone_second] {
        let code = request_code(&mgr, &sender, phone, OtpPurpose::LoginOrRecover).await;
        let session = mgr.login_with_otp(phone, None, &code).unwrap();
        assert_eq!(session.did, kp.did);
        assert_eq!(session.cid, republished.registration.cid);
        let challenge = mgr.issue_login_challenge(phone, None).unwrap();
        let sig = sign_login_challenge(&challenge, &kp).unwrap();
        assert_eq!(
            mgr.verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
                .unwrap()
                .did,
            kp.did
        );
    }

    // 5. 文件索引持久化
    let reopened = FilePhoneIndex::open(index.path()).unwrap();
    assert_eq!(reopened.get_by_did(&kp.did).unwrap().len(), 3);
    assert!(reopened.get(phone_new).unwrap().is_some());
    assert!(reopened.get(phone_primary).unwrap().is_none());

    let _ = std::fs::remove_file(index.path());
    server.abort();
}

#[tokio::test]
async fn e2e_memory_index_and_repeated_registration_conflict() {
    let (api_url, _store, server) = start_mock_ipfs().await;
    let index = Arc::new(MemoryPhoneIndex::new());
    let sender = Arc::new(MemoryOtpSender::new());
    let mgr = make_manager(api_url, index.clone(), sender.clone());

    let phone = "+8613800138000";
    let kp1 = KeyPair::generate().unwrap();

    let code = request_code(&mgr, &sender, phone, OtpPurpose::Register).await;
    mgr.register_with_otp(&agent_info("first"), &kp1, &peer_id(), phone, None, &code)
        .await
        .unwrap();

    // 同一手机号再次请求注册验证码应被拒绝（AlreadyBound）
    assert_eq!(
        mgr.request_otp(phone, None, OtpPurpose::Register).unwrap_err(),
        PhoneAuthError::AlreadyBound(phone.into())
    );
    assert_eq!(index.len(), 1);
    server.abort();
}

#[tokio::test]
async fn e2e_replaced_phone_falls_back_to_did_document() {
    let (api_url, _store, server) = start_mock_ipfs().await;
    let index = Arc::new(FilePhoneIndex::open(
        std::env::temp_dir().join(format!("diap_phone_fallback_{}.json", uuid::Uuid::new_v4())),
    )
    .unwrap());
    let sender = Arc::new(MemoryOtpSender::new());
    let mgr = make_manager(
        api_url.clone(),
        Arc::clone(&index) as Arc<dyn PhoneIndex>,
        Arc::clone(&sender) as Arc<dyn OtpSender>,
    );

    let kp = KeyPair::generate().unwrap();
    let phone_old = "+8613800138000";
    let phone_new = "+8613912345678";
    let phone_final = "+8613612345678";

    // 1. 注册旧号，公开 DID 文档包含旧号
    let code = request_code(&mgr, &sender, phone_old, OtpPurpose::Register).await;
    let registered = mgr
        .register_with_otp(&agent_info("fallback"), &kp, &peer_id(), phone_old, None, &code)
        .await
        .unwrap();

    // 2. 仅换索引，不重发 DID 文档
    let code = request_code(&mgr, &sender, phone_new, OtpPurpose::Register).await;
    mgr.replace_phone_with_otp(&kp, phone_old, phone_new, None, &code)
        .unwrap();
    assert!(index.get(phone_old).unwrap().is_none());

    // 3. 旧号经公开 DID 文档反查兜底，OTP 与签名挑战登录均成功
    let code = request_code(&mgr, &sender, phone_old, OtpPurpose::LoginOrRecover).await;
    let session = mgr.login_with_otp(phone_old, None, &code).unwrap();
    assert_eq!(session.did, kp.did);
    assert_eq!(session.cid, registered.registration.cid);

    let challenge = mgr.issue_login_challenge(phone_old, None).unwrap();
    let sig = sign_login_challenge(&challenge, &kp).unwrap();
    let session = mgr
        .verify_login_challenge(&challenge.challenge_id, &sig, &kp.public_key)
        .unwrap();
    assert_eq!(session.did, kp.did);

    // 4. 重发 DID 文档移除旧号后，兜底反查自然拒绝旧号登录
    let code = request_code(&mgr, &sender, phone_final, OtpPurpose::Register).await;
    mgr.replace_phone_and_republish_with_otp(
        &agent_info("fallback"),
        &kp,
        &peer_id(),
        phone_new,
        phone_final,
        None,
        &code,
    )
    .await
    .unwrap();
    assert_eq!(
        mgr.request_otp(phone_old, None, OtpPurpose::LoginOrRecover)
            .unwrap_err(),
        PhoneAuthError::NotFound(phone_old.into())
    );
    assert_eq!(
        mgr.issue_login_challenge(phone_old, None).unwrap_err(),
        PhoneAuthError::NotFound(phone_old.into())
    );

    let _ = std::fs::remove_file(index.path());
    server.abort();
}

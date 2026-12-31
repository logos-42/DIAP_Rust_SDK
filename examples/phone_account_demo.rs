//! 手机号账号演示：索引存储 + OTP 登录 + 签名挑战登录 + OTP 恢复换绑。
//! 无需网络或 IPFS：使用内存索引与内存验证码下发器（仅演示）。
//! 运行: cargo run --example phone_account_demo

use std::sync::Arc;

use diap_rs_sdk::phone_auth::{
    sign_login_challenge, LoginMethod, MemoryOtpSender, OtpPurpose, OtpSender,
    PhoneAccountManager,
};
use diap_rs_sdk::phone_index::{MemoryPhoneIndex, PhoneIndex};
use diap_rs_sdk::KeyPair;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let index = Arc::new(MemoryPhoneIndex::new());
    let sender = Arc::new(MemoryOtpSender::new());
    let accounts = PhoneAccountManager::with_defaults(
        Arc::clone(&index) as Arc<dyn PhoneIndex>,
        Arc::clone(&sender) as Arc<dyn OtpSender>,
        None,
    );

    // 两个不同手机号 → 两个独立 DID（真实注册时用 register_with_otp 发布 DID 文档）
    let kp_alice = KeyPair::generate()?;
    let kp_bob = KeyPair::generate()?;
    for (phone, kp, cid) in [
        ("+8613800138000", &kp_alice, "bafy-demo-alice"),
        ("+8613912345678", &kp_bob, "bafy-demo-bob"),
    ] {
        let req = accounts.request_otp(phone, None, OtpPurpose::Register)?;
        let code = sender.take_code(&req.phone_e164).unwrap();
        accounts.verify_otp(phone, None, &code)?;
        let binding = accounts.bind_verified_phone(phone, kp, cid)?;
        println!("注册成功: {} -> {} (CID: {})", binding.phone_e164, binding.did, binding.cid);
    }

    // A：OTP 登录
    let req = accounts.request_otp("13800138000", Some("CN"), OtpPurpose::LoginOrRecover)?;
    let code = sender.take_code(&req.phone_e164).unwrap();
    let session = accounts.login_with_otp("13800138000", Some("CN"), &code)?;
    println!(
        "OTP 登录: {} -> {} ({:?})",
        session.phone_e164, session.did, session.method
    );
    assert_eq!(session.method, LoginMethod::Otp);

    // B：签名挑战登录
    let challenge = accounts.issue_login_challenge("+8613912345678", None)?;
    let signature = sign_login_challenge(&challenge, &kp_bob)?;
    let session = accounts.verify_login_challenge(&challenge.challenge_id, &signature, &kp_bob.public_key)?;
    println!(
        "签名挑战登录: {} -> {} ({:?})",
        session.phone_e164, session.did, session.method
    );
    assert_eq!(session.method, LoginMethod::SignatureChallenge);

    // A：OTP 恢复换绑到新 DID（不解密旧私钥）
    let new_kp = KeyPair::generate()?;
    let req = accounts.request_otp("+8613800138000", None, OtpPurpose::LoginOrRecover)?;
    let code = sender.take_code(&req.phone_e164).unwrap();
    let recovered = accounts.recover_binding_with_otp(
        "+8613800138000", None, &code, &new_kp, "bafy-demo-alice-recovered",
    )?;
    println!(
        "恢复换绑: {} -> {} (恢复次数: {})",
        recovered.phone_e164, recovered.did, recovered.recovery_count
    );

    // C：同一 DID 追加多个手机号，任一号码均可登录
    let extra = "+8613700000000";
    let req = accounts.request_otp(extra, None, OtpPurpose::Register)?;
    let code = sender.take_code(&req.phone_e164).unwrap();
    accounts.attach_phone_with_otp(&new_kp, extra, None, &code)?;
    println!("当前 DID 名下手机号: {:?}", accounts.get_phones_by_did(&new_kp.did)?);

    // C：换手机绑定（旧号解绑、新号绑定到同一 DID）
    let replacement = "+8613612345678";
    let req = accounts.request_otp(replacement, None, OtpPurpose::Register)?;
    let code = sender.take_code(&req.phone_e164).unwrap();
    let swapped = accounts.replace_phone_with_otp(
        &new_kp, extra, replacement, None, &code,
    )?;
    println!("换手机绑定: {} -> {} (DID 不变: {})", extra, swapped.phone_e164, swapped.did);

    Ok(())
}

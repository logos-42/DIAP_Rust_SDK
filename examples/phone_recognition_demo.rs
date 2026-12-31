//! 手机号识别演示（不需要 IPFS/网络）
//! 运行: cargo run --example phone_recognition_demo

use diap_rs_sdk::phone::{extract_phone_numbers, normalize_phone_number};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let text = "联系电话：138-0013-8000，国际：+86 139 1234 5678";

    let numbers = extract_phone_numbers(text, Some("CN"));
    println!("从文本中识别到的手机号（E.164）:");
    for number in &numbers {
        println!("  {number}");
    }

    let normalized = normalize_phone_number("13800138000", Some("CN"))?;
    println!("\n单个号码规范化: {normalized}");

    Ok(())
}
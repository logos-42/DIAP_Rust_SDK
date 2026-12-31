//! 手机号识别与身份绑定。
//!
//! 提供手机号的解析、校验与 E.164 规范化，并可从任意文本中识别手机号。
//! 绑定到 DID 时使用 [`crate::identity_manager::IdentityManager::register_identity_with_phone`]：
//! 号码会先被规范化，然后作为 `phone` 服务写入 DID 文档，随 CID 固定并由 ZKP 覆盖。

use std::collections::HashSet;
use std::str::FromStr;
use std::sync::OnceLock;

use phonenumber::country::Id;
use regex::Regex;
use thiserror::Error;

/// 手机号识别/绑定错误。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PhoneError {
    /// 输入为空。
    #[error("手机号为空")]
    Empty,
    /// 默认地区代码无效（非 ISO 3166-1 两位字母代码）。
    #[error("地区代码无效: {0}")]
    InvalidRegion(String),
    /// 无法解析手机号。
    #[error("无法解析手机号: {0}")]
    Parse(String),
    /// 已解析但号码无效（未分配/不可用）。
    #[error("手机号无效: {0}")]
    Invalid(String),
}

/// 解析、校验并规范化手机号为 E.164 格式（以 `+` 开头、不含分隔符）。
///
/// `default_region` 用于解析不含国际区号的输入，应为 ISO 3166-1 两位字母代码
/// （例如 `"CN"`）；输入含 `+` 国际区号时会忽略该参数。
pub fn normalize_phone_number(
    input: &str,
    default_region: Option<&str>,
) -> Result<String, PhoneError> {
    let input = input.trim();
    if input.is_empty() {
        return Err(PhoneError::Empty);
    }

    let region = match default_region {
        Some(region) => Some(
            Id::from_str(region.trim())
                .map_err(|_| PhoneError::InvalidRegion(region.to_string()))?,
        ),
        None => None,
    };

    let parsed = phonenumber::parse(region, input)
        .map_err(|e| PhoneError::Parse(e.to_string()))?;

    if !phonenumber::is_valid(&parsed) {
        return Err(PhoneError::Invalid(input.to_string()));
    }

    Ok(phonenumber::format(&parsed).to_string())
}

fn number_pattern() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[+]?[0-9][0-9().\- ]{6,}[0-9]").expect("valid phone regex"))
}

/// 从文本中识别所有可解析且有效的手机号，按出现顺序去重，返回 E.164 格式。
pub fn extract_phone_numbers(input: &str, default_region: Option<&str>) -> Vec<String> {
    let re = number_pattern();
    let mut found = Vec::new();
    // HashSet 去重将 O(n²) 线性扫描降为均摊 O(n)，同时保持首次出现顺序
    let mut seen = HashSet::new();

    for mat in re.find_iter(input) {
        let candidate = mat.as_str().trim();
        if let Ok(number) = normalize_phone_number(candidate, default_region) {
            if seen.insert(number.clone()) {
                found.push(number);
            }
        }
    }

    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_intl_and_national() {
        assert_eq!(
            normalize_phone_number("+86 13800138000", None).unwrap(),
            "+8613800138000"
        );
        assert_eq!(
            normalize_phone_number("13800138000", Some("CN")).unwrap(),
            "+8613800138000"
        );
        assert_eq!(
            normalize_phone_number("138-0013-8000", Some("CN")).unwrap(),
            "+8613800138000"
        );
    }

    #[test]
    fn rejects_invalid_numbers() {
        assert!(normalize_phone_number("12345", Some("CN")).is_err());
        assert!(normalize_phone_number("+86138001380000", None).is_err());
        assert!(matches!(
            normalize_phone_number("11112345678", Some("CN")),
            Err(PhoneError::Invalid(_))
        ));
    }

    #[test]
    fn rejects_invalid_region() {
        assert_eq!(
            normalize_phone_number("13800138000", Some("XX")),
            Err(PhoneError::InvalidRegion("XX".into()))
        );
    }

    #[test]
    fn extracts_numbers_from_text() {
        let text = "联系电话：13800138000，国际：+86 139 1234 5678";
        let numbers = extract_phone_numbers(text, Some("CN"));
        assert_eq!(numbers.len(), 2);
        assert!(numbers.contains(&"+8613800138000".to_string()));
        assert!(numbers.contains(&"+8613912345678".to_string()));
    }

    #[test]
    fn extracts_and_dedupes() {
        let text = "13800138000 / +8613800138000";
        assert_eq!(
            extract_phone_numbers(text, Some("CN")),
            vec!["+8613800138000".to_string()]
        );
    }

    #[test]
    fn dedupes_large_input_preserving_order() {
        let text = vec![
            "+8613800138000", "+8613912345678", "+8613800138000",
            "+8613912345678", "+8613700000000", "+8613700000000",
        ].join(" / ");
        assert_eq!(
            extract_phone_numbers(&text, Some("CN")),
            vec![
                "+8613800138000".to_string(),
                "+8613912345678".to_string(),
                "+8613700000000".to_string(),
            ]
        );
    }
}
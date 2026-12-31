//! 手机号 → DID 索引存储。
//!
//! 该模块是手机号账号体系（OTP 注册/登录、签名挑战登录、密钥恢复绑定）的基础层：
//! 手机号经 E.164 规范化后作为唯一键，映射到 DID 文档 CID、DID 与 Ed25519 公钥。
//!
//! 索引只保存公钥等公开信息，**不保存私钥**；手机号属于隐私数据，文件后端以
//! 0600 权限保存并通过临时文件 + rename 原子替换。
//!
//! 后端通过 [`PhoneIndex`] trait 抽象，内置 [`MemoryPhoneIndex`] 与
//! [`FilePhoneIndex`]，也可接入数据库/分布式存储实现同一 trait。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use chrono::Utc;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::phone::normalize_phone_number;

/// 手机号索引错误。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PhoneIndexError {
    /// 手机号格式无效。
    #[error("手机号格式无效: {0}")]
    InvalidPhone(String),
    /// 该手机号已被其他 DID 绑定。
    #[error("手机号已被其他 DID 绑定: {0}")]
    AlreadyBound(String),
    /// 手机号未绑定。
    #[error("手机号未绑定: {0}")]
    NotFound(String),
    /// DID 与绑定记录不匹配。
    #[error("DID 与绑定记录不匹配")]
    DidMismatch,
    /// 存储层错误。
    #[error("手机号索引存储错误: {0}")]
    Storage(String),
}

/// 手机号绑定记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhoneBinding {
    /// E.164 规范化手机号（索引主键）。
    pub phone_e164: String,
    /// did:key 标识符。
    pub did: String,
    /// DID 文档 CID（用于按手机号拉取 DID 文档）。
    pub cid: String,
    /// Ed25519 公钥 hex（用于签名挑战登录验签）。
    pub public_key_hex: String,
    /// 首次绑定时间（RFC3339）。
    pub bound_at: String,
    /// 最近更新时间（RFC3339）。
    pub updated_at: String,
    /// 通过 OTP 恢复/换绑的次数。
    pub recovery_count: u32,
}

impl PhoneBinding {
    /// 创建一条新的绑定记录。
    pub fn new(
        phone_e164: String,
        did: String,
        cid: String,
        public_key_hex: String,
    ) -> Self {
        let now = Utc::now().to_rfc3339();
        Self {
            phone_e164,
            did,
            cid,
            public_key_hex,
            bound_at: now.clone(),
            updated_at: now,
            recovery_count: 0,
        }
    }
}

/// 可插拔的手机号索引存储后端。
///
/// 所有方法都要求线程安全；`bind` 对「同一手机号仅绑定一个 DID」提供原子保证。
pub trait PhoneIndex: Send + Sync {
    /// 绑定手机号到 DID。
    ///
    /// 同一手机号与同一 DID 重复绑定视为幂等刷新 CID；绑定到不同 DID 返回
    /// [`PhoneIndexError::AlreadyBound`]。
    fn bind(&self, binding: PhoneBinding) -> Result<(), PhoneIndexError>;

    /// 按手机号查询绑定记录。
    fn get(&self, phone_e164: &str) -> Result<Option<PhoneBinding>, PhoneIndexError>;

    /// 按 DID 查询其名下的所有手机号绑定。
    fn get_by_did(&self, did: &str) -> Result<Vec<PhoneBinding>, PhoneIndexError>;

    /// 恢复/换绑：把手机号映射到新的 DID、CID 与公钥，并递增恢复计数。
    ///
    /// 调用方须先完成手机号所有权验证（如 OTP）。该操作**不会**恢复旧 DID 私钥。
    fn update_binding(
        &self,
        phone_e164: &str,
        new_did: &str,
        new_cid: &str,
        new_public_key_hex: &str,
    ) -> Result<PhoneBinding, PhoneIndexError>;

    /// 解绑手机号；`did` 必须与当前绑定一致，否则返回 [`PhoneIndexError::DidMismatch`]。
    fn unbind(&self, phone_e164: &str, did: &str) -> Result<bool, PhoneIndexError>;

    /// 列出全部绑定记录。
    fn list(&self) -> Result<Vec<PhoneBinding>, PhoneIndexError>;
}

/// 校验并规范化索引键。
fn normalize_key(input: &str) -> Result<String, PhoneIndexError> {
    normalize_phone_number(input, None)
        .map_err(|e| PhoneIndexError::InvalidPhone(e.to_string()))
}

/// 内存索引（基于 DashMap，支持高并发读写）。
#[derive(Clone, Default)]
pub struct MemoryPhoneIndex {
    /// phone_e164 -> PhoneBinding
    bindings: Arc<DashMap<String, PhoneBinding>>,
    /// did -> 该 DID 名下的 phone_e164 集合
    by_did: Arc<DashMap<String, HashSet<String>>>,
}

impl MemoryPhoneIndex {
    /// 创建空的内存索引。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前绑定数量。
    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    /// 索引是否为空。
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// 清空索引。
    pub fn clear(&self) {
        self.bindings.clear();
        self.by_did.clear();
    }

    /// 从已有记录批量构建索引（用于持久化加载）。
    fn load_records(&self, records: Vec<PhoneBinding>) -> Result<(), PhoneIndexError> {
        for record in records {
            let key = normalize_key(&record.phone_e164)?;
            if self.bindings.contains_key(&key) {
                return Err(PhoneIndexError::AlreadyBound(key));
            }
            self.by_did
                .entry(record.did.clone())
                .or_default()
                .insert(key.clone());
            self.bindings.insert(key, record);
        }
        Ok(())
    }

    fn bind_inner(&self, binding: PhoneBinding) -> Result<(), PhoneIndexError> {
        let key = normalize_key(&binding.phone_e164)?;
        if let Some(mut existing) = self.bindings.get_mut(&key) {
            if existing.did != binding.did {
                return Err(PhoneIndexError::AlreadyBound(key));
            }
            // 同 DID 幂等刷新 CID / 公钥；bound_at 保持首次绑定时间
            existing.cid = binding.cid;
            existing.public_key_hex = binding.public_key_hex;
            existing.updated_at = binding.updated_at;
            return Ok(());
        }
        self.by_did
            .entry(binding.did.clone())
            .or_default()
            .insert(key.clone());
        self.bindings.insert(key, binding);
        Ok(())
    }

    fn get_inner(&self, phone_e164: &str) -> Result<Option<PhoneBinding>, PhoneIndexError> {
        let key = normalize_key(phone_e164)?;
        Ok(self.bindings.get(&key).map(|entry| entry.value().clone()))
    }

    fn get_by_did_inner(&self, did: &str) -> Result<Vec<PhoneBinding>, PhoneIndexError> {
        let mut result = Vec::new();
        if let Some(phones) = self.by_did.get(did) {
            for phone in phones.iter() {
                if let Some(binding) = self.bindings.get(phone) {
                    result.push(binding.value().clone());
                }
            }
        }
        result.sort_by(|a, b| a.phone_e164.cmp(&b.phone_e164));
        Ok(result)
    }

    fn update_binding_inner(
        &self,
        phone_e164: &str,
        new_did: &str,
        new_cid: &str,
        new_public_key_hex: &str,
    ) -> Result<PhoneBinding, PhoneIndexError> {
        let key = normalize_key(phone_e164)?;
        let mut entry = self
            .bindings
            .get_mut(&key)
            .ok_or_else(|| PhoneIndexError::NotFound(key.clone()))?;

        let old_did = entry.did.clone();
        entry.did = new_did.to_string();
        entry.cid = new_cid.to_string();
        entry.public_key_hex = new_public_key_hex.to_string();
        entry.updated_at = Utc::now().to_rfc3339();
        entry.recovery_count = entry.recovery_count.saturating_add(1);
        let updated = entry.clone();
        drop(entry);

        if old_did != new_did {
            if let Some(mut phones) = self.by_did.get_mut(&old_did) {
                phones.remove(&key);
            }
            self.by_did
                .entry(new_did.to_string())
                .or_default()
                .insert(key);
        }
        Ok(updated)
    }

    fn unbind_inner(&self, phone_e164: &str, did: &str) -> Result<bool, PhoneIndexError> {
        let key = normalize_key(phone_e164)?;
        let current_did = self
            .bindings
            .get(&key)
            .map(|entry| entry.did.clone())
            .ok_or_else(|| PhoneIndexError::NotFound(key.clone()))?;
        if current_did != did {
            return Err(PhoneIndexError::DidMismatch);
        }
        self.bindings.remove(&key);
        if let Some(mut phones) = self.by_did.get_mut(did) {
            phones.remove(&key);
        }
        Ok(true)
    }

    fn list_inner(&self) -> Result<Vec<PhoneBinding>, PhoneIndexError> {
        let mut result: Vec<PhoneBinding> = self
            .bindings
            .iter()
            .map(|entry| entry.value().clone())
            .collect();
        result.sort_by(|a, b| a.phone_e164.cmp(&b.phone_e164));
        Ok(result)
    }
}

impl PhoneIndex for MemoryPhoneIndex {
    fn bind(&self, binding: PhoneBinding) -> Result<(), PhoneIndexError> {
        self.bind_inner(binding)
    }

    fn get(&self, phone_e164: &str) -> Result<Option<PhoneBinding>, PhoneIndexError> {
        self.get_inner(phone_e164)
    }

    fn get_by_did(&self, did: &str) -> Result<Vec<PhoneBinding>, PhoneIndexError> {
        self.get_by_did_inner(did)
    }

    fn update_binding(
        &self,
        phone_e164: &str,
        new_did: &str,
        new_cid: &str,
        new_public_key_hex: &str,
    ) -> Result<PhoneBinding, PhoneIndexError> {
        self.update_binding_inner(phone_e164, new_did, new_cid, new_public_key_hex)
    }

    fn unbind(&self, phone_e164: &str, did: &str) -> Result<bool, PhoneIndexError> {
        self.unbind_inner(phone_e164, did)
    }

    fn list(&self) -> Result<Vec<PhoneBinding>, PhoneIndexError> {
        self.list_inner()
    }
}

/// 文件持久化索引（JSON + 原子替换，适合单实例/本地部署）。
///
/// 所有写操作在 `RwLock` 内完成内存更新并立即落盘，保证进程崩溃后不丢绑定。
/// 文件默认以 0600 权限创建（Unix）。
#[derive(Clone)]
pub struct FilePhoneIndex {
    path: PathBuf,
    inner: Arc<RwLock<MemoryPhoneIndex>>,
}

impl FilePhoneIndex {
    /// 打开（或初始化）文件索引。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PhoneIndexError> {
        let path = path.as_ref().to_path_buf();
        let mem = MemoryPhoneIndex::new();
        if path.exists() {
            let bytes = std::fs::read(&path)
                .map_err(|e| PhoneIndexError::Storage(format!("读取索引文件失败: {e}")))?;
            let records: Vec<PhoneBinding> = serde_json::from_slice(&bytes)
                .map_err(|e| PhoneIndexError::Storage(format!("解析索引文件失败: {e}")))?;
            mem.load_records(records)?;
        } else {
            Self::save_to(&path, &mem.list_inner()?)?;
        }
        Ok(Self {
            path,
            inner: Arc::new(RwLock::new(mem)),
        })
    }

    /// 索引文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 当前绑定数量。
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .map(|guard| guard.len())
            .unwrap_or(0)
    }

    /// 索引是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn write_locked<T>(
        &self,
        f: impl FnOnce(&MemoryPhoneIndex) -> Result<T, PhoneIndexError>,
    ) -> Result<T, PhoneIndexError> {
        let guard = self
            .inner
            .write()
            .map_err(|e| PhoneIndexError::Storage(format!("索引写锁中毒: {e}")))?;
        let result = f(&guard)?;
        let records = guard.list_inner()?;
        Self::save_to(&self.path, &records)?;
        Ok(result)
    }

    fn save_to(path: &Path, records: &[PhoneBinding]) -> Result<(), PhoneIndexError> {
        let bytes = serde_json::to_vec_pretty(records)
            .map_err(|e| PhoneIndexError::Storage(format!("序列化索引失败: {e}")))?;
        let tmp = path.with_extension("diap-tmp");
        std::fs::write(&tmp, bytes)
            .map_err(|e| PhoneIndexError::Storage(format!("写入临时索引失败: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path)
            .map_err(|e| PhoneIndexError::Storage(format!("替换索引文件失败: {e}")))?;
        Ok(())
    }
}

impl PhoneIndex for FilePhoneIndex {
    fn bind(&self, binding: PhoneBinding) -> Result<(), PhoneIndexError> {
        self.write_locked(|mem| mem.bind_inner(binding))
    }

    fn get(&self, phone_e164: &str) -> Result<Option<PhoneBinding>, PhoneIndexError> {
        let guard = self
            .inner
            .read()
            .map_err(|e| PhoneIndexError::Storage(format!("索引读锁中毒: {e}")))?;
        guard.get_inner(phone_e164)
    }

    fn get_by_did(&self, did: &str) -> Result<Vec<PhoneBinding>, PhoneIndexError> {
        let guard = self
            .inner
            .read()
            .map_err(|e| PhoneIndexError::Storage(format!("索引读锁中毒: {e}")))?;
        guard.get_by_did_inner(did)
    }

    fn update_binding(
        &self,
        phone_e164: &str,
        new_did: &str,
        new_cid: &str,
        new_public_key_hex: &str,
    ) -> Result<PhoneBinding, PhoneIndexError> {
        self.write_locked(|mem| {
            mem.update_binding_inner(phone_e164, new_did, new_cid, new_public_key_hex)
        })
    }

    fn unbind(&self, phone_e164: &str, did: &str) -> Result<bool, PhoneIndexError> {
        self.write_locked(|mem| mem.unbind_inner(phone_e164, did))
    }

    fn list(&self) -> Result<Vec<PhoneBinding>, PhoneIndexError> {
        let guard = self
            .inner
            .read()
            .map_err(|e| PhoneIndexError::Storage(format!("索引读锁中毒: {e}")))?;
        guard.list_inner()
    }
}

/// 便捷函数：按手机号从任意索引中解析出绑定记录（未绑定时返回 `None`）。
pub fn lookup_phone(
    index: &dyn PhoneIndex,
    phone_input: &str,
) -> Result<Option<PhoneBinding>, PhoneIndexError> {
    index.get(phone_input)
}

/// 便捷函数：规范化手机号并检查是否可绑定到给定 DID（供注册前预检）。
pub fn check_bindable(
    index: &dyn PhoneIndex,
    phone_input: &str,
    did: &str,
) -> Result<String, PhoneIndexError> {
    let key = normalize_key(phone_input)?;
    match index.get(&key)? {
        Some(binding) if binding.did != did => Err(PhoneIndexError::AlreadyBound(key)),
        _ => Ok(key),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(phone: &str, did: &str) -> PhoneBinding {
        PhoneBinding::new(
            phone.to_string(),
            did.to_string(),
            format!("cid-{did}"),
            "aabb".to_string(),
        )
    }

    #[test]
    fn memory_bind_lookup_and_uniqueness() {
        let index = MemoryPhoneIndex::new();
        let b1 = record("+8613800138000", "did:key:z1");
        let b2 = record("+8613912345678", "did:key:z2");

        index.bind(b1.clone()).unwrap();
        index.bind(b2.clone()).unwrap();

        assert!(matches!(
            index.get("13800138000"),
            Err(PhoneIndexError::InvalidPhone(_))
        )); // 无默认地区无法解析国内号码
        assert_eq!(index.get("+86 138-0013-8000").unwrap(), Some(b1.clone()));
        assert_eq!(index.get_by_did("did:key:z1").unwrap(), vec![b1.clone()]);
        assert_eq!(index.list().unwrap(), vec![b1.clone(), b2.clone()]);

        // 同手机号不能绑到另一个 DID
        let conflict = record("+8613800138000", "did:key:z3");
        assert_eq!(
            index.bind(conflict).unwrap_err(),
            PhoneIndexError::AlreadyBound("+8613800138000".into())
        );

        // 同手机号同 DID 幂等刷新 CID
        let mut refresh = b1.clone();
        refresh.cid = "cid-new".into();
        index.bind(refresh.clone()).unwrap();
        assert_eq!(index.get("+8613800138000").unwrap().unwrap().cid, "cid-new");
        assert_eq!(
            index.get("+8613800138000").unwrap().unwrap().bound_at,
            b1.bound_at
        );
    }

    #[test]
    fn memory_recovery_and_unbind() {
        let index = MemoryPhoneIndex::new();
        index.bind(record("+8613800138000", "did:key:old")).unwrap();

        let updated = index
            .update_binding("+86 13800138000", "did:key:new", "cid-new", "ccdd")
            .unwrap();
        assert_eq!(updated.did, "did:key:new");
        assert_eq!(updated.cid, "cid-new");
        assert_eq!(updated.public_key_hex, "ccdd");
        assert_eq!(updated.recovery_count, 1);
        assert!(index.get_by_did("did:key:old").unwrap().is_empty());
        assert_eq!(index.get_by_did("did:key:new").unwrap().len(), 1);

        assert_eq!(
            index.unbind("+8613800138000", "did:key:old").unwrap_err(),
            PhoneIndexError::DidMismatch
        );
        assert!(index.unbind("+8613800138000", "did:key:new").unwrap());
        assert!(index.is_empty());
    }

    #[test]
    fn check_bindable_reports_conflicts() {
        let index = MemoryPhoneIndex::new();
        index.bind(record("+8613800138000", "did:key:z1")).unwrap();
        assert_eq!(
            check_bindable(&index, "+8613800138000", "did:key:z1").unwrap(),
            "+8613800138000"
        );
        assert!(matches!(
            check_bindable(&index, "+8613800138000", "did:key:z2"),
            Err(PhoneIndexError::AlreadyBound(_))
        ));
        assert_eq!(
            check_bindable(&index, "+8613912345678", "did:key:z2").unwrap(),
            "+8613912345678"
        );
    }

    #[test]
    fn file_index_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("phone_index.json");
        {
            let index = FilePhoneIndex::open(&path).unwrap();
            assert!(index.is_empty());
            index.bind(record("+8613800138000", "did:key:z1")).unwrap();
            index.bind(record("+8613912345678", "did:key:z2")).unwrap();
        }
        let reopened = FilePhoneIndex::open(&path).unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(
            reopened.get("+8613800138000").unwrap().unwrap().did,
            "did:key:z1"
        );
        assert_eq!(
            reopened.get_by_did("did:key:z2").unwrap().len(),
            1
        );
        reopened
            .update_binding("+8613800138000", "did:key:z3", "cid-3", "eeff")
            .unwrap();
        assert_eq!(
            FilePhoneIndex::open(&path)
                .unwrap()
                .get("+8613800138000")
                .unwrap()
                .unwrap()
                .recovery_count,
            1
        );
    }

    #[test]
    fn concurrent_different_phones_bind() {
        use std::thread;
        let index = Arc::new(MemoryPhoneIndex::new());
        let mut handles = Vec::new();
        for i in 0..16 {
            let idx = Arc::clone(&index);
            handles.push(thread::spawn(move || {
                let phone = format!("+861380013{:04}", 1000 + i);
                idx.bind(record(&phone, &format!("did:key:z{i}"))).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(index.len(), 16);
    }
}

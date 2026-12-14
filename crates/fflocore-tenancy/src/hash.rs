//! VirtualKey 的 `key_hash` 摘要约定（P2a.2）—— **哈希的单一真源**。
//!
//! 入站 VirtualKey 明文绝不入库、不入缓存键、不入日志：L0 收到 key 后立即 [`hash_key`] 成
//! SHA-256 十六进制摘要，此后全链路（查库 [`find_virtual_key_by_hash`]、缓存键、建键时入库）只见摘要。
//! 建键侧（admin，后续卡）与解析侧（ingress P2a.2）共用本函数，确保两端约定逐字一致。
//!
//! [`find_virtual_key_by_hash`]: crate::TenantStore::find_virtual_key_by_hash

use sha2::{Digest, Sha256};

/// 把 VirtualKey 明文摘要为**小写十六进制 SHA-256**（64 字符）。
///
/// 确定性、无盐：查询按摘要精确命中（`WHERE key_hash = $1`），加盐会破坏可检索性；且 VirtualKey 是
/// 高熵随机串（非用户口令），无需 KDF 抗暴力。小写 hex 与 PG `TEXT` 列存储一致（大小写敏感比较）。
pub fn hash_key(raw_key: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(raw_key.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut acc, b| {
            let _ = write!(acc, "{b:02x}");
            acc
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 钉死哈希约定：SHA-256("abc") 的标准向量（小写 hex）—— 任何实现漂移都会在此断裂。
    #[test]
    fn hash_key_matches_known_sha256_vector() {
        assert_eq!(
            hash_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// 形态不变量：恒 64 位小写 hex、确定性、不同输入不同摘要。
    #[test]
    fn hash_key_is_deterministic_lowercase_hex() {
        let a = hash_key("fflocore-vk-secret");
        assert_eq!(a.len(), 64, "SHA-256 hex 恒 64 字符");
        assert_eq!(a, hash_key("fflocore-vk-secret"), "确定性：同输入同摘要");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "应全为小写 hex"
        );
        assert_ne!(a, hash_key("fflocore-vk-secre7"), "不同输入应不同摘要");
    }
}

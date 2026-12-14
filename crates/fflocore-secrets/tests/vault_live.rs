//! Vault 集成测试。默认 `cargo test` 跳过（`#[cfg_attr(not(feature = "test-containers"), ignore)]` 编译期门）；
//! CI 集成 job 用 `cargo test -p fflocore-secrets --features test-containers` 让 `fflocore_testsupport` 起临时 dev
//! Vault（root token `myroot`、KV v2 挂载于 `secret/`）真跑。本地复现：设 `FFLOCORE_TEST_VAULT_ADDR` +
//!   `FFLOCORE_TEST_VAULT_TOKEN`（env 优先，缺则 testsupport 起容器）+ `cargo test -p fflocore-secrets --test vault_live -- --ignored`。
//!
//! 流程：经 reqwest 直接 POST KV v2 写 `secret/data/fflocore-tenants/acme = {openai_api_key: sk-live}`，
//! 再经 `VaultBackend::resolve_all` 读回断言值正确（证 KV v2 路径/解析与真 Vault 对齐）。

use std::sync::Arc;

use fflocore_config::SecretValue;
use fflocore_secrets::{ReqwestVaultHttp, SecretBackend, VaultBackend, VaultHttp};
use fflocore_types::OrgId;

/// 取 Vault 配置 `(addr, token)`；env `FFLOCORE_TEST_VAULT_ADDR/_TOKEN` 优先，否则 testsupport 起临时 dev Vault；
/// 无 Docker 且非 CI 返 `None`（调用方据此跳过）。
async fn live_config() -> Option<(String, String)> {
    fflocore_testsupport::vault_config().await
}

#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn vault_round_trip() {
    let Some((addr, token)) = live_config().await else {
        return;
    };

    let client = reqwest::Client::new();
    let mount = "secret";
    let prefix = "fflocore-tenants";
    let org = "acme";

    // 写：KV v2 写 secret 的 data 包一层 {"data": {...}}（KV v2 约定）。
    let write_url = format!(
        "{}/v1/{}/data/{}/{}",
        addr.trim_end_matches('/'),
        mount,
        prefix,
        org
    );
    let resp = client
        .post(&write_url)
        .header("X-Vault-Token", &token)
        .json(&serde_json::json!({ "data": { "openai_api_key": "sk-live" } }))
        .send()
        .await
        .expect("写 secret 应成功（Vault 可达 + token 有效）");
    assert!(
        resp.status().is_success(),
        "KV v2 写应返回 2xx，实得 {}",
        resp.status()
    );

    // 读：经被测 VaultBackend 解析 KV v2 响应。
    let backend = VaultBackend::new(
        Arc::new(ReqwestVaultHttp::new()),
        addr,
        SecretValue::new(token),
        mount.to_string(),
        prefix.to_string(),
    );
    let m = backend
        .resolve_all(&OrgId::from(org.to_string()))
        .await
        .expect("resolve_all 应成功读回 KV v2 secret");
    assert_eq!(
        m.get("openai_api_key").map(|s| s.expose()),
        Some("sk-live"),
        "读回的 slot 值应与写入一致"
    );
}

/// F-178 之后 `health_check` 是**两步**：`/sys/health`（集群）+ `/auth/token/lookup-self`（凭据）。
/// dev Vault 的 root token 能自省，故两步都过 —— 这条真打真 Vault，是这两步在真实服务上的唯一证据
/// （CI 的 integration job 会跑它）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn vault_health_check_ok() {
    let Some((addr, token)) = live_config().await else {
        return;
    };
    let backend = VaultBackend::new(
        Arc::new(ReqwestVaultHttp::new()),
        addr,
        SecretValue::new(token),
        "secret".to_string(),
        "fflocore-tenants".to_string(),
    );
    backend
        .health_check()
        .await
        .expect("真 Vault 的 sys/health 应可达");
}

/// **续期那条链的字段名，在真实 Vault 上核一遍**。
///
/// 为什么值得单独一条：`parse_lookup_self` / `parse_renew_self` 依赖的键（`data.ttl` / `data.renewable`、
/// `auth.lease_duration`）**写错一个字，纯 mock 是永远发现不了的**（mock 的 body 是我自己编的）。
/// 这条打真 Vault，断言那两个键确实存在于响应里。
///
/// ⚠️ 不断言「续期成功」：dev Vault 的 root token 通常是 `renewable: false`，续不了才对。所以这里核的是
/// **字段名**（解析的前提），「续期主路径」由 `vault.rs` 里的 mock 单测覆盖 —— 两者互补，别互相冒充。
/// 断言消息**不回显 body**（token 元数据没必要进日志，守本仓 0 明文红线的同一精神）。
#[tokio::test]
#[cfg_attr(not(feature = "test-containers"), ignore)]
async fn vault_lookup_self_has_the_fields_our_parser_needs() {
    let Some((addr, token)) = live_config().await else {
        return;
    };
    let http = ReqwestVaultHttp::new();
    let url = format!("{}/v1/auth/token/lookup-self", addr.trim_end_matches('/'));
    let (status, body) = http.get(&url, &token).await.expect("lookup-self 应可达");
    assert_eq!(status, 200, "lookup-self 应 200（token 有效）");
    assert!(
        body.contains("\"ttl\""),
        "真实响应应含 data.ttl —— parse_lookup_self 依赖它（body 不回显）"
    );
    assert!(
        body.contains("\"renewable\""),
        "真实响应应含 data.renewable —— parse_lookup_self 依赖它（body 不回显）"
    );
}

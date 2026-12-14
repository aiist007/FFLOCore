//! `fflocore-gateway` —— L0 入口库面。
//!
//! 二进制入口在 [`main`](../main.rs)；本 lib 把 app 组装 / 四协议入口 / 共享状态以**公开模块**暴露，
//! 供集成测试复用（P1.7 端到端一致性闸 `tests/e2e_conformance.rs` 经真实嵌入内核 + TZ dummy provider
//! 离线打四协议链路）。生产二进制与 lib 共用同一套模块，零行为差异。
//!
//! 模块职责：
//!   - [`app`]：axum 路由 + tower 中间件骨架组装（[`app::build_router`]）。
//!   - [`ingress`]：L0 四协议入口处理器（解析 → IR 归一化 → 内核推理 → 出栈合成）。
//!   - [`auth`]：L0 租户鉴权 —— VirtualKey → 解析租户上下文 + TTL 缓存（P2a.2）。
//!   - [`admin`]：L0 控制面 —— Provider 自动发现向导（`POST /admin/providers`，D3b）。
//!   - [`admin_auth`]：L0 控制面鉴权 —— `/admin/*` 角色感知 bearer 门（RBAC，ADR 0009；运维/超管最小权限，未配全拒 403）。
//!   - [`state`]：网关共享状态（L4 内核句柄 + 租户解析器装配，[`state::AppState`]）。

pub mod admin;
pub mod admin_auth;
pub mod admin_cred;
pub mod app;
pub mod auth;
pub mod cache_bus;
pub mod exact_cache;
pub mod ingress;
pub mod state;
pub mod tenant_admin;

/// 测试用：一次性装一个**全局 no-op TRACE subscriber**，把 tracing 全局 `LevelFilter` 抬到 TRACE。
///
/// 为何需要：依赖 thread-local `tracing::subscriber::set_default` **捕获日志**的测试（如
/// `ingress::no_plaintext_secrets_and_fallback_warn_observable`）在并行下偶发漏收——因为无全局
/// subscriber 时 `warn!` 宏会被**全局 LevelFilter / callsite interest 缓存**短路，在 thread-local
/// subscriber 被查询**之前**就跳过该事件（与业务逻辑无关的 tracing 测试设施竞争）。装一个丢弃输出
/// （`io::sink`）但 max-level=TRACE 的全局 subscriber，令所有 callsite interest 恒为「感兴趣」、
/// 全局 level 恒 TRACE → 宏永不短路；捕获测试的 thread-local `set_default` 仍在本线程覆盖、可靠收到。
/// `set_global_default` 仅一次（`Once` 守），重复/已被占用时静默忽略。
#[cfg(test)]
pub(crate) fn init_test_tracing_level() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(std::io::sink)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    });
}

//! axum 路由与中间件栈组装。

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderName, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post, put},
};
use fflocore_observability::names;
use metrics_exporter_prometheus::PrometheusHandle;
use serde_json::json;
use tower_http::{
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    services::ServeDir,
    timeout::TimeoutLayer,
    trace::TraceLayer,
};
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::state::AppState;
use crate::{admin, admin_auth, ingress};

const REQUEST_ID_HEADER: &str = "x-request-id";

/// tower 外层超时相对「精确 per-model 超时上限」的**兜底余量**（P2.0g）。
/// 外层 = max(全局默认, per-model 覆盖) + 本余量，保证 handler 内的精确超时**先触发**（出逐协议 timeout 信封），
/// 外层仅在 handler 自身挂死（精确超时未生效）时才作最后兜底，故只需略大于精确上限。
const TIMEOUT_BACKSTOP_MARGIN: std::time::Duration = std::time::Duration::from_secs(5);

/// 组装路由 + tower 中间件骨架。
///
/// 中间件（自外向内）：trace span → 透传 request-id → 注入 request-id（trace_id 雏形）→ 超时。
/// 四协议入口（P1.5a）已接真实链路（解析 → IR 归一化 → 内核路由 → 出栈合成，见 [`crate::ingress`]）；
/// SSE 流式留 P1.5b；P2 追加细粒度 RPM/TPM 限流（Redis 滑窗），此处仅占位粗粒度防护。
pub fn build_router(state: AppState) -> Router {
    let request_id = HeaderName::from_static(REQUEST_ID_HEADER);
    // 外层统一超时取**天花板 + 兜底余量**——精确的 per-model 超时由各入口 handler 内施加（P2.0g），
    // 故外层只防资源泄漏（handler 挂死）、永不抢先掐断有更长预算的慢模型。
    let request_timeout = state.max_request_timeout() + TIMEOUT_BACKSTOP_MARGIN;
    // FINDING-19/B7：入站 body-size 闸（前门字节闸，反序列化前挡巨型 body→413）。显式化 axum 隐式 2 MiB
    // 默认 → 这条安全边界可见、可调、不会被 `DefaultBodyLimit::disable()` 悄悄打开。下游再由
    // `IrRequest::check_limits` 结构界限兜底（即便运维为视觉/长上下文调大 body 闸）。
    let max_request_bytes = state.max_request_bytes();

    // ---- L0 控制面：admin 路由收为**单一**子 Router + 单一 `admin_authz` 门（RBAC，ADR 0009 → 0014）。----
    // `route_layer` 作用于其所在 Router 的全部路由 → 必须隔离到子 Router，否则会误伤 /v1 入口与探针
    //（实测：挂主 Router 会令 /v1/* 全 403）。**0014 起不再按角色分多个 tier 子 Router**：财务与审计是
    // 平行档、内容读取是正交 break-glass，单调阶梯表达不了——改为所有 admin 路由共一个子 Router、挂单个
    // `admin_authz` 中间件，按 `MatchedPath` 路由模式 + 方法查 `required_access` 能力表逐路由分门（单一 RBAC
    // 策略真源、可单测、SOC2 可审）。fail-closed 不变：未配任何 admin token → 全拒 403。
    //
    // 同一子 Router 内 matchit 自然消解静态/参数共存（`export`/`summary`/`tier` 静态 vs `{trace}` 参数、
    // 同路径不同方法 GET/DELETE/PUT）——这些组合此前散在三个子 Router、现集中到一处，matchit 静态优先同 0009。
    let admin_routes = Router::new()
        // ── 审计（ReadAudit）：只读检索租户审计日志（读不破坏 append-only）。
        .route("/admin/audit/{org}", get(admin::list_audit))
        // ── 看钱（ReadFinance，ADR 0014 D4）：账本只读——用量 KPI+时序 / 调用明细 / 四维×币种成本归因 /
        //    读侧对账（价目录漂移信号）/ 分层预算只读。org 行级隔离。授予审计（只读监督）/ 运维 / Owner / 超管。
        .route("/admin/usage/{org}", get(admin::get_usage))
        .route("/admin/logs/{org}", get(admin::get_logs))
        .route("/admin/cost/{org}", get(admin::get_cost))
        .route("/admin/reconcile/{org}", get(admin::get_reconcile))
        .route("/admin/budgets/{org}", get(admin::get_budgets))
        // ── 低敏只读基线（ReadCatalog）：所有角色可读（含财务，以列 org 导航用量页）。
        // P2 模型与供应商：内置接入矩阵目录（编译期 MATRIX + 能力/刊例价富集，无 DB）。
        .route("/admin/models", get(admin::get_models))
        // P3 已接入模型：活配置（FFLOCORE_TZ_CONFIG）实际声明的可路由模型集（parse 文件,无 DB）。
        .route("/admin/live-models", get(admin::get_live_models))
        // 模型库 overlay：导出当前运行期价表/上下文覆盖（GET，operator+）+ 上传热换（PUT，superadmin）。
        // 上传后免重建网关即对计费 + 预算闸 + 展示同步生效（治「改价须 cargo build + 重启」痛）。
        .route(
            "/admin/model-library/overlay",
            get(admin::export_model_library_overlay).put(admin::put_model_library_overlay),
        )
        // 可用模型能力补全扫描：扫活配置缺窗口/缺价模型，缺窗口查 OpenRouter 在线目录给建议（自动可填、
        // 拼成 overlay 片段），缺价列待办（价进计费、人工确认）。只读发现（POST，operator+），应用仍走 overlay PUT。
        .route(
            "/admin/model-library/capability-scan",
            post(admin::scan_live_model_capabilities),
        )
        // G4 overlay 版本历史 + 一键回滚：列历史快照（GET，operator+）+ 回滚到某版本（POST，superadmin）。
        // 每次上传写盘前自动快照当前内容，超出保留上限剪枝；回滚复用上传同款校验→diff→写→热换链路。
        .route(
            "/admin/model-library/overlay/history",
            get(admin::get_model_library_overlay_history),
        )
        .route(
            "/admin/model-library/overlay/rollback",
            post(admin::rollback_model_library_overlay),
        )
        // 局域网 HTTPS 域名一键同步：列本机非回环网卡 IPv4（GET，operator+，只读探测）+ 管理员选定后
        // 调 Cloudflare API 写 DNS A 记录（POST，superadmin——改外部 DNS 可让流量指向任意 IP，强权同
        // genmedia 平台凭证写）。见 docs/deployment.md §6.2。
        .route("/admin/network/local-ips", get(admin::get_local_ips))
        .route(
            "/admin/network/cloudflare-dns-sync",
            post(admin::sync_cloudflare_dns),
        )
        // P3 组织清单：列全部租户 id/name（用量页多选组织;低敏）。
        .route("/admin/orgs", get(admin::get_orgs))
        // RBAC Step 2b 前端：身份内省 whoami——返回当前 admin token 的 scope/role/org/能力（任一有效角色可读
        // 自己；content-read break-glass token 非角色 → 401）。控制台「租户登录态」据此自识身份。
        .route("/admin/me", get(admin::get_me))
        // B4a 留存设置只读内省：默认档位 + per-org 覆盖 + 挖掘 opt-in + guardrail PII 状态（无 org,全局视图,
        // 配置元数据读不落审计）。静态段 `retention-config` ≠ `retention/{org}`,matchit 无冲突。
        .route("/admin/retention-config", get(admin::get_retention_config))
        // genmedia 接入状态只读内省（ReadCatalog；哪些生成 provider 启用 + 支持模型 + 配置入口，非内容）。
        .route("/admin/genmedia/status", get(admin::get_genmedia_status))
        // 自适应限速学习态只读内省（ADR 0018 Layer C'；ReadCatalog；每模型学习到的许可速率/退避，平台级）。
        .route("/admin/adaptive-rate", get(admin::get_adaptive_rate))
        // L0 精确指纹缓存子系统只读内省（ADR 0019 D2；ReadCatalog；启用状态 + TTL + opt-in org 集，平台级）。
        .route("/admin/cache/exact", get(admin::get_exact_cache))
        // L1 provider 前缀缓存编排只读内省（ADR 0019 D3；ReadCatalog；启用状态 + opt-in org 集，平台级）。
        .route("/admin/cache/prefix", get(admin::get_prefix_cache))
        // genmedia 平台级上游 key/base_url 热改（Admin/superadmin；L2a，toml_edit 落盘 + reload_genmedia 热换）。
        .route("/admin/genmedia/config", put(admin::put_genmedia_config))
        // Codex 全局配置：读取/写入 ~/.codex/config.toml（Admin；一键导入第三方模型配置）。
        .route(
            "/admin/codex-config",
            get(admin::get_codex_config).put(admin::put_codex_config),
        )
        .route(
            "/admin/claude-code-config",
            put(admin::put_claude_code_config),
        )
        // ── 留存**内容**读取（break-glass，ADR 0014 D-PRIV）：检索/读记录/回放留存语料（org 强制隔离 +
        //    强制落审计）。**不挂任何常驻角色**——含 superadmin 都须持 content-read token 方可放行（见
        //    `required_access` 的 `Access::ContentRead`）。与 superadmin 的 DELETE 同前缀、方法区分共存。
        .route("/admin/retention/{org}", get(admin::search_retention))
        // ── 留存**元数据/聚合**（ReadCatalog，非内容体）：
        // P5.2a 知识抽取导出：批量导出元数据 + provenance（指针式）+ 内部 D-OPTIN 门 + 落审计。
        // 静态段 `export` 与下方 `{trace}` param 共存（matchit 0.8 静态优先；trace_id 非字面 export）。
        .route(
            "/admin/retention/{org}/export",
            get(admin::export_retention),
        )
        // B3 聚合汇总：totals+三维分布+时序（静态段 summary 与 {trace} 共存，matchit 静态优先同 export）。
        .route(
            "/admin/retention/{org}/summary",
            get(admin::get_retention_summary),
        )
        // P5.2b·F9.3.2 去重冗余报告：机械精确去重（GROUP BY 指纹 → 簇+计数+指针，**无内容内联** → ReadCatalog）
        // + 内部 D-OPTIN 门 + 落审计 `retention.dedup`；只读不改写（静态段 dedup 与 {trace} 共存，matchit 静态优先）。
        .route("/admin/retention/{org}/dedup", get(admin::dedup_retention))
        // P5.2b·F9.3.1 路由再校准提案（**break-glass content-read**：提案内联脱敏 query 内容，与 replay 同档；
        // 内部 D-OPTIN 门 + 强制审计 `routing.recalibrate`；只提案不 live。静态段 recalibrate 与 {trace} 共存）。
        .route(
            "/admin/retention/{org}/recalibrate",
            get(admin::recalibrate_routing),
        )
        .route(
            "/admin/retention/{org}/{trace}",
            get(admin::get_retention_record),
        )
        .route(
            "/admin/retention/{org}/{trace}/replay",
            get(admin::replay_retention),
        )
        // ── 运维（Operate）：发现向导 + 热重载 + 路由/凭证/单租户结构（日常运维，不含 GDPR/BYOK 强权）。
        // Provider 自动发现向导（D3b；给一个 base_url 出接入草稿，不改活配置）。
        .route("/admin/providers", post(admin::add_provider))
        // 「添加模型」一键应用：草稿合并进活配置文件 + 热重载（冲突拒写 / 重载失败回滚）。
        .route("/admin/providers/apply", post(admin::apply_draft))
        // 批量移除模型：勾选多个一次删 + 一次热重载（解析/写/重载各一次,失败整体回滚）。
        .route(
            "/admin/providers/delete-batch",
            post(admin::delete_models_batch),
        )
        // 移除某 provider：从所有引用它的模型剔除该 provider（空模型一并删）+ 热重载（清理待填/多余 provider；回滚）。
        .route(
            "/admin/providers/remove-provider",
            post(admin::remove_provider),
        )
        // 移除某模型：从活配置删 [models.<alias>] + 热重载（排除老旧/不希望被调用的模型；重载失败回滚）。
        .route("/admin/providers/{alias}", delete(admin::delete_model))
        // Claude 第三方接入模型别名管理（增删映射 + TOML 生成 + 热重载）。
        .route(
            "/admin/claude-desktop/models",
            get(admin::list_claude_desktop_models)
                .post(admin::add_claude_desktop_model)
                .put(admin::put_claude_desktop_models),
        )
        .route(
            "/admin/claude-desktop/models/{target_alias}",
            delete(admin::delete_claude_desktop_model),
        )
        // 重排某模型 provider failover 顺序：仅重写 routing 数组顺序 + 热重载（重载失败回滚）。
        .route("/admin/providers/{alias}/routing", put(admin::set_routing))
        // 内核热重载（D 线精化；用 FFLOCORE_TZ_CONFIG 重建内核原子换上，免重启）。
        .route("/admin/reload", post(admin::reload))
        // 实时降本路由模式开关（B2）：读现状（GET）/ 切 off-shadow-live（PUT）/ 为该 org 新建策略行（POST，
        // 控制台「为该组织新建策略」——追加 [[routing_policy]] + 热重建 + 失败回滚）。改 FFLOCORE_ROUTING_POLICIES。
        // {org} 保留值 "default" 指默认策略行。
        .route(
            "/admin/routing/{org}",
            get(admin::get_routing)
                .put(admin::set_routing_mode)
                .post(admin::create_routing_policy),
        )
        // 实时降本路由 · 语义档 CRUD（Option A）：设余弦阈值 / upsert（PUT）/ 删（DELETE）语义类别，
        // 外科改 FFLOCORE_ROUTING_POLICIES 的 [routing_policy.semantic] + 热重建 + 失败回滚 + 强制审计。
        // 只改已有策略行的已有 [semantic] 块（不凭空建行/建块）。
        .route(
            "/admin/routing/{org}/semantic/threshold",
            put(admin::set_semantic_threshold),
        )
        .route(
            "/admin/routing/{org}/semantic/categories/{name}",
            put(admin::upsert_semantic_category).delete(admin::delete_semantic_category),
        )
        // 实时降本路由 · 条件路由规则 CRUD（B+，ADR 0007 D9 第二刀）：追加（POST）/ 改第 idx 条（PUT，
        // 双语义：含 when 改条件需可编辑、不含仅改 name/target_model 保全复杂树）/ 删（DELETE）。外科改
        // [[routing_policy.conditional]] + 热重建 + 失败回滚 + 强制审计；复杂嵌套 when 控制台只读不可覆盖。
        .route(
            "/admin/routing/{org}/conditional",
            post(admin::append_conditional_rule),
        )
        .route(
            "/admin/routing/{org}/conditional/{idx}",
            put(admin::update_conditional_rule).delete(admin::delete_conditional_rule),
        )
        // B4b 留存档位热切：外科改 FFLOCORE_RETENTION_TIERS 的 [[retention_tier]] 该 org 行 + 运行时换策略 +
        // 失败回滚 + 强制审计 + full 档前置 PII 校验。静态段 `tier` 与 auditor/superadmin 的 `{trace}` param 共存
        //（matchit 静态优先，同 `export`/`summary` 先例）。default 档是 env，运行期不可热切（handler 拒）。
        .route(
            "/admin/retention/{org}/tier",
            put(admin::put_retention_tier),
        )
        // P3 密钥与租户：组织树只读（Org→Team→Project→VKey,无 key_hash），org 行级隔离。
        .route("/admin/tenants/{org}", get(admin::get_tenant_tree))
        // 注：分层预算只读 `GET /admin/budgets/{org}` 已上移财务档（ADR 0014 D4：预算归财务可读）。
        // P3 per-VKey 限流规则只读（已配 RPM/TPM + 限流子系统健康;纯内存内省,不触 Redis）+ 阶段二写：
        // PUT 热改某 vkey RPM/TPM（toml_edit 落盘 FFLOCORE_RATE_LIMITS + reload_rate_limits 原子热换 + 回滚）。
        .route(
            "/admin/ratelimits/{org}",
            get(admin::get_ratelimits).put(admin::put_rate_limit),
        )
        // P3 租户结构 CRUD 写：建 org / 部门 / 项目（org_id 取自作用域,审计同事务落）。
        .route("/admin/tenants", post(admin::create_org))
        .route("/admin/tenants/{org}/teams", post(admin::create_team))
        .route(
            "/admin/tenants/{org}/teams/{team}/projects",
            post(admin::create_project),
        )
        // P3 租户结构改名：name 是展示字段可改;id（slug）是归因键不可改（填错只能删重建）。
        // PUT 与上方 GET /admin/tenants/{org} 同路径不同方法共存（同 retention GET/DELETE 先例）。
        .route("/admin/tenants/{org}", put(admin::rename_org))
        // 删整组织（superadmin/Admin，不可逆）：PG 级联 + CH/S3 留存 + 配置文件 per-org 行 + 缓存失效。
        // DELETE 与同路径 GET/PUT 方法共存（axum 合并）。见 docs/org-deletion-prd.md。
        .route("/admin/tenants/{org}", delete(admin::delete_org))
        .route("/admin/tenants/{org}/teams/{team}", put(admin::rename_team))
        .route(
            "/admin/tenants/{org}/projects/{project}",
            put(admin::rename_project),
        )
        // P3 虚拟 Key 签发（返一次性明文）+ 更新（部门/项目/白名单）+ 停用/启用。
        .route("/admin/tenants/{org}/vkeys", post(admin::create_vkey))
        .route("/admin/tenants/{org}/vkeys/{vkey}", put(admin::update_vkey))
        .route(
            "/admin/tenants/{org}/vkeys/{vkey}/disable",
            post(admin::disable_vkey),
        )
        .route(
            "/admin/tenants/{org}/vkeys/{vkey}/enable",
            post(admin::enable_vkey),
        )
        // 企业 P1（plan W4/D3）：join code 签发（明文只此一次）/ 元数据列表（无明文/hash）/ 吊销。
        // Operate 能力 + TenantScoped 范围显式登记（admin_auth；未登记 fail-closed）。
        .route(
            "/admin/tenants/{org}/join-codes",
            post(admin::create_join_code).get(admin::list_join_codes),
        )
        .route(
            "/admin/tenants/{org}/join-codes/{code}",
            delete(admin::revoke_join_code),
        )
        // 企业 P1（plan W5/D5）：组织策略档案整份校验替换（revision 单调 + expected_revision
        // 乐观锁 409）/ 读（无行 → 逻辑默认 revision=1）。
        .route(
            "/admin/tenants/{org}/profile",
            get(admin::get_org_profile).put(admin::put_org_profile),
        )
        // P3 分层预算设值（幂等 upsert,四层）+ 删一条（DELETE by budget id；upsert 的逆操作，超额/废弃预算清除）。
        // id = GET /admin/budgets/{org} 列出的 budget id；同 set 走 Operate + TenantScoped（route_scope 兜底）。
        .route("/admin/tenants/{org}/budgets", post(admin::set_budget))
        .route(
            "/admin/tenants/{org}/budgets/{id}",
            delete(admin::delete_budget),
        )
        // RBAC Step 2a（ADR 0015）：租户管理凭证 签发/列出/吊销——平台超管 bootstrap「客户公司管理账户」。
        // route_scope=PlatformOnly（租户够不着）;签发/吊销=Admin 强权、列出=Operate（见 admin_auth）。
        .route(
            "/admin/tenants/{org}/admin-credentials",
            post(admin::create_admin_credential).get(admin::list_admin_credentials),
        )
        .route(
            "/admin/tenants/{org}/admin-credentials/{cred}",
            delete(admin::delete_admin_credential),
        )
        // RBAC Step 2c（ADR 0015 D6）：break-glass 内容读取审批——平台读租户内容须该租户 Owner 同意。
        // 发起（POST，平台 route_scope=PlatformOnly）/ 列出（GET，TenantScoped）;审批·拒绝（仅 Owner，能力
        // ApproveBreakGlass）/ 吊销（DELETE，Operate）。开 FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL 后 active 窗口
        // 是平台读本 org 内容的前置闸（见 admin_authz content-read 闸）。
        .route(
            "/admin/tenants/{org}/break-glass",
            post(admin::create_break_glass_request).get(admin::list_break_glass_requests),
        )
        .route(
            "/admin/tenants/{org}/break-glass/{id}/approve",
            post(admin::approve_break_glass_request),
        )
        .route(
            "/admin/tenants/{org}/break-glass/{id}/deny",
            post(admin::deny_break_glass_request),
        )
        .route(
            "/admin/tenants/{org}/break-glass/{id}",
            delete(admin::revoke_break_glass_request),
        )
        // 供应商 API KEY（全局共享上游凭证，网关持密）：运维维护——与添加模型/删除/路由同档（operator）。
        // 列(只名不值) / 设 / 删,落审计 + 0 明文回显;落盘走 file 后端 [__global__] 表 + 失效缓存即时生效。
        .route(
            "/admin/credentials",
            get(admin::list_credentials).put(admin::set_credential),
        )
        // 凭证轮换池（同 provider 多账号负载均衡，方案 A）：全量替换池集 → 写
        // FFLOCORE_CREDENTIAL_ROTATION_FILE + 热切运行时池（免重启）。静态段 `rotation` 与下方
        // `{slot}` param 共存（matchit 静态优先，且方法亦不同）。
        .route(
            "/admin/credentials/rotation",
            put(admin::put_credential_rotation),
        )
        .route(
            "/admin/credentials/{slot}",
            delete(admin::delete_credential),
        )
        // per-org BYOK 上游凭证（某租户自备 key，盖过平台共享 key；ADR 0017 D5 写侧）：与全局凭证同档
        // operator，route_scope=TenantScoped（Owner 自助管理本 org 凭证，org 谓词限本 org；平台超管仍跨租户，
        // 见 admin_auth route_scope 与 route_scope_tenant_scoped_own_org 测试）。列(只名不值)/
        // 设/删,落 **org 维** 审计 + 0 明文回显;落盘走 file 后端 [<org>] 表 + 失效缓存即时生效。
        // （审计 2026-09-23 F-22：原注释误写 PlatformOnly，与 admin_auth.rs 实现相反，已改正。）
        .route(
            "/admin/tenants/{org}/credentials",
            get(admin::list_org_credentials).put(admin::set_org_credential),
        )
        .route(
            "/admin/tenants/{org}/credentials/{slot}",
            delete(admin::delete_org_credential),
        )
        // ── 超管强权（Admin）：GDPR 被遗忘权（P3b.3）按租户 / 单 trace 级联删 CH+S3，不可逆、落审计。
        // GET=内容 break-glass / DELETE=超管删，同前缀路径方法区分共存（matchit 静态优先 + 方法路由）。
        .route(
            "/admin/retention/{org}",
            delete(admin::delete_tenant_retention),
        )
        .route(
            "/admin/retention/{org}/{trace}",
            delete(admin::delete_trace_retention),
        )
        // B4b 挖掘 opt-in 热切（§7.2 拍板升 superadmin：opt-in 属授权动作）：外科改 FFLOCORE_P5_MINING_OPTIN 的
        // [[mining_optin]] 行 + 运行时换授权 + 强制审计。静态段 `mining-optin` 与上方 `{trace}` param 共存。
        .route(
            "/admin/retention/{org}/mining-optin",
            put(admin::put_retention_mining_optin),
        )
        // BYOK v2：per-org 覆盖（enforce/exempt/inherit）热切——数据驻留强权控制，升 superadmin（同 mining-optin）。
        // GET 内省 fleet 默认 + 全部覆盖；PUT 外科改 FFLOCORE_BYOK_OVERRIDES 的 [[byok_override]] 行 + 换策略 + 审计。
        .route("/admin/byok", get(admin::get_byok_overrides))
        .route("/admin/byok/{org}", put(admin::put_byok_override))
        // ── 单一 admin 门：按 `MatchedPath` 模式 + 方法查 `required_access` 能力表逐路由分门（ADR 0014）。
        // route_layer 仅守本 admin 子 Router，不误伤 /v1 入口与探针；fail-closed 未配 token → 全拒 403。
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admin_auth::admin_authz,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        // ---- L0 四协议入口（P1.5a 非流式真实链路；SSE 流式留 P1.5b）----
        .route("/v1/chat/completions", post(ingress::chat_completions))
        .route("/v1/responses", post(ingress::responses))
        .route("/v1/messages", post(ingress::anthropic_messages))
        // CC 预飞高频端点：本地估算（CN anthropic 兼容上游普遍无此端点，透传不可靠）。
        .route(
            "/v1/messages/count_tokens",
            post(ingress::anthropic_count_tokens),
        )
        .route(
            "/v1beta/models/{model_action}",
            post(ingress::gemini_generate),
        )
        // Gemini 兼容模型发现端点：Gemini 风格客户端拉模型列表走 GET /v1beta/models（与上面 POST
        // /v1beta/models/{action} 推理端点共存）。上下文窗口经原生 inputTokenLimit 暴露（见 [`ingress::gemini_list_models`]）。
        .route("/v1beta/models", get(ingress::gemini_list_models))
        // OpenAI/Anthropic 兼容模型发现端点：OpenAI 风格客户端（ccswitch 等）与 Anthropic SDK 均走 GET /v1/models。
        // vkey 鉴权同四协议入口，按 allowed_models 白名单过滤；对象为两协议超集（见 [`ingress::list_models`]）。
        .route("/v1/models", get(ingress::list_models))
        // 单模型查询（OpenAI/Anthropic 契约）：客户端拿一个 id 探存在性 / 取元数据，此前一律 404。
        .route("/v1/models/{id}", get(ingress::get_model))
        // ---- 免前缀裸路径别名 ----
        // 有些客户端把 base_url 配成不带 `/v1` 的形式（companion-gateway 亦两者都挂）。**纯路径别名**：同 handler、
        // 同鉴权、同语义，不做任何行为分叉——否则同一请求换条路径就换了行为，是极难查的一类 bug。
        .route("/chat/completions", post(ingress::chat_completions))
        .route("/responses", post(ingress::responses))
        .route("/messages", post(ingress::anthropic_messages))
        .route(
            "/messages/count_tokens",
            post(ingress::anthropic_count_tokens),
        )
        .route("/models", get(ingress::list_models))
        .route("/models/{id}", get(ingress::get_model))
        // 桌面客户端把本网关配成「第三方网关」时的存在性探针（companion-gateway 亦有该端点）。只回名字与版本——
        // **刻意不含** provider / 模型 / 租户信息：未鉴权端点不回任何可用情报。
        .route("/api/hello", get(hello))
        // 沙箱越权审计摄取（ADR 0004）：FFLOWork 桌面 harness 转发沙箱拒绝事件，vkey 鉴权、org
        // 服务端从 vkey 推导落 append-only 审计（**非 admin 平面**——客户端只持 vkey）。
        .route("/v1/audit/sandbox", post(ingress::audit_sandbox))
        // vkey 自查用量与真实人民币成本（桌面客户端只持 vkey、不持 admin token）：org + vkey
        // 服务端从认证态推导（绝不信客户端自报 → 无从看他租户/他 key），filter 锁本 vkey → 只算这把
        // key 自己的花费。**非 admin 平面**——让桌面端免配 auditor token 即可读自家 ¥ 计费。
        .route("/v1/usage", get(ingress::vkey_usage))
        // 企业 P1（plan D2）身份查询：认证 vkey → org/vkey/team/project 四字段（全取自 TenantContext，
        // 不查用量账本、无白名单闸、无秘密字段）。桌面 C1 以此接替「凭 /v1/usage 当身份查询」的耦合。
        // 错误平面 fail-closed（passthrough 也 401），固定 {"error":{message,type,code}} 信封（D1）。
        .route("/v1/whoami", get(ingress::whoami))
        // 企业 P1（plan W4/D4）：join code 一次性兑换席位——**例外平面**（x-api-key 携 code，不走
        // TenantResolver）；兑换在 store 单事务内（消费+插 vkey+审计）。限流：全局 + 来源 IP 固定窗
        // （ConnectInfo，不信任转发头）；错误闭集 join_code_*（D3）；200 + Cache-Control: no-store。
        .route("/v1/org/join", post(ingress::org_join))
        // 企业 P1（plan W5/D5）：本 org 策略文档 + 必回 X-FFLO-Profile-Revision 头（权威版本）；
        // 无自定义行 → 逻辑默认 revision=1（不入库）。
        .route("/v1/org/profile", get(ingress::org_profile))
        // 企业 P1（plan W6/D6）：events@1 批量摄取（P1 仅 sandbox-denied 族）。确认语义=仅持久化/
        // 去重完成后 202 {"accepted":N,"duplicates":K}；存储故障 503 绝不回成功 noop（D6 契约差异）。
        .route("/v1/audit/events", post(ingress::audit_events))
        // 生成子系统·图像同步（ADR 0017 切片1b）：vkey 鉴权 → 调上游出图 → 产物落 S3 → 计量/审计 →
        // 返回取回 URL；取回端点 org 域隔离（caller org == path org）。旁路 TZ kernel、平台级专属上游。
        .route("/v1/genmedia/images", post(ingress::genmedia_create_image))
        .route(
            "/v1/genmedia/artifacts/{org}/{id}/{idx}",
            get(ingress::genmedia_get_artifact),
        )
        // 生成子系统·视频异步（ADR 0017 切片2）：submit 回网关 job_id（pending）→ 轮询惰性回源 →
        // 完成后产物下载转存自家 S3 → 取回复用上面的 artifacts 端点。状态落 PG generation_job。
        .route("/v1/genmedia/videos", post(ingress::genmedia_create_video))
        .route("/v1/generation/jobs/{id}", get(ingress::genmedia_get_job))
        // 生成子系统·文生音 TTS（ADR 0017 切片3b）：同步合成（同图像）→ 音频落 S3 → 计量/审计 → 返回取回 URL。
        .route("/v1/genmedia/audio", post(ingress::genmedia_create_audio))
        // ---- 并入 admin 子路由（单一子 Router + 单一 admin_authz 能力门，ADR 0014）----
        .merge(admin_routes)
        // ---- tower 中间件骨架 ----
        // FINDING-19/B7：入站 body-size 上限（默认 2 MiB = axum 隐式默认，env 可调）。
        .layer(DefaultBodyLimit::max(max_request_bytes))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            request_timeout,
        ))
        .layer(PropagateRequestIdLayer::new(request_id.clone()))
        .layer(SetRequestIdLayer::new(request_id, MakeRequestUuid))
        .layer(TraceLayer::new_for_http())
        // P3a.1：最外层请求 outcome/时延埋点（仅四协议入口计；见 [`track_request_metrics`]）。
        .layer(middleware::from_fn(track_request_metrics))
        .with_state(state)
}

/// 生产静态托管（缺口①）：把控制台 `dist/` 挂为 `fallback_service`（镜像 `metrics_router` 的条件挂载法）。
///
/// 显式 API/探针/admin/metrics 路由**先匹配**；未命中才落 [`ServeDir`]：`GET /` → `index.html`
///（`append_index_html_on_directories` 默认开）、静态资源直出、其余未知路径 → 404。控制台是
/// tab-state SPA（无客户端路由），不需要「未知路径回 index」的 SPA 兜底（且 tower-http 对嵌套未知
/// 路径本就直返 404），故未知路径返 404 —— 对无路由 SPA 更正确。在 `main` 据 `FFLOCORE_WEBUI_DIR`
/// 条件挂载；未配则不挂、维持纯 API 行为。静态请求在 `build_router` 的 `.layer(...)` 之后挂载 →
/// **不经** timeout/trace/request-id/metrics 层（与 `/metrics` 同款取舍；`track_request_metrics`
/// 本就只计四协议入口，静态零指标损失）。
pub fn with_webui(router: Router, dir: std::path::PathBuf) -> Router {
    router.fallback_service(ServeDir::new(dir))
}

/// F4：安全响应头中间件——给**所有**响应注入 `X-Content-Type-Options: nosniff` +
/// `X-Frame-Options: DENY`。控制台静态资源虽是同源虚拟 key，但浏览器层防 MIME 嗅探 / 点击劫持的纵深。
/// CSP 暂不上（需先核生产 Vite 构建产物，避免误挡控制台外链 JS/CSS，留后续收紧）。
async fn set_security_headers(req: Request, next: Next, csp: &'static str) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(csp),
    );
    resp
}

/// 控制台 CSP（R6/F6，审计 §F6 基线 + 对 Vite 产物实证的最小放行）：
/// - `style-src 'unsafe-inline'`：React `style={}` 属性（console 现有 178 处）走内联样式，无此项全断；
/// - `https://fonts.googleapis.com` / `fonts.gstatic.com`：`styles.css:8` 经 `@import` 拉 Google Fonts
///   （样式表归 style-src、字体文件归 font-src），收紧前须先把字体本地化；
/// - `connect-src`：控制台支持「绝对 baseUrl 直连」模式（Settings），F39 限非本机直连必须 https、
///   本机（localhost/127.0.0.1）http 例外（本地开发直连网关）——CSP 与 F39 **逐项同界**
///   （grok 复核 P1#1：缺本机 http 源时，网关托管控制台跨端口本机直连会被浏览器静默拦），
///   同时封死非本机明文 http 出网与任意 scheme 外发；
/// - `frame-ancestors 'none'` 与 `X-Frame-Options: DENY` 双保险（新旧 UA 各认一个）；
/// - `img-src`/`media-src` 含 `blob:`：Playground 音视频测试把取回的产物经 `URL.createObjectURL`
///   转 `blob:` URL 喂给 `<img>/<audio>/<video>`，缺 `blob:` 会被 CSP 静默拦（图像 broken、音视频 0:00）；
///   产物仍经鉴权 fetch（`connect-src`）取回、blob: 仅本页内引用，放行 blob: 不放宽出网面；
/// - 纯 API/探针响应带 CSP 无副作用（浏览器只对文档生效），统一最外层全覆盖。
const CONSOLE_CSP: &str = "default-src 'self'; script-src 'self'; \
    style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
    font-src 'self' https://fonts.gstatic.com; img-src 'self' data: blob:; \
    media-src 'self' blob:; \
    connect-src 'self' https: http://localhost:* http://127.0.0.1:*; \
    object-src 'none'; frame-ancestors 'none'; \
    base-uri 'self'; form-action 'self'";

/// 严格模式 CSP（`FFLOCORE_CSP_STRICT_CONNECT=1`，审计 P2-4）：与 [`CONSOLE_CSP`] **仅 `connect-src` 不同**
/// ——去掉本机 http 例外、仅 `'self' https:`。用于控制台与网关**分离/远程部署**：此时本机 http 直连无意义，
/// 徒增 XSS 经 `connect-src` 探测本机端口的面。⚠️ 改其余指令须**同步两份**。
const CONSOLE_CSP_STRICT: &str = "default-src 'self'; script-src 'self'; \
    style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
    font-src 'self' https://fonts.gstatic.com; img-src 'self' data: blob:; \
    media-src 'self' blob:; \
    connect-src 'self' https:; \
    object-src 'none'; frame-ancestors 'none'; \
    base-uri 'self'; form-action 'self'";

/// 把安全头中间件挂到**最终** router 的最外层（API + 探针 + 静态全覆盖）。
///
/// 必须在 `main` 于 `with_webui` / metrics 合并**之后**调用：`build_router` 内层 `.layer(...)` 不覆盖
/// 其后由 `with_webui` 挂的 `ServeDir` fallback（静态请求不经内层栈，见 [`with_webui`] 注释 + Codex 复核
/// F4）；唯有挂在最外层，才能让控制台静态响应也带安全头。
pub fn with_security_headers(router: Router, strict_csp: bool) -> Router {
    let csp = if strict_csp {
        CONSOLE_CSP_STRICT
    } else {
        CONSOLE_CSP
    };
    router.layer(middleware::from_fn(move |req, next| {
        set_security_headers(req, next, csp)
    }))
}

/// 请求 outcome/时延埋点中间件（P3a.1）：仅对四协议入口（[`protocol_label`] 命中）记
/// `fflocore_requests_total{protocol,outcome}` + `fflocore_request_duration_seconds{protocol}`。
/// outcome 按响应 HTTP status 闭集归类（[`outcome_from_status`]，基数有界）；探针/admin/metrics 不计。
async fn track_request_metrics(req: Request, next: Next) -> Response {
    let protocol = protocol_label(req.uri().path());
    let started = std::time::Instant::now();
    // P3a.2：从入站 W3C `traceparent` 提取 otel 父上下文 → 挂到本请求 span，续上游调用方（如 FFLOWork）
    // 的 trace；无 header / 无传播器 → 空上下文（新建独立 trace）。须在 `next.run(req)` move req 前取。
    let parent_cx = opentelemetry::global::get_text_map_propagator(|prop| {
        prop.extract(&HeaderExtractor(req.headers()))
    });
    let span = tracing::info_span!("http_request");
    // set_parent 返回 Result（传播器/上下文异常时 Err）；续 trace 失败不致命，忽略即新建独立 trace。
    let _ = span.set_parent(parent_cx);
    // 整条下游（含 inference/authorize span）在本 span 内执行 → 继承 trace_id。
    let resp = next.run(req).instrument(span).await;
    if let Some(p) = protocol {
        let outcome = outcome_from_status(resp.status()).as_str();
        metrics::counter!(names::REQUESTS_TOTAL, names::L_PROTOCOL => p, names::L_OUTCOME => outcome)
            .increment(1);
        metrics::histogram!(names::REQUEST_DURATION_SECONDS, names::L_PROTOCOL => p)
            .record(started.elapsed().as_secs_f64());
    }
    resp
}

/// W3C `traceparent` 提取适配器（P3a.2）：把 axum `HeaderMap` 暴露给 otel 文本传播器。
struct HeaderExtractor<'a>(&'a axum::http::HeaderMap);

impl opentelemetry::propagation::Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }
    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

/// 四协议入口路径 → 有界 protocol label；非入口（探针/admin/metrics）→ `None`（不计 requests 指标）。
fn protocol_label(path: &str) -> Option<&'static str> {
    match path {
        // 免前缀裸路径是 `/v1/*` 的**别名**（同 handler）——标签必须同源，否则同一类请求的指标会分裂成
        // 两套 protocol 值，按协议聚合时看不见一半流量。
        "/v1/chat/completions" | "/chat/completions" => Some("chat"),
        "/v1/responses" | "/responses" => Some("responses"),
        "/v1/messages" | "/messages" | "/v1/messages/count_tokens" | "/messages/count_tokens" => {
            Some("anthropic")
        }
        p if p.starts_with("/v1beta/models/") => Some("gemini"),
        _ => None,
    }
}

/// 响应 HTTP status → outcome 闭集（基数有界，单一映射真源）。
fn outcome_from_status(status: StatusCode) -> names::Outcome {
    use names::Outcome;
    match status.as_u16() {
        200..=299 => Outcome::Ok,
        400 => Outcome::BadRequest,
        401 | 403 => Outcome::AuthFailed,
        402 => Outcome::BudgetBlocked,
        429 => Outcome::RateLimited,
        500..=599 => Outcome::KernelError,
        _ => Outcome::Other,
    }
}

/// 存活探针：进程在即 200（不依赖任何下游）。
async fn healthz() -> StatusCode {
    StatusCode::OK
}

/// `GET /api/hello`：桌面客户端把本网关配成「第三方网关」前会探一次的存在性端点（companion-gateway 同名端点同用途）。
/// **未鉴权**，故只回名字与版本——不回 provider / 模型 / 租户 / 配置，任何可用情报都不给。
async fn hello() -> Json<serde_json::Value> {
    Json(json!({
        "name": "fflocore",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// 就绪探针：HTTP 层就绪即 200；body 附 L4 内核状态（`not_loaded` / `ready` / `degraded`）。
async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    // P3a.1：把依赖就绪态升格为可抓 gauge（兑现 P2b.3「限流降级态仅 /readyz」留账）。
    // 1=up / 0=down；rate_limiter 仅 redis 不可达的 fail-open 降级算 down，未配（disabled）视作 up。
    metrics::gauge!(names::DEPENDENCY_UP, names::L_DEPENDENCY => "kernel")
        .set(if state.kernel().is_some() { 1.0 } else { 0.0 });
    let rl_up = !matches!(state.rate_limiter_status(), "degraded: redis unreachable");
    metrics::gauge!(names::DEPENDENCY_UP, names::L_DEPENDENCY => "rate_limiter").set(if rl_up {
        1.0
    } else {
        0.0
    });
    // ADR 0018 Layer C'：自适应限速降级态同升 gauge（redis 不可达 fail-open 算 down，未配 disabled 视 up）。
    let arl_up = !matches!(
        state.adaptive_rate_limiter_status(),
        "degraded: redis unreachable"
    );
    metrics::gauge!(names::DEPENDENCY_UP, names::L_DEPENDENCY => "adaptive_rate_limiter")
        .set(if arl_up { 1.0 } else { 0.0 });
    // ADR 0018 Layer C''：上游静态限速降级态同升 gauge（同上口径）。
    let url_up = !matches!(
        state.upstream_rate_limiter_status(),
        "degraded: redis unreachable"
    );
    metrics::gauge!(names::DEPENDENCY_UP, names::L_DEPENDENCY => "upstream_rate_limiter")
        .set(if url_up { 1.0 } else { 0.0 });

    // 就绪硬条件：L4 内核未装载（推理全 503）或 DB 迁移降级（PG 启动期不可达 → authorize fail-closed 全 503）
    // → **非就绪**返 503，让 k8s readiness 探针真正摘流量 / 拦滚动升级（此前恒 200 → 坏 pod 照接流量、整批坏
    // 新 pod 可被推上）。限流类 fail-open 降级仍算就绪（仍可服务；否则 redis 抖动就摘光所有 pod、更糟）。
    let kernel_ready = state.kernel().is_some();
    let db_ready = state.db_migration_status() != "degraded: db unreachable";
    let ready = kernel_ready && db_ready;
    let body = json!({
        // 运行阶段标签（控制台「运行阶段」徽章）：全链路（多协议入口 + 流式 + 治理/计量/限流/留存/
        // 可观测/合规/RBAC）已闭环并入主干，标 GA-tier（与 docs/pilot-readiness.md 口径一致）。
        "status": if ready { "ready" } else { "not_ready" },
        "kernel": state.kernel_status(),
        "rate_limiter": state.rate_limiter_status(),
        "adaptive_rate_limiter": state.adaptive_rate_limiter_status(),
        "upstream_rate_limiter": state.upstream_rate_limiter_status(),
        // F0/P0-4：启动期迁移状态（degraded=PG 启动期不可达跳过迁移、待重启自愈）。
        "db_migrations": state.db_migration_status(),
        "phase": "GA-tier",
    });
    let code = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(body))
}

/// `/metrics` 子 Router（P3a.1）：自带 [`PrometheusHandle`] state → `.with_state` 后为 `Router<()>`，
/// 可 `.merge` 进主 `Router<AppState>` 而**零触 AppState**（recorder 句柄不进共享状态）。
/// 无鉴权（主端口开放，靠网络策略，ADR 0002 D4）；由 `main` 据 `FFLOCORE_METRICS_ENABLED` 决定是否挂载。
pub fn metrics_router(handle: PrometheusHandle) -> Router {
    Router::new()
        .route("/metrics", get(render_metrics))
        .with_state(handle)
}

/// 渲染 Prometheus 文本格式（pull 端）；`PrometheusHandle::render` 永不 panic。
async fn render_metrics(State(handle): State<PrometheusHandle>) -> String {
    handle.render()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use metrics_exporter_prometheus::PrometheusBuilder;
    use tower::ServiceExt;

    /// P3a.1：挂了 `/metrics` 子 Router 时 `GET /metrics` 返回 200（pull 端可抓）。
    /// 用局部 `build_recorder().handle()` 注入（不碰全局 `install_recorder`，避开全进程 once）。
    #[tokio::test]
    async fn metrics_endpoint_renders_when_enabled() {
        let handle = PrometheusBuilder::new().build_recorder().handle();
        let router = super::metrics_router(handle);
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// 四协议入口路径映射有界 label；探针/metrics/admin → None（不计 requests 指标）。
    #[test]
    fn protocol_label_maps_inference_routes_only() {
        assert_eq!(super::protocol_label("/v1/chat/completions"), Some("chat"));
        assert_eq!(super::protocol_label("/v1/responses"), Some("responses"));
        assert_eq!(super::protocol_label("/v1/messages"), Some("anthropic"));
        assert_eq!(
            super::protocol_label("/v1beta/models/gemini-1.5-pro:generateContent"),
            Some("gemini")
        );
        assert_eq!(super::protocol_label("/healthz"), None);
        assert_eq!(super::protocol_label("/metrics"), None);
        assert_eq!(super::protocol_label("/admin/reload"), None);
    }

    /// 免前缀裸路径是 `/v1/*` 的别名 → **必须带上同一个 protocol 标签**，否则按协议聚合时
    /// 走别名的那部分流量整个消失（指标分裂成两套）。
    #[test]
    fn protocol_label_covers_bare_path_aliases() {
        assert_eq!(super::protocol_label("/chat/completions"), Some("chat"));
        assert_eq!(super::protocol_label("/responses"), Some("responses"));
        assert_eq!(super::protocol_label("/messages"), Some("anthropic"));
        assert_eq!(
            super::protocol_label("/messages/count_tokens"),
            Some("anthropic")
        );
        // 模型发现与探针不是推理入口 → 不计 requests 指标（同 /v1/models、/healthz 的既有口径）。
        assert_eq!(super::protocol_label("/models"), None);
        assert_eq!(super::protocol_label("/models/gpt-4o"), None);
        assert_eq!(super::protocol_label("/api/hello"), None);
    }

    /// `GET /api/hello`：未鉴权端点只回名字与版本——**一个可用情报都不给**（不回 provider/模型/租户）。
    #[tokio::test]
    async fn api_hello_returns_name_and_version_only() {
        let app = super::build_router(crate::state::AppState::with_kernel(None));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/hello")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["name"], "fflocore");
        assert!(
            v["version"].as_str().is_some_and(|s| !s.is_empty()),
            "版本须非空"
        );
        let obj = v.as_object().unwrap();
        assert_eq!(
            obj.len(),
            2,
            "只允许 name/version 两个键——多一个键就是往未鉴权端点漏配置情报: {v}"
        );
    }

    /// status → outcome 闭集映射（基数有界，单一真源）。
    #[test]
    fn outcome_from_status_closed_set() {
        use fflocore_observability::names::Outcome;
        assert_eq!(super::outcome_from_status(StatusCode::OK), Outcome::Ok);
        assert_eq!(
            super::outcome_from_status(StatusCode::BAD_REQUEST),
            Outcome::BadRequest
        );
        assert_eq!(
            super::outcome_from_status(StatusCode::UNAUTHORIZED),
            Outcome::AuthFailed
        );
        assert_eq!(
            super::outcome_from_status(StatusCode::FORBIDDEN),
            Outcome::AuthFailed
        );
        assert_eq!(
            super::outcome_from_status(StatusCode::PAYMENT_REQUIRED),
            Outcome::BudgetBlocked
        );
        assert_eq!(
            super::outcome_from_status(StatusCode::TOO_MANY_REQUESTS),
            Outcome::RateLimited
        );
        assert_eq!(
            super::outcome_from_status(StatusCode::BAD_GATEWAY),
            Outcome::KernelError
        );
        assert_eq!(
            super::outcome_from_status(StatusCode::SERVICE_UNAVAILABLE),
            Outcome::KernelError
        );
    }

    /// 中间件对四协议入口记录 `fflocore_requests_total`{protocol,outcome} + 时延直方图。
    /// 局部 recorder + current-thread `block_on`（同线程，确保 facade 打点被局部 recorder 收）；
    /// kernel=None → 503 → outcome=kernel_error，但本测试只断言计数已记 + protocol=chat。
    #[test]
    fn middleware_records_inference_request_metric() {
        use crate::state::AppState;
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let router = super::build_router(AppState::with_kernel(None));
                let body = serde_json::to_vec(&serde_json::json!({
                    "model": "m",
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .unwrap();
                let _ = router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/v1/chat/completions")
                            .header("content-type", "application/json")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
            });
        });
        let out = handle.render();
        assert!(
            out.contains("fflocore_requests_total"),
            "应记录请求计数: {out}"
        );
        assert!(
            out.contains("protocol=\"chat\""),
            "应含 chat protocol: {out}"
        );
    }

    /// P3a.2：`HeaderExtractor` + W3C 传播器从入站 `traceparent` 提取出上游 trace_id（续 trace 的基础）。
    #[test]
    fn header_extractor_extracts_traceparent_trace_id() {
        use opentelemetry::trace::TraceContextExt;
        use opentelemetry_sdk::propagation::TraceContextPropagator;

        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "traceparent",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"
                .parse()
                .unwrap(),
        );
        let cx = opentelemetry::global::get_text_map_propagator(|p| {
            p.extract(&super::HeaderExtractor(&headers))
        });
        assert_eq!(
            cx.span().span_context().trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c",
            "应从入站 traceparent 提取上游 trace_id"
        );
    }

    // ───── 缺口①：控制台静态托管（with_webui）回归 ─────

    /// 固定件目录定位（编译期常量，免 tempfile dev-dep）。
    const WEBUI_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/webui");

    fn webui_router() -> axum::Router {
        super::with_webui(
            super::build_router(crate::state::AppState::with_kernel(None)),
            std::path::PathBuf::from(WEBUI_FIXTURE),
        )
    }

    async fn body_string(resp: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// 挂 webui 后 `GET /` 返 index.html（ServeDir 目录自动补 index）。
    #[tokio::test]
    async fn webui_serves_index_at_root() {
        let resp = webui_router()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_string(resp).await.contains("FFLOCORE_CONSOLE_ROOT"));
    }

    /// 静态资源可取。
    #[tokio::test]
    async fn webui_serves_static_asset() {
        let resp = webui_router()
            .oneshot(
                Request::builder()
                    .uri("/app.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(body_string(resp).await.contains("FFLOCORE_CONSOLE_ASSET"));
    }

    /// 回归护栏：显式 API 路由优先于 fallback（`/healthz` 不被静态遮）。
    #[tokio::test]
    async fn webui_does_not_shadow_api_routes() {
        let resp = webui_router()
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// 未知路径 → 404（控制台是 tab-state SPA、无客户端路由，不做「未知回 index」兜底）。
    #[tokio::test]
    async fn webui_unknown_path_returns_404() {
        let resp = webui_router()
            .oneshot(
                Request::builder()
                    .uri("/spa/deep/link")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// 不挂 webui 时 `GET /` 仍 404（纯 API 部署零回归）。
    #[tokio::test]
    async fn no_webui_keeps_root_404() {
        let router = super::build_router(crate::state::AppState::with_kernel(None));
        let resp = router
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // ───── 缺口/F4：安全响应头（挂最外层覆盖 ServeDir fallback）─────

    /// F4：`with_security_headers` 挂最外层后，**静态（ServeDir fallback）与 API** 响应都带
    /// `nosniff` + `X-Frame-Options: DENY`——坐实 Codex 复核「内层 layer 覆盖不到后挂 fallback」的修正。
    #[tokio::test]
    async fn security_headers_cover_api_and_static() {
        let router = super::with_security_headers(webui_router(), false);
        // 静态（fallback ServeDir）路径
        let resp = router
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff",
            "静态响应应带 nosniff"
        );
        assert_eq!(
            resp.headers().get("x-frame-options").unwrap(),
            "DENY",
            "静态响应应带 X-Frame-Options"
        );
        let csp = resp
            .headers()
            .get("content-security-policy")
            .expect("静态响应应带 CSP（R6/F6）")
            .to_str()
            .unwrap();
        // 关键指令逐一在场（顺序无关）：同源基线 + 禁嵌入 + 禁 object + Google Fonts 放行
        //（styles.css @import）+ React style 属性需 unsafe-inline + 直连模式仅 https。
        for directive in [
            "default-src 'self'",
            "script-src 'self'",
            "style-src 'self' 'unsafe-inline' https://fonts.googleapis.com",
            "font-src 'self' https://fonts.gstatic.com",
            // 与 F39 同界：https + 本机 http 例外（grok 复核 P1#1）
            "connect-src 'self' https: http://localhost:* http://127.0.0.1:*",
            "object-src 'none'",
            "frame-ancestors 'none'",
            "base-uri 'self'",
        ] {
            assert!(csp.contains(directive), "CSP 缺指令 {directive}; got {csp}");
        }
        // API / 探针路径
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff",
            "API 响应应带 nosniff"
        );
        assert!(
            resp.headers().get("content-security-policy").is_some(),
            "API 响应也应带 CSP（最外层全覆盖）"
        );
    }

    /// P2-4：`strict_csp=true`（`FFLOCORE_CSP_STRICT_CONNECT`）时 `connect-src` 去本机 http 例外、保留 https。
    #[tokio::test]
    async fn security_headers_strict_csp_drops_localhost_http() {
        let router = super::with_security_headers(webui_router(), true);
        let resp = router
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let csp = resp
            .headers()
            .get("content-security-policy")
            .expect("CSP 应在场")
            .to_str()
            .unwrap();
        assert!(
            csp.contains("connect-src 'self' https:;"),
            "严格模式应保留 https connect-src; got {csp}"
        );
        assert!(
            !csp.contains("http://localhost") && !csp.contains("http://127.0.0.1"),
            "严格模式应去掉本机 http 例外; got {csp}"
        );
    }
}

//! `AppState` 存取器：内核代际快照、路由/缓存/计量/留存/限流各 sink 借出、价格与超时查询。
//! 拆自 `state.rs`（AppState 审计 P2b，拆文件不拆类型）；`use super::*` 继承父模块全部导入与类型。
use super::*;

impl AppState {
    /// 捕获当前内核代际快照（`load_full` 一次，拿住 `Arc<KernelSlot>` = 内核句柄 + 同代目录六表）。
    ///
    /// **入口热路径的唯一正确读法**：`preadmit` 处捕获一次、整条请求（路由改写 / cache scope /
    /// 计量与预算归因 / 流尾落账）只读这份快照——保证 kernel 与目录**同代**。此前各存取器分散
    /// `.load()`，`POST /admin/reload` 落在中间会混用 A 代内核 + B 代目录：新目录声明的原生变体
    /// 路由到旧内核 → 合法请求 404；计费归因读新表 → 账记错 provider 价格行。在途请求持旧 `Arc`
    /// 不受 swap 影响，与槽位设计的「在途不打断」语义一致。
    pub(crate) fn kernel_generation(&self) -> Arc<KernelSlot> {
        self.inner.kernel.load_full()
    }

    /// L4 内核句柄（无锁 `load` + 克隆 `Arc`，廉价）；`None` = 骨架 / 降级模式（入口应回 503）。
    /// 单次点查用；请求内多次目录读须改 [`kernel_generation`](Self::kernel_generation) 防跨代撕裂。
    pub fn kernel(&self) -> Option<Arc<dyn ReliabilityKernel>> {
        self.inner.kernel.load().kernel()
    }

    /// P3 协议原生路由 PR-3：协议感知改写。给定**路由模型**（L3 选定的 effective model）+ 入口协议的**原生
    /// token**（如 `"anthropic"`），若活配置声明了对应原生变体 `model#<token>` 则返回该变体名（→ 路由直打原生
    /// 端点、不经 chat 翻译）；否则返回 `None`（调用方回落基名 → chat 翻译）。`token=None`（chat / 暂无原生变体
    /// 的协议）由调用方直接跳过、不调本方法。单次点查用（入口请求路径读 [`KernelSlot::protocol_variant`] 快照版）。
    pub fn protocol_variant(&self, model: &str, native_token: &str) -> Option<String> {
        self.inner
            .kernel
            .load()
            .protocol_variant(model, native_token)
    }

    /// admin 写侧入参校验：活配置是否声明了该 model alias（精确集合判定）。
    ///
    /// ⚠️ **仅供写侧**（写路由规则时判 `target_model` 有没有打错）。热路径路由决策**绝不可**用它，
    /// 也不可用 `single_provider_for` / `primary_provider_for` 反过来当存在性判据——后两者对混链
    /// 模型返 `None`，会误伤合法目标（见 [`crate::state::KernelSlot::has_model_alias`] 的说明）。
    pub fn has_model_alias(&self, alias: &str) -> bool {
        self.inner.kernel.load().has_model_alias(alias)
    }

    /// 活配置是否装载了任何 model alias。写侧据此判「此刻能不能做存在性校验」——
    /// 空集 = 骨架/降级模式，校验一切皆假，须跳过而非拦死。
    pub fn has_any_model_alias(&self) -> bool {
        self.inner.kernel.load().has_any_model_alias()
    }

    /// 计量 served_by 归因：活配置里该 model alias 若**恰 1 个** provider，返回其配置 provider 名
    /// （如 `"mimo"`——账本 `(provider,model)` 据此命中国产原生 RMB 价）；failover 链 / 未声明 → `None`
    /// （宁缺勿错，等 TZ 暴露真 serving provider）。单次点查用（genmedia 提交/轮询归因）；chat 入口
    /// 请求路径读 [`KernelSlot::single_provider_for`] 快照版，与服务内核同代。
    pub fn single_provider_for(&self, model: &str) -> Option<String> {
        self.inner.kernel.load().single_provider_for(model)
    }

    /// 别名价格/上下文继承：给定入口/effective 别名，若它是「虚拟别名」（上游模型名 ≠ 别名，如
    /// `claude-sonnet-5` → `deepseek-v4-flash`）则返回其主 provider 上游真名，供计费 sink / 预算闸在
    /// **别名自身无价**时回落上游查价；别名 == 上游（真实模型名直接路由）→ `None`（无需回落，查价本就命中）。
    /// 单次点查用（入口请求路径读 [`KernelSlot::upstream_model_for`] 快照版，见 [`crate::admin::upstream_model_map`]）。
    pub fn upstream_model_for(&self, model: &str) -> Option<String> {
        self.inner.kernel.load().upstream_model_for(model)
    }

    /// 基名模型是否需要自动注入 `anthropic-beta: context-1m-2025-08-07`（上下文 >= 1M 的原生 Anthropic 变体）。
    /// 客户端（CC）仅对官方模型名自动发此 header；第三方模型（如 mimo）走原生路由时网关须补齐。
    /// 单次点查用（入口请求路径读 [`KernelSlot::needs_context_1m`] 快照版）。
    pub fn needs_context_1m(&self, base_model: &str) -> bool {
        self.inner.kernel.load().needs_context_1m(base_model)
    }

    /// P2.3：路由模型的 cache_control 注入 scope——活配置里该 model alias 下 `type="anthropic"` 的
    /// provider 名集（无 → `None`，内核弃置指针并标 lossy）。入口在路由解析后据此填
    /// `KernelRequest.cache_scope`；内核把指针展开为 TZ ModelProvider 形态 extra_body 条目，
    /// TZ 端按 (model, provider) 精确过滤——failover 至链上非 anthropic provider 自动不应用。
    /// 单次点查用（入口请求路径读 [`KernelSlot::anthropic_cache_scope`] 快照版）。
    pub fn anthropic_cache_scope(&self, model: &str) -> Option<fflocore_kernel::CacheControlScope> {
        self.inner.kernel.load().anthropic_cache_scope(model)
    }

    /// ADR 0019 D3 L1：路由模型的 `prompt_cache_key` 注入 scope——活配置里该 model alias 下 `type="openai"`
    /// 的 provider 名集（含国产 OpenAI 兼容 shim；无 → `None`，不注入）。入口在路由解析后据此填
    /// `KernelRequest.openai_cache_scope`；内核把 `/prompt_cache_key` 展开为 ModelProvider 形态 extra_body 条目，
    /// TZ 端按 (model, provider) 精确过滤——failover 至链上非 openai provider 自动不应用。
    /// 单次点查用（入口请求路径读 [`KernelSlot::openai_cache_scope`] 快照版）。
    pub fn openai_cache_scope(&self, model: &str) -> Option<fflocore_kernel::CacheControlScope> {
        self.inner.kernel.load().openai_cache_scope(model)
    }

    /// ADR 0019 D3 · L1：该 org 是否 opt-in provider 前缀缓存编排（`FFLOCORE_PREFIX_CACHE` 未配 → 恒 false）。
    /// 入口据此决定是否给请求注入 anthropic system-prompt-only `cache_control` / openai `prompt_cache_key`。
    pub fn prefix_cache_opted_in(&self, org_id: &str) -> bool {
        self.inner
            .prefix_cache
            .as_ref()
            .is_some_and(|set| set.contains(org_id))
    }

    /// L1 前缀缓存编排是否启用（配了 `FFLOCORE_PREFIX_CACHE`）。内省端点用。
    pub fn prefix_cache_enabled(&self) -> bool {
        self.inner.prefix_cache.is_some()
    }

    /// L1 前缀缓存 opt-in org 集（升序，仅供内省端点；未配 → 空）。
    pub fn prefix_cache_opted_in_orgs(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .inner
            .prefix_cache
            .as_ref()
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default();
        v.sort();
        v
    }

    /// RBAC Step 2c（ADR 0015 D6）：break-glass 内容读取审批是否强制（`FFLOCORE_BREAK_GLASS_CONTENT_APPROVAL`）。
    /// `true` = 平台读某 org 留存内容须该 org 有 active break-glass 窗口（[`admin_authz`](crate::admin_auth::admin_authz)
    /// 在 content-read 放行前查 [`TenantAdmin::has_active_break_glass`]）；`false` = 现状（持 content-read token 即可读）。
    pub fn break_glass_content_approval(&self) -> bool {
        self.inner.break_glass_content_approval
    }

    /// RBAC Step 2c（ADR 0015 D6「到期自动回收」）：起一个周期 reaper（每 60s）把过期的 break-glass 窗口
    /// 标 `expired`（状态干净 + 列表/审计可读）。**强制本就按 `expires_at` 惰性过期**（[`has_active_break_glass`]
    /// 不计过期行），故 reaper 是清理而非授权闸——少跑一轮也不会让过期窗口误判 active。仅配了租户库时起，
    /// 无库 → no-op。任务持 `Arc<dyn TenantAdmin>`、随进程存活（进程退出即随主任务结束）。
    ///
    /// [`has_active_break_glass`]: crate::tenant_admin::TenantAdmin::has_active_break_glass
    pub fn spawn_break_glass_reaper(&self) {
        let Some(admin) = self.inner.tenant_admin.clone() else {
            return;
        };
        // 监督 task：内层 reaper 若 panic（如 DB 故障下的非预期错误），JoinError 被外层 await 捕获、
        // 记录后延迟 60s 重启，避免 reaper 静默死亡致过期 break-glass 窗口永不回收（审计 P1-4）。
        tokio::spawn(async move {
            loop {
                let admin = admin.clone();
                let handle = tokio::spawn(async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                    loop {
                        tick.tick().await;
                        match admin.expire_stale_break_glass().await {
                            Ok(n) if n > 0 => {
                                tracing::info!(expired = n, "break-glass reaper：回收过期窗口")
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!(error = %e, "break-glass reaper 扫描失败（下轮重试）")
                            }
                        }
                    }
                });
                match handle.await {
                    // 内层 loop 发散、正常不返回。
                    Ok(()) => break,
                    // runtime 关停取消任务 → 监督一并退出（非 panic，不误报、不无谓退避）。
                    Err(je) if je.is_cancelled() => break,
                    // 真 panic（如 DB 故障下非预期错误）→ 记录后退避 60s 再重启，防 panic 风暴。
                    Err(je) => {
                        tracing::error!(error = %je, "break-glass reaper panic，60s 后重启");
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    }
                }
            }
        });
    }

    /// 活配置文件路径（`FFLOCORE_TZ_CONFIG`），供 `GET /admin/live-models` 内省已声明的可路由模型集；
    /// `None` = 未配活配置（passthrough / dummy 内核，无可路由模型可列）。仅暴露路径本身、绝不含凭证。
    pub fn tz_config_path(&self) -> Option<&Path> {
        self.inner.tz_config_path.as_deref()
    }

    /// 路由策略文件路径（`FFLOCORE_ROUTING_POLICIES`）——模式开关端点据此外科式改 `[[routing_policy]]`
    /// 的 mode 后调 [`reload_router`](Self::reload_router)；`None` = 路由未配（端点返 503）。
    pub fn routing_policies_path(&self) -> Option<&Path> {
        self.inner.routing_policies_path.as_deref()
    }

    /// capability/价目录 resolver（内置种子 + models.dev 富集）句柄。供 `GET /v1/models` 给标准
    /// OpenAI 模型对象补 `context_window` 等能力元数据（与 `/admin/live-models` 的 capability 同源）。
    /// `None` = passthrough / 部分测试构造（无富集，列表对象仅含标准字段）。仅暴露只读句柄、不含凭证。
    ///
    /// 返回**当前快照**的 owned `Arc`（共享热槽 `load_full`，运行期可被 overlay 上传热换）：调用方持有此
    /// `Arc` 期间视图稳定。务必绑定到命名变量再 `.as_deref()`（如各 call site 所做），别把
    /// `capability_resolver().as_deref()` 的裸 `&Resolver` 跨语句留存——借用检查器会挡，绑定变量更清晰。
    pub fn capability_resolver(&self) -> Option<Arc<fflocore_discovery::resolver::Resolver>> {
        self.inner
            .capability_resolver
            .as_ref()
            .map(|s| s.load_full())
    }

    /// 租户解析器句柄（P2a.2）：`Some` = 配了租户库、入口强制鉴权；`None` = 未配（passthrough，与 P1 一致）。
    pub fn tenant_resolver(&self) -> Option<Arc<dyn TenantResolver>> {
        self.inner.tenant_resolver.clone()
    }

    /// 租户管理凭证解析器句柄（RBAC Step 2a，ADR 0015）：`Some` = 配了租户库，admin 面可认租户级凭证；
    /// `None` = 未配（仅平台 env token）。供 [`admin_authz`](crate::admin_auth::admin_authz) 两层鉴权第二层。
    pub fn admin_cred_resolver(&self) -> Option<Arc<dyn AdminCredentialResolver>> {
        self.inner.admin_cred_resolver.clone()
    }

    /// 清**本地**鉴权缓存（仅本进程 moka，**不**广播）。跨副本失效订阅者收到信号时调此——
    /// 收到的信号本就来自他副本广播，再回广播会成环。无解析器（mock/passthrough）= no-op。
    /// RBAC Step 2a：一并清**租户管理凭证**缓存（吊销租户凭证零传播延迟，复用同一广播路径）。
    pub(crate) fn invalidate_auth_cache_local(&self) {
        if let Some(resolver) = self.inner.tenant_resolver.as_ref() {
            resolver.invalidate_all();
        }
        if let Some(resolver) = self.inner.admin_cred_resolver.as_ref() {
            resolver.invalidate_all();
        }
    }

    /// 清鉴权缓存并**跨副本广播**（多副本 v1，§4 P1）：先本地即时失效，再经 Redis pub/sub 通知其他副本。
    /// admin 改/停 vkey 后调此——撤销在本副本即时生效、在他副本 ~ms 生效（不再各等 ≤TTL）。
    /// 未配 Redis（`invalidation_publisher=None`）= 仅本地失效（**fail-open**，退化回 ≤TTL 跨副本，单副本无影响）。
    pub(crate) async fn invalidate_auth_cache_clustered(&self) {
        self.invalidate_auth_cache_local();
        if let Some(publisher) = self.inner.invalidation_publisher.as_ref() {
            publisher.broadcast().await;
        }
    }

    /// 成本计量 sink 句柄（P2b.1）：`Some` = 计量已启用，入口响应后异步落账本；`None` = 未启用（不计量）。
    pub fn metering(&self) -> Option<Arc<dyn MeteringSink>> {
        self.inner.metering.clone()
    }

    /// 内容留存 sink（P3b.1）：`Some` = 配了 `FFLOCORE_CLICKHOUSE_URL` 且建表成功；
    /// `None` = 未配 / CH 不可达（停用）。入口经 `tokio::spawn` 旁路调用、绝不阻塞热路径。
    pub fn retention(&self) -> Option<Arc<dyn RetentionSink>> {
        self.inner.retention.clone()
    }

    /// GDPR 级联删除出口（P3b.3）：`Some` = 留存已配（与 `retention` 同源）；`None` = 未配（admin 删返 409）。
    /// admin `DELETE /admin/retention/*` 经此同步删 CH+S3 并落审计。
    pub fn gdpr(&self) -> Option<Arc<dyn RetentionEraser>> {
        self.inner.gdpr.clone()
    }

    /// 数据资产读取层句柄（P5.1）：`Some` = 留存已配（与 `retention`/`gdpr` 同源）；`None` = 未配
    /// （admin `GET /admin/retention/*` 返 503 `NotEnabled`）。读取/检索/回放走此，org 强制隔离 + 落审计。
    pub fn retention_reader(&self) -> Option<Arc<dyn RetentionReader>> {
        self.inner.reader.clone()
    }

    /// 知识抽取导出句柄（P5.2a）：`Some` = 留存已配（与 `reader` 同源 CH）；`None` = 未配
    /// （admin `GET /admin/retention/{org}/export` 返 503 `NotEnabled`）。指针式导出走此。
    pub fn extraction_exporter(&self) -> Option<Arc<dyn ExtractionExporter>> {
        self.inner.extraction_exporter.clone()
    }

    /// 去重分析句柄（P5.2b·F9.3.2）：`Some` = 留存已配（与 `reader`/`exporter` 同源 CH）；`None` = 未配
    /// （admin `GET /admin/retention/{org}/dedup` 返 503）。机械精确去重报告走此。
    pub fn dedup_analyzer(&self) -> Option<Arc<dyn DedupAnalyzer>> {
        self.inner.dedup_analyzer.clone()
    }

    /// P5 挖掘 opt-in 授权句柄（P5.2a，ADR 0011 D4）：导出 handler 据此 gate（未 opt-in → 403）。
    /// 默认空集（全租户未 opt-in）。**与留存档位解耦**——「留了存 ≠ 授权挖掘」。
    /// B4b：返当前快照 `Arc`（`load_full`），运行期可被 [`swap_mining_optin`](Self::swap_mining_optin) 热换。
    pub fn mining_optin(&self) -> Arc<MiningOptInPolicy> {
        self.inner.mining_optin.load_full()
    }

    /// B4b 运行时热切：原子换上新挖掘 opt-in 授权（superadmin `PUT /admin/retention/{org}/mining-optin`）。
    /// 对**新**导出请求即时生效（在途请求持旧 `Arc` 不打断）。
    pub(crate) fn swap_mining_optin(&self, policy: MiningOptInPolicy) {
        self.inner.mining_optin.store(Arc::new(policy));
    }

    /// per-org BYOK 覆盖策略句柄（v2）：返当前快照 `Arc`（`load_full`），运行期可被
    /// [`swap_byok_overrides`](Self::swap_byok_overrides) 热换。GET 内省 / 热切派生用。
    pub fn byok_overrides(&self) -> Arc<ByokOverridePolicy> {
        self.inner.byok_overrides.load_full()
    }

    /// 运行时热切：原子换上新 per-org BYOK 覆盖策略（superadmin `PUT /admin/byok/{org}`）。
    /// 对**新**推理请求即时生效（在途请求持旧 `Arc` 不打断）。
    pub(crate) fn swap_byok_overrides(&self, policy: ByokOverridePolicy) {
        self.inner.byok_overrides.store(Arc::new(policy));
    }

    /// fleet 级 BYOK 强制默认（`FFLOCORE_BYOK_ENFORCE`）：per-org 未覆盖时的继承值。
    /// `GET /admin/byok` 内省展示用；分流判定走 [`effective_byok_enforce`](Self::effective_byok_enforce)。
    pub fn byok_enforce(&self) -> bool {
        self.inner.byok_enforce
    }

    /// 该 org 的**有效** BYOK 强制态（v2）：per-org 覆盖（enforce/exempt）优先，否则继承 fleet 级
    /// [`byok_enforce`](Inner::byok_enforce)。[`resolve_credentials`](Self::resolve_credentials) 据此分流。
    pub fn effective_byok_enforce(&self, org: &OrgId) -> bool {
        self.inner
            .byok_overrides
            .load()
            .effective_enforce(&org.0, self.inner.byok_enforce)
    }

    /// B4a 留存配置只读快照（档位 + 挖掘 opt-in + guardrail PII 状态）：`GET /admin/retention-config`
    /// 据此返回。boot 期一次性捕获、运行期只读（与 CH 是否配置无关——展示的是配置意图本身）。
    pub fn retention_config(&self) -> &RetentionConfigSnapshot {
        &self.inner.retention_config
    }

    /// guardrail 链句柄（P3④）：`Some` = 启用、入口 pre/post 据此脱敏/审核；`None` = 未配（passthrough）。
    pub fn guardrail(&self) -> Option<Arc<dyn fflocore_guardrail::GuardrailChain>> {
        self.inner.guardrail.clone()
    }

    /// L3 智能路由句柄（P3③）：`Some` = 启用、`KernelRequest` 构造前决策选 effective model；
    /// `None` = 未配（passthrough，零行为变更）。决策永不致请求失败（失败回落入口 model）。
    pub fn router(&self) -> Option<Arc<dyn fflocore_routing::Router>> {
        self.inner.router.load().router.clone()
    }

    /// L3.2 语义 embedder 句柄（P5.2b·F9.3.1 再校准给历史脱敏 query 算 embedding 用，复用**同一外接**
    /// embedder model，保证与现行质心同向量空间）。`Some` = embedder env 已配；`None` = 无（无语义路由意图
    /// → 再校准端点返 503，无法重算质心）。embedding 始终外接 API（FFLOCore不本地 embed）。
    pub fn embedder(&self) -> Option<Arc<dyn fflocore_routing::Embedder>> {
        self.inner.embedder.clone()
    }

    /// 分层预算闸句柄（P2b.2）：`Some` = 启用、入口前置闸据此 402/告警；`None` = 未配（passthrough）。
    pub fn budget_gate(&self) -> Option<Arc<dyn BudgetGate>> {
        self.inner.budget_gate.clone()
    }

    /// per-VKey 限流闸句柄（P2b.3）。`Some` = 启用、入口前置闸据此 429；`None` = 未配（passthrough）。
    pub fn rate_limiter(&self) -> Option<Arc<dyn RateLimitGate>> {
        self.inner.rate_limiter.clone()
    }

    /// 限流是否处于 fail-open 降级（/readyz 用）。
    pub fn rate_limiter_status(&self) -> &'static str {
        match &self.inner.rate_limiter_degraded {
            Some(flag) if flag.load(std::sync::atomic::Ordering::Relaxed) => {
                "degraded: redis unreachable"
            }
            Some(_) => "ok",
            None => "disabled",
        }
    }

    /// 启动期迁移状态（/readyz 用，F0/P0-4）：`applied` / `degraded: db unreachable`（PG 启动期暂态
    /// 不可达、跳过迁移降级起，待 PG 恢复后重启自愈）/ `disabled`（未配 DATABASE_URL）。boot 定格。
    pub fn db_migration_status(&self) -> &'static str {
        self.inner.db_migration_status
    }

    /// 模型级自适应限速闸句柄（ADR 0018 Layer C'）。`Some` = 启用、入口按 effective model 自限 +
    /// 从上游 429 反馈学习；`None` = 未配（零行为变化）。
    pub fn adaptive_rate_limiter(&self) -> Option<Arc<dyn AdaptiveRateGate>> {
        self.inner.adaptive_rate_limiter.clone()
    }

    /// 自适应限速降级态（/readyz 用）：`disabled`（未配）/`ok`/`degraded: redis unreachable`（fail-open）。
    pub fn adaptive_rate_limiter_status(&self) -> &'static str {
        match &self.inner.adaptive_rate_limiter {
            Some(gate) if gate.degraded() => "degraded: redis unreachable",
            Some(_) => "ok",
            None => "disabled",
        }
    }

    /// 上游 provider 静态 RPM 闸句柄（ADR 0018 Layer C''）。`Some` = 启用、入口按 (provider × 凭证槽)
    /// 按配置的硬额度自限；`None` = 未配（零行为变化）。
    pub fn upstream_rate_limiter(&self) -> Option<Arc<dyn UpstreamRateGate>> {
        self.inner.upstream_rate_limiter.clone()
    }

    /// 上游静态限速状态（/readyz 用）：`disabled`（未配）/`ok`/`degraded: redis unreachable`。
    ///
    /// 两条 degraded 路径都要报出来（codex P2）：① 运行期 Redis 抖动 → 闸装着但 fail-open 放行；
    /// ② **配了却因启动期 Redis 不可达根本没装起来** → 保护完全缺席、且不会自愈（须修 Redis 后重启）。
    /// ② 若沿用 `None ⇒ disabled` 就会与「压根没配」同形、被 `/readyz` 当成 up，静默掩盖保护消失。
    pub fn upstream_rate_limiter_status(&self) -> &'static str {
        match &self.inner.upstream_rate_limiter {
            Some(gate) if gate.degraded() => "degraded: redis unreachable",
            Some(_) => "ok",
            None if self.inner.upstream_limits_configured => "degraded: redis unreachable",
            None => "disabled",
        }
    }

    /// L0 全 prompt 精确指纹缓存闸句柄（ADR 0019 D2）。`Some` = 启用、ingress 对 opt-in org 的确定性请求
    /// 查/写缓存；`None` = 未配 / 启动期 Redis 不可达（零行为变化）。
    pub fn exact_cache(&self) -> Option<Arc<dyn crate::exact_cache::ExactCache>> {
        self.inner.exact_cache.clone()
    }

    /// L0 精确缓存子系统状态（内省用）：`disabled`（未配）/`ok`/`degraded: redis unreachable`（fail-open）。
    pub fn exact_cache_status(&self) -> &'static str {
        match &self.inner.exact_cache {
            Some(gate) if gate.degraded() => "degraded: redis unreachable",
            Some(_) => "ok",
            None => "disabled",
        }
    }

    /// admin 面各角色 bearer token（RBAC，ADR 0009）：供 [`crate::admin_auth`] 角色感知中间件解析
    /// presented token→角色、判定最小权限；全空 = 中间件全拒 403。
    pub fn admin_tokens(&self) -> &AdminTokens {
        &self.inner.admin_tokens
    }

    /// admin 动作的 actor 标识（P2b.5，落审计 `actor` 列）；未配回退 `admin`。
    pub fn admin_actor(&self) -> &str {
        self.inner.admin_actor.as_deref().unwrap_or("admin")
    }

    /// 审计 sink 句柄（P2b.5）：`Some` = 审计已启用，admin 动作同步落账；`None` = 未启用（不审计）。
    pub fn audit(&self) -> Option<&Arc<dyn AuditSink>> {
        self.inner.audit.as_ref()
    }

    /// 账本读侧句柄（P1）：`Some` = 配了 DATABASE_URL，admin `GET /admin/{usage,logs,cost}` 经此只读账本；
    /// `None` = 未配库（admin 读 409）。读侧行级隔离仍收口在 `OrgScope`。
    pub fn usage(&self) -> Option<&Arc<dyn UsageReader>> {
        self.inner.usage.as_ref()
    }

    /// 租户治理读侧句柄（P3）：`Some` = 配了 DATABASE_URL，admin `GET /admin/tenants/{org}` 经此读组织树；
    /// `None` = 未配库（admin 读 409）。读侧行级隔离仍收口在 `OrgScope`。
    pub fn tenant_admin(&self) -> Option<&Arc<dyn TenantAdmin>> {
        self.inner.tenant_admin.as_ref()
    }

    /// 企业 P1（契约 D4）：join 兑换限流闸句柄（恒启用；`POST /v1/org/join` 的固定窗口闸）。
    pub fn join_gate(&self) -> &Arc<crate::ingress::JoinRateLimiter> {
        &self.inner.join_gate
    }

    /// 企业 P1（契约 D4）：配置的外部 https origin（`FFLOCORE_EXTERNAL_ORIGIN`）——join 兑换响应里
    /// 生成 `profile.url` 用；保留端口、**绝不**取 Host/X-Forwarded-Host 拼 URL。未配 → None。
    pub fn external_origin(&self) -> Option<&String> {
        self.inner.external_origin.as_ref()
    }

    /// 生成子系统句柄（ADR 0017 切片1b）：`Some` = 配齐生成上游 + S3，`POST /v1/genmedia/images` /
    /// `GET /v1/genmedia/artifacts/*` 经此调上游出图 + 产物中继；`None` = 未配（生成端点 503）。
    pub fn genmedia(&self) -> Option<Arc<GenMediaState>> {
        self.inner.genmedia.load_full()
    }

    /// genmedia **有效模型白名单**句柄（L2b：出编译期、可热改）。`load_full()` 取当前句柄——**submit 准入校验**
    /// （图像/音频/视频在册否）、图像/音频 family 路由（`genmedia_credential_slot`）皆经此。**视频 family（routing/
    /// slot/计费口径）在 submit 时据此定、随 job 行持久（`billing_family`），poll 据持久值复原、不再读本白名单**
    /// （L2b review P1 彻底解：在途 job 免疫跨 family 热改；仅 0013 前的 legacy NULL 在途 job 回退实时推导）。
    /// **与 [`genmedia`](Self::genmedia) 解耦**：白名单永远有效（默认 const），不随 provider 是否就绪而 `None`——保留
    /// 「先判模型在册(400) 再判子系统启用(503)」的语义。各 handler 入口 `load` 一次、持有到请求结束（单请求内一致，
    /// 免受并发 reload 影响）。
    pub fn genmedia_model_sets(&self) -> Arc<GenMediaModelSets> {
        self.inner.genmedia_models.load_full()
    }

    /// 测试专用：原子热替换有效白名单（模拟 superadmin 在 submit→poll 间跨 family 热改），用于核 L2b review P1
    /// 「在途 job 据持久 submit-time family 而非实时白名单计费/路由」。仅 `cfg(test)`——生产改白名单走
    /// [`reload_genmedia`](Self::reload_genmedia)（配置文件真源）。
    #[cfg(test)]
    pub(crate) fn set_genmedia_model_sets_for_test(&self, sets: GenMediaModelSets) {
        self.inner.genmedia_models.store(Arc::new(sets));
    }

    /// genmedia 平台级配置只读视图（L2a status 回显）：实时算各家 **effective** base_url + 配置文件是否可写。
    /// 配了文件则读文件 overlay env 初值（解析失败回退 env）；无 S3（无重建上下文）→ 全空 + `config_writable=false`。
    /// admin 低频读，文件 IO 可接受（同写端点 reload 一致的 overlay 逻辑，但只取非敏感 base_url，绝不回显 key）。
    pub fn genmedia_effective_view(&self) -> GenMediaEffectiveView {
        let Some(ctx) = self.inner.genmedia_rebuild.as_ref() else {
            return GenMediaEffectiveView {
                config_writable: false,
                gemini_base: None,
                sensenova_base: None,
                seedance_base: None,
                veo_base: None,
                mimo_base: None,
            };
        };
        let up = match ctx.config_path.as_deref() {
            Some(path) => load_genmedia_config(path)
                .map(|f| ctx.env_fallback.overlaid_with(&f))
                .unwrap_or_else(|_| ctx.env_fallback.clone()),
            None => ctx.env_fallback.clone(),
        };
        GenMediaEffectiveView {
            config_writable: ctx.config_path.is_some(),
            gemini_base: up.gemini_base,
            sensenova_base: up.sensenova_base,
            seedance_base: up.seedance_base,
            veo_base: up.veo_base,
            mimo_base: up.mimo_base,
        }
    }

    /// 当前价目录该模型条目（F4.6 读侧对账用）：经 `capability_resolver`（编译期矩阵 + 富集，运行期只读
    /// `Arc`）`resolve(provider, model)` 取**当前生效价**——与账本写时落账价比对即「价目录漂移」对账信号。
    /// `None` = 网关未装能力 resolver / 该 `(provider, model)` 当前无价。同 ingress A2 strip 的查询出口共用此 resolver。
    pub fn pricing_for(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Option<fflocore_discovery::pricing::Pricing> {
        self.inner
            .capability_resolver
            .as_ref()?
            .load()
            .resolve(provider_id, model_id)
            .capability
            .pricing
    }

    /// 该 `(provider, model)` **经人工 override 命中**的价（reconcile 安全识别 genmedia 出图行用）。
    /// 仅当 `resolve` 主导来源是 [`Provenance::Override`](fflocore_discovery::protocol::Provenance::Override)
    /// —— 即 `overrides.toml` 对该精确键给了价 —— 才返回 `Some`；litellm/种子按**模型名**命中的价
    /// `source≠Override` → 返回 `None`。
    ///
    /// 用途（F4.6 对账）：`provider=None` 且无 `billed_seconds` 的行有两种同形来源——genmedia 旁路出图
    /// （空 provider + 人工刊例价覆盖，如 `gemini-3-pro-image`）vs chat failover「宁缺勿错」不归因。前者经此
    /// 命中价 → 与写侧（[`sink`](fflocore_metering::sink) 同走 `resolve("", model)`）同源做 model-only 重算、
    /// 出图行可对账；后者无空 provider override（litellm 按名命中的 chat 价不算）→ 返回 `None`、对账编排方
    /// 据此保留 `Unresolvable`，**不**让 litellm 给 chat 模型套上未必正确的价。
    pub fn override_pricing_for(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Option<fflocore_discovery::pricing::Pricing> {
        let resolved = self
            .inner
            .capability_resolver
            .as_ref()?
            .load()
            .resolve(provider_id, model_id);
        if resolved.source == fflocore_discovery::protocol::Provenance::Override {
            resolved.capability.pricing
        } else {
            None
        }
    }

    /// 内核状态文案（克隆：数据在 `ArcSwap` 守卫之后，借不出 `&str`；仅 `/readyz`、启动日志等冷路径用）。
    pub fn kernel_status(&self) -> String {
        self.inner.kernel.load().status.clone()
    }

    /// tower TimeoutLayer 的天花板（= max(全局默认, per-model 覆盖)），供 [`crate::app::build_router`] 装配。
    /// 精确的 per-model 超时在 handler 内施加（见 [`model_timeout`](Self::model_timeout)）；外层只兜底、不抢先。
    pub fn max_request_timeout(&self) -> Duration {
        self.inner.max_timeout
    }

    /// 指定模型的网关超时（P2.0g）：有 per-model 覆盖则用之，否则回退全局默认。入口在 handler 内据此施加。
    pub fn model_timeout(&self, model: &str) -> Duration {
        match self.inner.model_timeouts.get(model) {
            Some(&secs) => Duration::from_secs(secs),
            None => self.inner.request_timeout,
        }
    }

    /// 取数据面并发额度（审计 R7/F15）：`None` = 额度耗尽，入口应即时 503 卸载（不排队）。
    /// 非流式 handler 持 permit 到响应构造完；流式把 permit 挂进流适配器——**整条流的生命周期**
    /// 都占一个额度，drop（自然结束 / 客户端断开 / idle 超时）即归还。
    pub fn data_permit(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.inner.limits.gate.clone().try_acquire_owned().ok()
    }

    /// 流式逐块 idle 超时（审计 R7/F16）；`ZERO` = 关闭。
    pub fn stream_idle_timeout(&self) -> Duration {
        self.inner.limits.stream_idle
    }

    /// 流式总时长上限（三方安全审计 H-1）；`ZERO` = 关闭。
    pub fn stream_max_duration(&self) -> Duration {
        self.inner.limits.stream_max_duration
    }

    /// 流式 full 档内容累计器字节上限（审计 R7/F16）；`0` = 不设限。
    pub fn retention_stream_byte_cap(&self) -> usize {
        self.inner.limits.retention_stream_byte_cap
    }

    /// 入站请求体字节上限（审计 FINDING-19/B7）：供 [`crate::app::build_router`] 装配
    /// `DefaultBodyLimit::max`。默认 2 MiB（= axum 隐式默认，零行为变化），env 可调。
    pub fn max_request_bytes(&self) -> usize {
        self.inner.limits.max_request_bytes
    }

    /// reasoning 跨轮回传剥离的全局灰度开关（P2.0e）：入口填 `KernelRequest.strip_reasoning_history`。
    pub fn strip_reasoning_history(&self) -> bool {
        self.inner.strip_reasoning_history
    }

    /// A2：discovery 驱动的 strip 决策查询（键 = 路由后 effective 基名，model-only）。
    /// `Some(d)` = overrides.toml 显式覆写该模型；`None` = 无 resolver / 无覆写 → 内核回退名字模式表。
    pub fn strip_decision_for(&self, model: &str) -> Option<fflocore_ir::reasoning::StripDecision> {
        self.inner
            .capability_resolver
            .as_ref()?
            .load()
            .strip_decision_for(model)
    }
}

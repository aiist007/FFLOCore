//! `AppState` 热重载：内核 / 模型库 / 路由 / genmedia / 限流表的免重启热替换。
//! 拆自 `state.rs`（AppState 审计 P2b，拆文件不拆类型）；`use super::*` 继承父模块全部导入与类型。
use super::*;

impl AppState {
    /// 用指定配置文件**重建** L4 内核并原子热替换（D 线精化核心）。
    ///
    /// TZ 嵌入内核无原地 reload：以新配置 `embedded(path)` 建**全新**句柄，**成功才 `store` 换上**；
    /// 失败原样返回 [`KernelError`]、**旧内核继续服务**（fail-safe，热重载绝不打断在途请求）。
    pub(crate) async fn reload_from_path(&self, config_path: &Path) -> Result<(), KernelError> {
        let kernel = TensorZeroKernel::embedded(config_path).await?; // 失败 → 旧槽位原封不动
        // P3 PR-3：与新 kernel 同源重算 model alias 集（含新增的 `base#<token>` 变体）+ served_by
        // 归因 map + anthropic provider scope map（P2.3），原子换上。
        // 共享热槽取当前快照 Arc（getter 返回 owned Arc），持有到 catalog 装配完成。
        let resolver = self.capability_resolver();
        let catalog = load_model_catalog(config_path, resolver.as_deref()).await;
        // grok PR-3 P2：日志打 alias 数量——fail-soft 空集（瞬时 fs/toml 问题）时运维可即时发现协议感知静默退化。
        let alias_count = catalog.aliases.len();
        let attributable_count = catalog.single_provider.len();
        let cacheable_count = catalog.anthropic_providers.len();
        let openai_cacheable_count = catalog.openai_providers.len();
        let _context_1m_count = catalog.context_1m_base_models.len();
        self.inner.kernel.store(Arc::new(KernelSlot {
            kernel: Some(Arc::new(kernel) as Arc<dyn ReliabilityKernel>),
            status: "ready".to_string(),
            model_aliases: catalog.aliases,
            single_provider: catalog.single_provider,
            primary_provider: catalog.primary_provider,
            anthropic_providers: catalog.anthropic_providers,
            anthropic_bearer_providers: catalog.anthropic_bearer_providers,
            openai_providers: catalog.openai_providers,
            context_1m_base_models: catalog.context_1m_base_models,
            anthropic_max_output: catalog.anthropic_max_output,
            effort_levels: catalog.effort_levels,
            upstream_models: catalog.upstream_models,
            byok_chain_slots: catalog.byok_chain_slots,
        }));
        tracing::info!(
            config = %config_path.display(),
            aliases = alias_count,
            attributable = attributable_count,
            cacheable = cacheable_count,
            openai_cacheable = openai_cacheable_count,
            "L4 内核已热重载 (ready)"
        );
        Ok(())
    }

    /// 从 bootstrap 记录的配置路径热重载（`POST /admin/reload` 用），返回重载后的状态文案。
    /// 无配置源 → [`ReloadError::NotConfigured`]；重建失败 → [`ReloadError::Build`]（旧内核仍服务）。
    ///
    /// 内核换成功但路由器重建失败时，半状态「新内核 + 旧路由器」会**持续存在**——经
    /// `fflocore_reload_router_stale` gauge 暴露（置 1，运维告警 `== 1`），非仅一条 warn。
    pub async fn reload(&self) -> Result<String, ReloadError> {
        let path = self
            .inner
            .tz_config_path
            .as_ref()
            .ok_or(ReloadError::NotConfigured)?;
        self.reload_from_path(path).await?;
        // 内核 reload 成功后顺带重建 router（实时路由热重载）。router 与内核**独立**：router 重建失败仅
        // **warn + 旧 router 续**（fail-safe），**不**让内核 reload 回退（坏 embedder 不应挡内核热替换）。
        // 模式开关端点另走 `reload_router` 直取 Result（须把开关失败上报 502）。
        if let Err(e) = self.reload_router().await {
            tracing::warn!(error = %e, "reload：内核已热替换，但路由器重建失败（旧路由继续服务）");
            // 半状态「新内核 + 旧路由器」持续存在直到下次成功 reload——升格为可告警 gauge（非瞬时窗口）。
            metrics::gauge!(fflocore_observability::names::RELOAD_ROUTER_STALE).set(1.0);
        }
        Ok(self.kernel_status())
    }

    /// 用「内置 + 给定 overlay」重建模型库 resolver 并**原子热换**——计费 sink / 预算闸 / 展示三处共享同一
    /// `ArcSwap`，一次 `store` 全见新价（改价/补上下文免重启即对账单 + 预算闸 F10 + live-models 同步生效）。
    /// `overlay` 由上传端点解析 + 语义校验后传入；本方法只 `from_builtin().with_overlay()` 重组 + 换槽，
    /// **不碰内核/路由**（价表与路由正交）。无共享 resolver（内置种子损坏）→ `Err(NotConfigured)`；
    /// 内置重建失败（极罕见）→ `Err(Build)`。
    pub(crate) async fn swap_model_library(
        &self,
        overlay: fflocore_discovery::ModelLibraryOverlay,
    ) -> Result<(), ModelLibrarySwapError> {
        let shared = self
            .inner
            .capability_resolver
            .as_ref()
            .ok_or(ModelLibrarySwapError::NotConfigured)?;
        let rebuilt = fflocore_discovery::resolver::Resolver::from_builtin()
            .map_err(|e| ModelLibrarySwapError::Build(e.to_string()))?
            .with_overlay(overlay);
        shared.store(Arc::new(rebuilt));
        // 热槽换了新 resolver，但槽里那几张**从 resolver 派生**的表还是旧值——补算一次（见下）。
        self.refresh_resolver_derived_catalog().await;
        Ok(())
    }

    /// resolver 热换后重算 [`KernelSlot`] 里三张 **resolver 派生**表（`context_1m_base_models` /
    /// `anthropic_max_output` / `effort_levels`）并原子换槽——内核句柄、路由、其余目录字段原封不动。
    ///
    /// 不补这一下，热更新对这三件事就是**半生效**：overlay 改了 `context_window` / `max_output` /
    /// `reasoning_effort_levels`，展示侧（直读 resolver 热槽）立刻可见，而**请求路径**读的是槽里
    /// bootstrap/reload 期算好的旧值，要等一次无关的全量 reload 或重启才跟上（codex #524 P2）。
    ///
    /// 只换这三张：其余目录表（alias 集 / 归因 / 协议 scope / upstream 名 / BYOK 槽集）描述的是**活配置
    /// 与内核的对应关系**，必须与内核同生命周期——那些跟着 [`reload_from_path`](Self::reload_from_path)
    /// 走，价表热换不该顺手把它们改了（配置文件可能已被编辑但内核尚未重建）。
    async fn refresh_resolver_derived_catalog(&self) {
        let Some(path) = self.inner.tz_config_path.clone() else {
            return; // 无配置源（骨架 / 降级槽）：三张表本就是空集，无可重算
        };
        let resolver = self.capability_resolver();
        let catalog = load_model_catalog(&path, resolver.as_deref()).await;
        let cur = self.inner.kernel.load();
        self.inner.kernel.store(Arc::new(KernelSlot {
            kernel: cur.kernel.clone(),
            status: cur.status.clone(),
            model_aliases: cur.model_aliases.clone(),
            single_provider: cur.single_provider.clone(),
            primary_provider: cur.primary_provider.clone(),
            anthropic_providers: cur.anthropic_providers.clone(),
            anthropic_bearer_providers: cur.anthropic_bearer_providers.clone(),
            openai_providers: cur.openai_providers.clone(),
            // ↓ 仅这三张随新 resolver 重算
            context_1m_base_models: catalog.context_1m_base_models,
            anthropic_max_output: catalog.anthropic_max_output,
            effort_levels: catalog.effort_levels,
            upstream_models: cur.upstream_models.clone(),
            byok_chain_slots: cur.byok_chain_slots.clone(),
        }));
    }

    /// 据 bootstrap 记录的路由策略路径**重建路由器并原子热换**（实时路由后台可开 / 模式开关用）。
    ///
    /// 无路径（`FFLOCORE_ROUTING_POLICIES` 未配）→ `Ok(false)`（路由未配、无可重建，模式开关据此返 503）；
    /// 重建失败（解析/校验/缺 embedder/embed）→ **`Err`**（**旧 router 原封不动**继续服务，fail-safe，对偶
    /// [`reload_from_path`](Self::reload_from_path)）；成功换上 → `Ok(true)`。
    pub(crate) async fn reload_router(&self) -> Result<bool, String> {
        let Some(path) = self.inner.routing_policies_path.clone() else {
            // 未配路由策略 → passthrough，无内核/路由器一致性概念，标健康。
            metrics::gauge!(fflocore_observability::names::RELOAD_ROUTER_STALE).set(0.0);
            return Ok(false); // 未配路由策略文件
        };
        // 失败 → 旧 router 不动 + 提前返回 Err（不触 gauge：单独热切失败不新增「新内核+旧路由器」，
        // 该 gauge 由 `reload()` 在内核已换、路由器重建失败时置 1；下方 Ok 路径置 0 表已重新一致）。
        let new_router = rebuild_router(&path, self.inner.embedder.as_ref()).await?;
        self.inner.router.store(Arc::new(RouterSlot {
            router: Some(new_router),
        }));
        // 路由器据当前策略重建成功 → 与内核重新一致（清除任何先前的半状态告警）。
        metrics::gauge!(fflocore_observability::names::RELOAD_ROUTER_STALE).set(0.0);
        Ok(true)
    }

    /// 据 bootstrap 记录的重建上下文**重建生成子系统并原子热换**（L2a，`PUT /admin/genmedia/config` 改 key/base_url 后调）。
    ///
    /// 无重建上下文（boot 未装 S3）→ `Ok(false)`（子系统无启用前提、无可重建）；配了文件则重读文件覆盖 env 初值
    /// （文件解析失败 → **`Err`**，**旧句柄原封不动**继续服务，fail-safe 对偶 [`reload_router`](Self::reload_router)）；
    /// 重建后 `Some` → `Ok(true)`，重建后仍 `None`（如配了空文件且 env 也空）→ `Ok(false)`。同步（provider 构造无网络
    /// IO，job 库惰性连接）。在途请求持有旧 `Arc`，换上新句柄不打断它们（同 router 热槽语义）。
    pub(crate) fn reload_genmedia(&self) -> Result<bool, String> {
        let Some(ctx) = self.inner.genmedia_rebuild.as_ref() else {
            return Ok(false); // 无 S3 → 生成子系统无启用前提，无可重建
        };
        // 配了文件则加载一次（同时喂 L2a upstreams 覆盖 + L2b 白名单覆盖）。解析失败 → Err：旧句柄不动，写端点
        // 据此返 502（绝不把错误配置换上线）。无 config_path → 仅 env 初值 + 默认 const 白名单。
        let file = match ctx.config_path.as_deref() {
            Some(path) => Some(load_genmedia_config(path)?),
            None => None,
        };
        let upstreams = match &file {
            Some(f) => ctx.env_fallback.overlaid_with(f),
            None => ctx.env_fallback.clone(),
        };
        let new_sets = GenMediaModelSets::from_config_file(file.as_ref());
        new_sets.warn_video_family_conflicts(); // grok P2-a：cross-family 误配热切期告警
        new_sets.warn_image_family_conflicts(); // 同上，图像 family（gemini/sensenova）
        let new_state = build_genmedia_state(&upstreams, ctx.database_url.as_deref(), &ctx.s3);
        let enabled = new_state.is_some();
        // 白名单与 provider 各自 ArcSwap、两次 store 非原子；但每个请求在入口各 `load` 一次、持有到结束（单请求内
        // 一致），故跨句柄的短暂窗口对**同步**请求无害——最坏一两个在途请求 400/503，不出现单请求内路由/计费撕裂。
        // 唯一例外是**异步视频 job 的 poll 计量**：它用 poll 时白名单判 family（job 不存 submit 时 family），超管在
        // submit→poll 间跨 family 热改同一模型时量纲以 poll 时为准——极窄运维误操作窗口，且 provider 随之改家、回源
        // 多半失败不终态故不计费（见 ingress `billed_seconds` 处注释）。
        self.inner.genmedia_models.store(Arc::new(new_sets));
        self.inner.genmedia.store(new_state);
        Ok(enabled)
    }

    /// 据 `FFLOCORE_RATE_LIMITS` 文件**重读并原子热换** per-VKey 限流规则表（阶段二，`PUT /admin/ratelimits/{org}`
    /// 改 RPM/TPM 后调）。限流闸未启用（无 Redis / 无文件）→ `Ok(())`（无可热换；写端点已先 409 拦下，不会到这）；
    /// 文件解析失败 → **`Err`**，**旧规则表原封不动**继续生效（fail-safe，对偶 [`reload_genmedia`](Self::reload_genmedia)），
    /// 写端点据此回滚文件。路径取 bootstrap 记录的 [`rate_limits_path`](Inner::rate_limits_path)（与
    /// `reload_router`/`reload_from_path` 同款「boot 记路径、reload 读字段」，不再运行时重读 env）。同步（纯解析 +
    /// 内存原子 store，无网络 IO）。在途 `check` 持有旧快照，换上新表只影响后续请求（不撕裂在途判定）。
    pub(crate) fn reload_rate_limits(&self) -> Result<(), String> {
        let Some(limiter) = self.inner.rate_limiter.as_ref() else {
            return Ok(()); // 限流未启用 → 无可热换
        };
        let Some(path) = self.inner.rate_limits_path.as_ref() else {
            return Ok(()); // 无源文件路径（限流启用必有此路径，防御性返回）
        };
        let seeds = load_rate_limits(path)?; // 解析失败 → Err，旧表原封不动
        let map = seeds
            .into_iter()
            .map(|s| {
                (
                    s.virtual_key_id,
                    RateLimit {
                        rpm: s.rpm,
                        tpm: s.tpm,
                    },
                )
            })
            .collect();
        limiter.reload_limits(map);
        Ok(())
    }
}

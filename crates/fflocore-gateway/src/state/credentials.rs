//! `AppState` 凭证读写：全局/组织上游凭证增删查、解析，及 genmedia 凭证解析。
//! 拆自 `state.rs`（AppState 审计 P2b，拆文件不拆类型）；`use super::*` 继承父模块全部导入与类型。
use super::*;

/// 方案 A 轮换的**路由归属判定**：base slot 为 `pool_base` 的池，是否服务了代表 provider 为
/// `route_provider` 的本次请求。凭证 map 含全局所有 provider 的 slot，故须据此把轮换限定到本请求真正
/// 路由到的池，否则跨 provider 误记账号用量/失败（独立审查发现）。约定 slot=`<provider_key>_api_key`
/// （`discovery/compiler.rs`）：
/// - `Some(p)`（单-provider 路由）→ 仅当 `pool_base == "<p>_api_key"` 时相关；base 不合约定（无 `_api_key`
///   后缀）→ 无法据名判定，**保守视为相关**（宁多轮换不漏，不因命名习惯致功能回退）。
/// - `None`（混链模型 `single_provider_for=None` / passthrough 无路由）→ 链内哪个 provider 服务本不可知，
///   **保守全相关**（这些本就是模糊的多候选场景，见 `names.rs` 精确性注）。
fn pool_serves_route(pool_base: &str, route_provider: Option<&str>) -> bool {
    match route_provider {
        Some(p) => match pool_base.strip_suffix("_api_key") {
            // 精确匹配优先；不中再剥协议原生变体的 `-anthropic` 后缀（compile_native_variants 约定，
            // 如 `sensenova-anthropic` 与基名同槽同账号池）重试——否则原生路由绕过轮换钉死 base slot。
            // 顺序不可反：名字本体含 `-anthropic` 且自带同名池（`foo-anthropic_api_key`）的独立 provider
            // 须先命中自己的池，无条件剥后缀会把它错并进 `foo_api_key` 池（codex 审出）。
            Some(pk) => pk == p || pk == p.strip_suffix("-anthropic").unwrap_or(p),
            None => true,
        },
        None => true,
    }
}

/// 本请求**一次轮换的快照**：选中的成员槽 + 它所属池的 base 与成员表，三者全部取自
/// [`AppState::apply_credential_rotation`] 当时读到的**同一份**配置（`load_full()` 的 Arc 快照）。
///
/// 为什么池身份必须**带出来**、而不是事后按成员名反查活状态（codex 二审 P2）：
/// - 轮换池支持热切（[`AppState::swap_credential_rotation`]，对新请求即时生效）。解析与「上游 429 后
///   换 key」之间若管理员改了配置，事后反查读到的是**新**快照：选中成员可能已改属别的 base、或整个
///   消失 ⇒ 覆写错 base（真正轮换的那个 base 仍装着刚失败的 key，重试原样重发）或漏掉本可救的重试。
/// - 同一个非-base 成员出现在**两个池**里时，按成员名反查会命中 base 排序靠前的那个，同样覆写错 base。
///   ⚠️ 这个形状**仍然到得了运行期**，别以为写侧拦了就不用管：
///   [`crate::admin::credentials::validate_rotation_pools`]（控制台写入路径）现在会拒它，但
///   [`fflocore_config::parse_credential_rotation_toml`]（启动侧加载路径）**刻意没跟着收紧**——
///   给启动侧加新拒绝会让一份已在跑的池文件下次重启起不来。所以运维手写的 / 收紧之前就落盘的
///   池文件照样能带着这个形状启动，本快照仍是这条路径上唯一的兜底。
///
/// 带快照把这两个坑一起消掉，无需任何「歧义就放弃」的启发式兜底。
#[derive(Clone, Debug)]
pub(crate) struct RotatedPool {
    /// 本请求选中、并被覆写进 `base` 槽的成员 slot 名。
    pub chosen: String,
    /// 被覆写的 base 槽名（provider 条目 `dynamic::<base>` 引用的就是它）。
    pub base: String,
    /// 该池的成员表（快照当时的那份）。
    pub members: Vec<String>,
    /// **覆写前** base 槽里的值 = base 账号自己的密钥；`None` = 轮换前 map 里本就没有 base 槽。
    ///
    /// 为什么要留：轮换会把选中成员的密钥写进 base 槽，base 账号自己那把就此从 map 里消失。若不留，
    /// 上游 429 后换 key 时只能把 base **整个排除**在候选之外（否则读 `map[base]` 拿到的是刚失败的那把、
    /// 原样重发）——于是 `[base, member]` 这种两成员池在选中 member 时**一次重试都做不了**，更大的池也
    /// 白白少一个可用账号（codex 四审 P2）。留下原值即可让 base 与其它成员平等地参与重试。
    pub base_secret: Option<ClientSecretString>,
}

/// **会话粘性**（P0-1/⑥）：把同一会话钉到池里**同一个成员**上，从而不砸上游的 per-key prompt 缓存。
///
/// 判据是**会话 id**（`identity.session_id`，客户端给的）：同一会话 → 同一游标 → 同一成员；不同会话按
/// hash 散开。**无状态**：不建表、不放 TTL、不加配置 —— 因此
/// - 会话 id 缺失（空串）→ 返回 `None`，调用方退回原来的 `fetch_add` 纯轮询，**旧行为逐字保留**；
/// - 池成员表变了（热切 / 某成员退避被跳过）→ 映射自然重排，不需要任何失效逻辑。
///
/// ⚠️ **与计划里那个二选一的关系**：计划 §待确认① 问的是「粘住期间是否**禁止**该池轮换（省钱但降低
/// 账号均衡）」。这里走**第三条路** —— 不禁止轮换，而是让轮换**按会话一致**：同一会话固定钉一个成员，
/// 不同会话仍散到不同成员上。好处是负载仍会分散（池里有几个账号，会话流就被摊到几个账号上）；
/// 代价是**活跃会话很少时**会集中到少数账号 —— 那时 ⑤ 的 `CREDENTIAL_ROTATION_TOTAL{slot}` 会直接看出来，
/// 而 AIMD 退避会把会话从被限速的账号上挪走（自愈）。
///
/// ⚠️ 用**固定种子**的 hash（`DefaultHasher::new()`）：`RandomState` 每次调用重新播种，反而拿不到稳定性。
/// 固定种子意味着客户端可以挑会话 id 把自己钉到某个成员上 —— 那只影响**负载分布**，不构成越权（用的仍是
/// 它自己那份凭证池），且会话一多就被摊平。
fn session_sticky_cursor(pool_base: &str, session_key: &str) -> Option<usize> {
    use std::hash::{Hash, Hasher};
    if session_key.is_empty() {
        return None;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // 池名参与散列：同一会话在不同池里**各自独立**选成员（否则「第 k 个成员」会被同一会话同时命中，
    // 把一个会话的全部流量压到 k 号账号上，跨池叠加）。
    pool_base.hash(&mut h);
    session_key.hash(&mut h);
    Some(h.finish() as usize)
}

/// Phase 2（承 per-key AIMD #395）——轮换选 key 时跳过退避中的池成员。纯函数（无 IO，便于单测）：
/// - `present`：本请求在凭证 map 中**实际存在**的池成员（保序，`apply_credential_rotation` 已过滤）；
/// - `backed`：其中当前处于 AIMD 退避窗的成员（[`AdaptiveRateGate::backed_off_slots`] 探得，只读无副作用）；
/// - `cursor`：池轮询游标（传入 `fetch_add` 的**前值**，与旧行为同——`cursor % len`）。
///
/// 有健康成员 → 在健康子集内按游标轮询（消除「盲发请求给已知死 key」）；**全员退避** → 退回整池纯轮询
/// （无从跳，仍发出、由准入闸 [`AdaptiveRateGate::admit`] 定夺是否 429）。返回 `(选中槽, 被避开的退避槽数)`；
/// 全员退避时 `skipped=0`（没有可选的健康替代，不算「主动跳过」，与指标口径一致）。
fn select_rotation_slot<'a>(
    present: &[&'a str],
    backed: &HashSet<String>,
    cursor: usize,
) -> (&'a str, usize) {
    let healthy: Vec<&'a str> = present
        .iter()
        .copied()
        .filter(|m| !backed.contains(*m))
        .collect();
    if healthy.is_empty() {
        // 全员冷却：无健康替代 → 整池纯轮询（保底发出），不计跳过。
        (present[cursor % present.len()], 0)
    } else {
        (
            healthy[cursor % healthy.len()],
            present.len() - healthy.len(),
        )
    }
}

impl AppState {
    /// 控制台是否可落盘上游凭证（file 后端 + 配了 `FFLOCORE_TENANT_CREDENTIALS` 文件路径才可）。
    /// `false` 时凭证写入端点回 409，提示走 env/Vault 带外配置。
    pub fn credentials_writable(&self) -> bool {
        self.inner.writable_secrets.is_some()
    }

    /// 列已配的**全局共享**凭证 slot 名（**只名不值**，0 明文回显）。不可落盘后端 → 空表。
    pub async fn list_global_credentials(&self) -> Result<Vec<String>, SecretsError> {
        match &self.inner.writable_secrets {
            Some(w) => w.list_global().await,
            None => Ok(Vec::new()),
        }
    }

    /// 设置一条全局共享凭证（运营方持密、全体租户公用）+ 落盘 + 失效缓存使其立即生效。
    /// 不可落盘后端 → `Err`（端点 → 409）。**凭证红线**：`secret` 绝不入日志/响应。
    pub(crate) async fn set_global_credential(
        &self,
        slot: &str,
        secret: SecretValue,
    ) -> Result<(), SecretsError> {
        let Some(w) = &self.inner.writable_secrets else {
            return Err(SecretsError::Backend(
                "未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）".to_string(),
            ));
        };
        w.set_global(slot, secret).await?;
        self.invalidate_secrets_cache();
        Ok(())
    }

    /// 删除一条全局共享凭证 + 落盘 + 失效缓存；返回是否确有删除（端点据此 200/404）。
    pub(crate) async fn delete_global_credential(&self, slot: &str) -> Result<bool, SecretsError> {
        let Some(w) = &self.inner.writable_secrets else {
            return Err(SecretsError::Backend(
                "未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）".to_string(),
            ));
        };
        let removed = w.delete_global(slot).await?;
        if removed {
            self.invalidate_secrets_cache();
        }
        Ok(removed)
    }

    /// 列某 org **自有**上游凭证 slot 名（**只名不值**，0 明文回显；排除全局共享层）。不可落盘后端 → 空表。
    /// 与 [`list_global_credentials`](Self::list_global_credentials) 对偶——前者全局共享、本者 per-org BYOK。
    pub async fn list_org_credentials(&self, org: &str) -> Result<Vec<String>, SecretsError> {
        match &self.inner.writable_secrets {
            Some(w) => w.list_for_org(org).await,
            None => Ok(Vec::new()),
        }
    }

    /// 设置一条**某 org 专属**上游凭证（per-org BYOK 覆盖：org 自备 key 盖过平台 baked-in key）+ 落盘 +
    /// 失效缓存使其立即生效。不可落盘后端 → `Err`（端点 → 409）。保留作用域 `__global__` / 非法 slug →
    /// `Err(SecretsError::InvalidOrg)`（端点 → 400）。**凭证红线**：`secret` 绝不入日志/响应。
    pub(crate) async fn set_org_credential(
        &self,
        org: &str,
        slot: &str,
        secret: SecretValue,
    ) -> Result<(), SecretsError> {
        let Some(w) = &self.inner.writable_secrets else {
            return Err(SecretsError::Backend(
                "未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）".to_string(),
            ));
        };
        w.set_for_org(org, slot, secret).await?;
        self.invalidate_secrets_cache();
        Ok(())
    }

    /// 删除某 org **一条**专属凭证 + 落盘 + 失效缓存；返回是否确有删除（端点据此 200/404）。
    /// 不可落盘后端 → `Err`（端点 → 409）；保留作用域 / 非法 slug → `Err(InvalidOrg)`（端点 → 400）。
    pub(crate) async fn delete_org_credential(
        &self,
        org: &str,
        slot: &str,
    ) -> Result<bool, SecretsError> {
        let Some(w) = &self.inner.writable_secrets else {
            return Err(SecretsError::Backend(
                "未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）".to_string(),
            ));
        };
        let removed = w.delete_for_org(org, slot).await?;
        if removed {
            self.invalidate_secrets_cache();
        }
        Ok(removed)
    }

    /// 删除某 org 的整张上游凭证表 + 落盘（0600 保持）+ 失效缓存；返回是否确有该 org。删组织时清——既消
    /// 磁盘 at-rest 残留 key、又让同 id 重建的组织不继承旧凭证。无可落盘后端（未配 `FFLOCORE_TENANT_CREDENTIALS`）
    /// → `Ok(false)`（无凭证文件即无可删，静默不报错）。
    pub(crate) async fn remove_org_credentials(&self, org: &str) -> Result<bool, SecretsError> {
        let Some(w) = &self.inner.writable_secrets else {
            return Ok(false);
        };
        let removed = w.remove_org(org).await?;
        if removed {
            self.invalidate_secrets_cache();
        }
        Ok(removed)
    }

    /// 写全局凭证后失效凭证缓存（全局层影响所有 org → 整体失效，下次 resolve 立即读到新值）。
    fn invalidate_secrets_cache(&self) {
        if let Some(c) = &self.inner.secrets_cache {
            c.invalidate_all();
        }
    }

    /// 把后端原始 secret map 包成内核边界类型。
    /// **凭证红线**：`SecretValue::expose()` 仅在此一处调用；返回 Debug 脱敏的 `ClientSecretString`。
    fn wrap_secrets(map: HashMap<String, SecretValue>) -> HashMap<String, ClientSecretString> {
        map.into_iter()
            .map(|(slot, secret)| (slot, ClientSecretString(secret.expose().to_string().into())))
            .collect()
    }

    /// 非强制分支的轮换入口：先取该 org **自备** slot 名集（`resolve_own`，[`CachingBackend`] 已按
    /// `own/` 前缀分键缓存，热路径为 moka 命中），把与自备 slot 有交集的池整体排除——软 BYOK 不变量
    /// 「org 自备 key 盖过平台 key」（`policy.rs` `resolve_effective`）不因轮换被稀释：自备 base 绝不被
    /// 全局成员盖回，自备成员 key 也绝不被轮进平台 base 条目（独立审查 HIGH 发现，测试钉死）。
    /// `resolve_own` 失败 → 保守**整体不轮换**（轮换是优化，宁可退回旧行为不赌隔离），不影响本次请求。
    /// `route_provider` 见 [`apply_credential_rotation`](Self::apply_credential_rotation)（路由归属限定）。
    /// 返回本次被选中的成员 slot 名（供上层做账号级失败关联，见 [`resolve_credentials_tracked`]）。
    async fn rotate_for_shared_org(
        &self,
        org: &OrgId,
        map: &mut HashMap<String, ClientSecretString>,
        route_provider: Option<&str>,
        adaptive: Option<(&dyn AdaptiveRateGate, &str, &str)>,
        // P0-1/⑥ 会话粘性（见 [`session_sticky_cursor`]）；空串 = 未采到会话 → 纯轮询。
        session_key: &str,
    ) -> Vec<RotatedPool> {
        if self.inner.credential_rotation.load().is_empty() {
            return Vec::new();
        }
        let own_slots: HashSet<String> = match self.inner.secrets.resolve_own(org).await {
            Ok(own) => own.into_keys().collect(),
            Err(e) => {
                tracing::warn!(org = %org, error = %e, "resolve_own 失败，本请求跳过凭证轮换（保软 BYOK 不变量）");
                return Vec::new();
            }
        };
        self.apply_credential_rotation(map, &own_slots, route_provider, adaptive, session_key)
            .await
    }

    /// 方案 A（同 provider 多账号轮换，`FFLOCORE_CREDENTIAL_ROTATION`，multi-account-lb 研究落地）：
    /// 就地把每个池的 base slot 值覆写为池内某成员的值（进程内轮询游标），让引用 `dynamic::<base>` 的
    /// provider 条目逐请求轮转物理账号。
    ///
    /// 安全边界：① 只在成员 slot **实际存在于本次解析结果**时参与，在场成员 <2 → no-op（含池成员
    /// 配置了但凭证文件缺 slot 的运维中间态）；② `excluded` = 该 org 自备 slot 名集——与之有交集的池
    /// 整体跳过（软 BYOK 不变量，见 [`rotate_for_shared_org`](Self::rotate_for_shared_org)）；BYOK 强制
    /// 分支传空集：`resolve_own` 已保证 map 全为 org 自备 key，池内轮换=租户自己的多账号，无越层风险。
    ///
    /// 已知取舍：① 轮换会破坏上游 per-key prompt cache 的跨请求命中（key 变则缓存域变）；对当前目标
    /// provider（sensenova token 计划，cache_read=0 免费档）成本影响为零，接入有偿缓存的池需权衡。
    /// ② 轮换假设该上游在 TZ routing 链里是**单 provider 条目**（生产 sensenova 现状）——若池成员同时
    /// 以独立条目挂进同一条 failover 链，轮到成员值的请求上多个候选实持同一物理 key，账号级 failover
    /// 退化为同账号重试；启用轮换的上游应收敛为单条目链。
    ///
    /// `route_provider` = 本请求路由目标模型的**代表 provider**（`single_provider_for`，单-provider 模型
    /// 有值、混链模型为 `None`）——**据此把轮换限定到本请求真正会用到的池**（独立审查发现）：凭证 map
    /// 含全局所有 provider 的 slot，若不限定，一个打到 qwen 的请求也会轮换 sensenova 池并误记该账号用量/失败，
    /// 污染「每账号失败率」指标。`Some(p)` → 仅轮换 base 属于 p 的池（约定 base=`<p>_api_key`，见
    /// `discovery/compiler.rs`；base 不合约定 → 无法判定，保守轮换不漏）；`None`（混链 / passthrough）→
    /// 保守全轮换（链内哪个 provider 服务本就不可知，见 names.rs 精确性注）。
    ///
    /// 返回本次各池被选中的成员 slot **及其所属池的快照**（每个真正轮换的池一项；跳过/no-op 的池不计）
    /// ——供上层 [`resolve_credentials_tracked`] 把「用了哪个账号」与「请求结果」关联打账号级失败率指标，
    /// 以及 ingress 侧的上游 429 跨槽重试换 key（见 [`RotatedPool`]）。
    async fn apply_credential_rotation(
        &self,
        map: &mut HashMap<String, ClientSecretString>,
        excluded: &HashSet<String>,
        route_provider: Option<&str>,
        adaptive: Option<(&dyn AdaptiveRateGate, &str, &str)>,
        // P0-1/⑥：客户端会话 id（空串 = 未采到）——非空时轮换按会话一致（见 [`session_sticky_cursor`]）。
        session_key: &str,
    ) -> Vec<RotatedPool> {
        use std::sync::atomic::Ordering;
        let mut chosen_slots = Vec::new();
        // `load_full()` 而非 `load()`：本 fn 跨 await（探退避态），持 arc-swap `Guard` 会让 future !Send。
        // 取快照 Arc 也顺带让「本次请求内池集恒定」——热切发生在中途也不会半新半旧。
        let pools = self.inner.credential_rotation.load_full();
        for pool in pools.iter() {
            if !pool_serves_route(&pool.base, route_provider) {
                continue; // 本请求不路由到该池的 provider → 不轮换、不打点（避免跨 provider 误记）。
            }
            if excluded.contains(&pool.base) || pool.members.iter().any(|m| excluded.contains(m)) {
                tracing::debug!(base = %pool.base, "池与 org 自备 slot 有交集，跳过轮换（软 BYOK 不变量）");
                continue;
            }
            let present: Vec<&str> = pool
                .members
                .iter()
                .map(String::as_str)
                .filter(|m| map.contains_key(*m))
                .collect();
            if present.len() < 2 {
                continue;
            }
            // Phase 2（承 per-key AIMD #395）：探本池成员当前退避态，选 key 时跳过冷却中的死 key。探针 (scope,
            // model) 须 = 本请求 admit/on_upstream_throttle 同键（轮换 ⟹ req.credentials 非空 ⟹ ingress
            // `adaptive_feedback_ctx` 取 scope=org_id；model=ir.model_hint，见调用方）——键一致才找得到该 429 打的
            // 退避戳。未配自适应闸 / 探测失败（fail-open 空集）→ backed 空 → select 退回纯轮询，逐字兼容旧行为。
            let backed = match adaptive {
                Some((gate, scope, model)) => gate.backed_off_slots(scope, model, &present).await,
                None => HashSet::new(),
            };
            // P0-1/⑥ 会话粘性：本请求带会话 id → 用**会话一致的游标**（同会话钉同一成员，不砸 per-key
            // 缓存）；无会话 id → 退回原来的 `fetch_add` 纯轮询（旧行为逐字保留）。见 [`session_sticky_cursor`]。
            let cursor = session_sticky_cursor(&pool.base, session_key)
                .unwrap_or_else(|| pool.cursor.fetch_add(1, Ordering::Relaxed));
            let (chosen, skipped) = select_rotation_slot(&present, &backed, cursor);
            if skipped > 0 {
                // 为每个被避开的退避成员打点（账号级可观测，同 CREDENTIAL_ROTATION_TOTAL 的有界 L_SLOT 口径）。
                for m in present.iter().filter(|m| backed.contains(**m)) {
                    metrics::counter!(
                        fflocore_observability::names::CREDENTIAL_ROTATION_SKIPPED_TOTAL,
                        fflocore_observability::names::L_SLOT => m.to_string()
                    )
                    .increment(1);
                }
            }
            let base_secret = map.get(&pool.base).cloned(); // 须在 insert 覆写**之前**取
            let value = map[chosen].clone();
            // label=成员 slot 名：运营 env 显式配置的有界闭集（见 names.rs 注），账号级分配唯一可观测点。
            metrics::counter!(
                fflocore_observability::names::CREDENTIAL_ROTATION_TOTAL,
                fflocore_observability::names::L_SLOT => chosen.to_string()
            )
            .increment(1);
            tracing::debug!(base = %pool.base, chosen = %chosen, "凭证轮换：base slot 覆写为池成员值");
            map.insert(pool.base.clone(), value);
            chosen_slots.push(RotatedPool {
                chosen: chosen.to_string(),
                base: pool.base.clone(),
                members: pool.members.clone(),
                base_secret,
            });
        }
        chosen_slots
    }

    /// 凭证轮换池成员映射：`成员 slot → 池 base`（含 base 自身，base 亦为成员）。供控制台标注「轮换成员」
    /// 与**禁删护栏**：轮换成员多不被任何模型的 `dynamic::<slot>` 直接引用（运行时才由轮换覆写基槽），故
    /// 模型引用计数为 0、会被误判成「孤儿凭证」而放行删除——删掉一把活轮换 key 静默打破整池。无轮换 → 空 map。
    pub(crate) fn credential_rotation_membership(&self) -> HashMap<String, String> {
        let mut m = HashMap::new();
        for pool in self.inner.credential_rotation.load().iter() {
            m.insert(pool.base.clone(), pool.base.clone());
            for member in &pool.members {
                m.insert(member.clone(), pool.base.clone());
            }
        }
        m
    }

    /// 当前活轮换池快照：`(base, 成员有序表)`，**按 base 排序**（控制台编辑器渲染用；HashMap 迭代序随机，
    /// 不排序会让列表每次刷新乱跳）。成员保序保重复——顺序即轮询序，重复 = 粗粒度加权。
    pub(crate) fn credential_rotation_pools(&self) -> Vec<(String, Vec<String>)> {
        let mut pools: Vec<(String, Vec<String>)> = self
            .inner
            .credential_rotation
            .load()
            .iter()
            .map(|p| (p.base.clone(), p.members.clone()))
            .collect();
        pools.sort_by(|a, b| a.0.cmp(&b.0));
        pools
    }

    /// 热切轮换池（`PUT /admin/credentials/rotation` 落盘成功后调用）：按新配置重建池集并原子 `store`，
    /// 同 base 的旧游标被继承（见 [`RotationPool::rebuild_pools`]）。对**新请求**即时生效，无需重启；
    /// 已在途的请求持旧快照（`load_full`），不半新半旧。
    pub(crate) fn swap_credential_rotation(&self, cfg: &HashMap<String, Vec<String>>) {
        let old = self.inner.credential_rotation.load();
        let rebuilt = RotationPool::rebuild_pools(&old, cfg);
        self.inner.credential_rotation.store(Arc::new(rebuilt));
    }

    /// 据 `OrgId` 异步解析本租户上游凭证并包成内核边界类型（P2b.4）。
    ///
    /// 三态严格分立（pilot 前复审 F0，codex 捞）——secrets 后端**已经**区分好「无凭证」与「真故障」
    /// （Vault 404 → `Ok(空)`；仅 503/超时/鉴权失败 → `Err`），故此处不得再把两者合流：
    /// - `Ok(非空)` → 注入该租户凭证；
    /// - `Ok(空)`（该 org 无凭证，合法）→ 空 map + `warn` + fallback counter：TZ 回退 provider 静态 `env::`
    ///   共享 key（D7 供给缺口可观测，行为不变）；
    /// - `Err`（后端**真故障**）→ **fail-closed**：返回 [`CredentialError::Backend`]，调用方据此 503，
    ///   **绝不静默回落共享 key**（否则 Vault 抖动期 BYOK 租户流量被悄悄送进平台共享账户——数据驻留/账户隔离隐患）。
    ///
    /// BYOK 强制（`FFLOCORE_BYOK_ENFORCE`，[`Inner::byok_enforce`]）走**单独分支**：用
    /// [`resolve_own`](fflocore_secrets::SecretBackend::resolve_own)（**排除** `[__global__]` 全局共享层），
    /// 据此判「有无**自备**凭证」——org 无自备凭证 → [`CredentialError::ByokRequired`]（403，数据驻留口径，
    /// 不回落共享 key）。**必须用 `resolve_own` 而非 `resolve_all`**：否则全局共享层会让"无自备凭证"的 org
    /// 解析成非空、命中注入分支而绕过 403（codex P1）；且强制下只注入自有凭证、不叠加全局层（严格驻留）。
    /// 仅名保留的**map-only 便捷 wrapper**：等价 `resolve_credentials_tracked(org, None, "").map(|(m,_)|m)`。
    /// 生产热路径（`build_kernel_request`）已改调 `_tracked`（要拿轮换 slot 做账号级失败关联），故本 wrapper
    /// 目前仅测试装配调用；`allow(dead_code)` 保留它作稳定的 map-only 语义入口（避免测试遍地 `.map(|(m,_)|m)`）。
    #[allow(dead_code)]
    pub(crate) async fn resolve_credentials(
        &self,
        org: &OrgId,
    ) -> Result<HashMap<String, ClientSecretString>, CredentialError> {
        self.resolve_credentials_tracked(org, None, "", "")
            .await
            .map(|(m, _)| m)
    }

    /// 同 [`resolve_credentials`](Self::resolve_credentials)，额外返回本请求**被选中的轮换成员 slot 名**
    /// （无轮换池 / 未触发 → 空 `Vec`）。生产由内联推理热路径（`build_kernel_request`）调用做账号级失败关联，
    /// 并传入 `route_provider`（路由目标的代表 provider，限定轮换归属，见 [`apply_credential_rotation`]）；
    /// genmedia 走独立的 [`resolve_genmedia_credential`](Self::resolve_genmedia_credential)，不经本方法。
    /// 逻辑单一真源在此，[`resolve_credentials`] wrapper 只丢弃 slot（`route_provider=None`, `model=""`）。
    /// `model` = 本请求 effective 基名（`ir.model_hint`）：仅供 Phase 2 轮换选 key 时按 (scope=org_id, model)
    /// 探成员退避态用（与 ingress `adaptive_feedback_ctx` 的 admit 同键）；无轮换池 / 未配自适应闸 → 不参与。
    pub(crate) async fn resolve_credentials_tracked(
        &self,
        org: &OrgId,
        route_provider: Option<&str>,
        model: &str,
        // P0-1/⑥ 会话粘性：客户端会话 id（空串 = 未采到 → 轮换退回纯轮询，旧行为）。
        session_key: &str,
    ) -> Result<(HashMap<String, ClientSecretString>, Vec<RotatedPool>), CredentialError> {
        // Phase 2（承 per-key AIMD #395）：自适应闸 + (scope=org_id, model) → 轮换选 key 跳过退避中的池成员。
        // scope 恒 org_id：一旦轮换就覆写 base slot 使 req.credentials 非空，ingress `adaptive_feedback_ctx`
        // 据「creds 非空」取 org_id（本请求 admit/on_upstream_throttle 亦用此 scope，键一致才找得到退避戳）。
        // 未配自适应闸 → None → apply/rotate 内 select 逐字退回纯轮询（旧行为）。`adaptive_gate` 须绑局部，
        // 令 `as_deref` 借用活到函数尾。
        let adaptive_gate = self.adaptive_rate_limiter();
        let adaptive = adaptive_gate.as_deref().map(|g| (g, org.0.as_str(), model));
        // BYOK 强制分支：只认 org 自有凭证（排除全局共享层 + env 回落）。
        // v2：fleet 级 `byok_enforce` 受 per-org 覆盖（enforce/exempt）调制——读有效态而非裸 fleet 开关。
        if self.effective_byok_enforce(org) {
            return match self.inner.secrets.resolve_own(org).await {
                Ok(map) if !map.is_empty() => {
                    let mut wrapped = Self::wrap_secrets(map);
                    // 强制模式 map 全为 org 自备 key：池内轮换=租户自己的多账号，无越层风险 → 空排除集。
                    let rotated = self
                        .apply_credential_rotation(
                            &mut wrapped,
                            &HashSet::new(),
                            route_provider,
                            adaptive,
                            session_key,
                        )
                        .await;
                    Ok((wrapped, rotated))
                }
                Ok(_) => {
                    tracing::warn!(org = %org, "BYOK 强制：租户无自备上游凭证 → 拒绝（不回落共享/全局 key）");
                    metrics::counter!(
                        fflocore_observability::names::CREDENTIAL_BYOK_REJECTED_TOTAL
                    )
                    .increment(1);
                    Err(CredentialError::ByokRequired)
                }
                Err(e) => {
                    tracing::warn!(org = %org, error = %e, "secrets 后端故障，请求 fail-closed（不回落共享 key）");
                    metrics::counter!(
                        fflocore_observability::names::CREDENTIAL_BACKEND_FAILURES_TOTAL
                    )
                    .increment(1);
                    Err(CredentialError::Backend(e))
                }
            };
        }
        // 非强制（现状）：resolve_all（全局 ⊕ 租户），空 → env fallback。
        match self.inner.secrets.resolve_all(org).await {
            Ok(map) if !map.is_empty() => {
                let mut wrapped = Self::wrap_secrets(map);
                let rotated = self
                    .rotate_for_shared_org(org, &mut wrapped, route_provider, adaptive, session_key)
                    .await;
                Ok((wrapped, rotated))
            }
            Ok(_) => {
                tracing::warn!(org = %org, "租户无自有凭证，回落共享 env fallback key（供给缺口，可观测）");
                // P3a.1：回落 counter（兑现 P2b.4「metric 顺延，待 Prometheus 设施」留账）。
                metrics::counter!(fflocore_observability::names::CREDENTIAL_FALLBACK_TOTAL)
                    .increment(1);
                Ok((HashMap::new(), Vec::new()))
            }
            Err(e) => {
                // F0：后端真故障**不再**静默回落共享 key（区别上面 `Ok(空)` 的合法无凭证）。
                tracing::warn!(org = %org, error = %e, "secrets 后端故障，请求 fail-closed（不回落共享 key）");
                metrics::counter!(fflocore_observability::names::CREDENTIAL_BACKEND_FAILURES_TOTAL)
                    .increment(1);
                Err(CredentialError::Backend(e))
            }
        }
    }

    /// 生成子系统（genmedia）·**图像 provider 解析**（ADR 0017 D5 延伸：BYOK-only 也能用）。
    ///
    /// 平台已配 gemini key → `build_genmedia_state` 已 baked-in 平台 provider，直接复用（BYOK 仍按
    /// per-call 覆盖 baked-in key）。平台**未配** key（无 baked-in provider）但本 org **自备 BYOK** gemini key
    /// → 按 BYOK key + effective base_url **即席构造**一把 provider（客户自带 key、平台可无 key——BYOK 的产品
    /// 语义本就该如此）。两者皆无 → `None`（端点 503）。即席 provider 仅图像同步路径用（无需 job 存储），
    /// 开销=一个 reqwest client，genmedia 低频且单次昂贵，可接受。
    pub fn genmedia_image_provider_for(
        &self,
        gm: &GenMediaState,
        byok: Option<&SecretValue>,
    ) -> Option<Arc<dyn ImageGenerationProvider>> {
        if let Some(p) = gm.image_provider.as_ref() {
            return Some(p.clone());
        }
        // 平台无 baked-in provider：仅当本 org 自备 BYOK 才即席构造（绝不凭空起一把无 key 的）。
        let byok = byok?;
        let base = self
            .genmedia_effective_view()
            .gemini_base
            .unwrap_or_else(|| GENMEDIA_DEFAULT_GEMINI_BASE.to_string());
        match fflocore_genmedia::GeminiImageProvider::new(&base, byok.expose()) {
            Ok(p) => Some(Arc::new(p) as Arc<dyn ImageGenerationProvider>),
            Err(e) => {
                tracing::warn!(error = %e, "按 BYOK 即席构造 Gemini 图像 provider 失败");
                None
            }
        }
    }

    /// 同 [`Self::genmedia_image_provider_for`]，SenseNova 图像 family（第二家）版本。
    pub fn genmedia_sensenova_image_provider_for(
        &self,
        gm: &GenMediaState,
        byok: Option<&SecretValue>,
    ) -> Option<Arc<dyn ImageGenerationProvider>> {
        if let Some(p) = gm.sensenova_image_provider.as_ref() {
            return Some(p.clone());
        }
        // 平台无 baked-in provider：仅当本 org 自备 BYOK 才即席构造（绝不凭空起一把无 key 的）。
        let byok = byok?;
        let base = self
            .genmedia_effective_view()
            .sensenova_base
            .unwrap_or_else(|| GENMEDIA_DEFAULT_SENSENOVA_BASE.to_string());
        match fflocore_genmedia::SenseNovaImageProvider::new(&base, byok.expose()) {
            Ok(p) => Some(Arc::new(p) as Arc<dyn ImageGenerationProvider>),
            Err(e) => {
                tracing::warn!(error = %e, "按 BYOK 即席构造 SenseNova 图像 provider 失败");
                None
            }
        }
    }

    /// 生成子系统（genmedia）·**per-org BYOK 上游凭证**解析（ADR 0017 D5「上游凭证解析复用 BYOK」）。
    ///
    /// 与 chat 的 [`resolve_credentials`](Self::resolve_credentials) 不同——chat 返**整张 slot map** 注入内核，
    /// 由 TZ provider 按 `api_key_location` 自行取键；genmedia provider 旁路内核、凭证 baked-in 平台 key，故此处
    /// 按**单个 slot**（如 `genmedia_gemini_api_key`）解析该 org 是否自备该家上游凭证：
    /// - `Ok(Some)` → org 自备 → 调用方以此覆盖 provider 的 baked-in 平台 key（per-call 注入）；
    /// - `Ok(None)`（非强制 + 无自备）→ 回落**平台级 env key**（`FFLOCORE_GENMEDIA_*`，已 baked 进 provider）；
    /// - `Err(ByokRequired)`（强制 + 无自备）→ 403：**绝不回落平台共享 key**（数据驻留口径，同 chat 强制分支）；
    /// - `Err(Backend)`（后端真故障）→ **fail-closed** 503。
    ///
    /// **只认 [`resolve_own`](fflocore_secrets::SecretBackend::resolve_own)**（排除 `[__global__]` 全局共享层）：
    /// genmedia 的「共享层」=平台 env key（baked 进 provider），不叠加 tenant-creds 全局层——否则两套共享层混淆。
    /// 强制下租户无自备该 slot 即拒，与 chat「靠全局层撑起的非空不算自备」同纪律（codex P1 教训）。
    pub(crate) async fn resolve_genmedia_credential(
        &self,
        org: &OrgId,
        slot: &str,
    ) -> Result<Option<SecretValue>, CredentialError> {
        match self.inner.secrets.resolve_own(org).await {
            Ok(mut map) => {
                if let Some(key) = map.remove(slot) {
                    return Ok(Some(key)); // org 自备 genmedia 凭证 → per-call 覆盖平台 key
                }
                // 无自备该家 genmedia 凭证。
                if self.effective_byok_enforce(org) {
                    // 强制：不回落平台共享 key（数据驻留口径）→ 403。
                    tracing::warn!(org = %org, slot = %slot, "BYOK 强制：租户无自备 genmedia 凭证 → 拒绝（不回落平台 key）");
                    metrics::counter!(
                        fflocore_observability::names::CREDENTIAL_BYOK_REJECTED_TOTAL
                    )
                    .increment(1);
                    Err(CredentialError::ByokRequired)
                } else {
                    // 非强制：回落平台级 env key（baked 进 provider）。供给缺口可观测。
                    metrics::counter!(fflocore_observability::names::CREDENTIAL_FALLBACK_TOTAL)
                        .increment(1);
                    Ok(None)
                }
            }
            Err(e) => {
                // 后端真故障 → fail-closed（不静默回落平台 key）。
                tracing::warn!(org = %org, error = %e, "secrets 后端故障，genmedia 凭证解析 fail-closed");
                metrics::counter!(fflocore_observability::names::CREDENTIAL_BACKEND_FAILURES_TOTAL)
                    .increment(1);
                Err(CredentialError::Backend(e))
            }
        }
    }
}

#[cfg(test)]
mod phase2_rotation_tests {
    use super::*;

    /// 会话粘性的**判据函数**（P0-1/⑥）：同会话同池 → 同游标；不同会话/不同池 → 散开；无会话 → `None`。
    ///
    /// 最后一条是**兼容性**的关键：没有会话 id 时返回 `None`，调用方退回 `fetch_add` 纯轮询 ——
    /// 「没采到会话」的请求行为**逐字不变**。
    #[test]
    fn session_sticky_cursor_is_stable_per_session_and_pool() {
        // 无会话 id → 不粘（调用方退回旧轮询）。
        assert_eq!(session_sticky_cursor("sensenova_api_key", ""), None);

        // 同会话同池 → 稳定（这就是「粘」的定义）。
        let a1 = session_sticky_cursor("sensenova_api_key", "sess-A");
        let a2 = session_sticky_cursor("sensenova_api_key", "sess-A");
        assert_eq!(a1, a2, "同一会话同一池必须给出同一游标");

        // 同会话**不同池** → 不应被钉到同一个序号（否则一个会话的全部流量会同时压到各池的
        // 第 k 号账号上，跨池叠加）。
        let other_pool = session_sticky_cursor("nvidia_api_key", "sess-A");
        assert_ne!(a1, other_pool, "池名应参与散列");

        // 不同会话 → 整体上要散开（允许碰撞，但不许全都一样 —— 那是「粘性写成了负载集中」）。
        let cursors: std::collections::HashSet<usize> = (0..64)
            .map(|i| session_sticky_cursor("sensenova_api_key", &format!("sess-{i}")).unwrap())
            .collect();
        assert!(
            cursors.len() >= 8,
            "64 个会话只散出 {} 个不同游标 —— 散列把负载挤在一起了",
            cursors.len()
        );
    }

    /// Phase 2 纯逻辑（承 per-key AIMD #395）：`select_rotation_slot` 在**健康成员**里轮询、避开退避中的死 key；
    /// 全员退避时退回整池纯轮询（仍发出、不计跳过）；无退避时与旧 `cursor % len` 逐字一致。这是「消除盲发请求
    /// 给已知死 key」的核心判定（Redis 探针 `backed_off_slots` 触库测另证）。
    #[test]
    fn select_rotation_slot_skips_backed_off_keys() {
        let present = ["keyA", "keyB", "keyC"];

        // 无退避 → 纯轮询，与旧行为逐字一致（cursor % len）。
        let none = HashSet::new();
        assert_eq!(select_rotation_slot(&present, &none, 0), ("keyA", 0));
        assert_eq!(select_rotation_slot(&present, &none, 1), ("keyB", 0));
        assert_eq!(select_rotation_slot(&present, &none, 4), ("keyB", 0)); // 4 % 3 = 1

        // keyA 退避 → 绝不选中 keyA；在健康子集 [keyB,keyC] 内轮询；skipped=1。
        let a_cold: HashSet<String> = ["keyA".to_string()].into_iter().collect();
        for cursor in 0..6 {
            let (chosen, skipped) = select_rotation_slot(&present, &a_cold, cursor);
            assert_ne!(chosen, "keyA", "退避中的 keyA 不应被选 (cursor={cursor})");
            assert_eq!(skipped, 1);
        }
        assert_eq!(select_rotation_slot(&present, &a_cold, 0).0, "keyB");
        assert_eq!(select_rotation_slot(&present, &a_cold, 1).0, "keyC");
        assert_eq!(select_rotation_slot(&present, &a_cold, 2).0, "keyB"); // 健康集内继续轮

        // 全员退避 → 无健康替代 → 退回整池纯轮询（保底发出），skipped=0（不算主动跳过，与指标口径一致）。
        let all_cold: HashSet<String> = present.iter().map(|s| s.to_string()).collect();
        assert_eq!(select_rotation_slot(&present, &all_cold, 0), ("keyA", 0));
        assert_eq!(select_rotation_slot(&present, &all_cold, 1), ("keyB", 0));
    }

    /// 协议原生变体 provider（`<base>-anthropic`，compile_native_variants 命名约定）与基名 provider
    /// 物理同池——`pool_serves_route` 须剥后缀匹配，否则原生路由绕过轮换钉死 base slot。
    #[test]
    fn pool_serves_route_strips_native_variant_suffix() {
        // 基名与变体名都命中本池。
        assert!(pool_serves_route("sensenova_api_key", Some("sensenova")));
        assert!(pool_serves_route(
            "sensenova_api_key",
            Some("sensenova-anthropic")
        ));
        // 异池仍不相关（带不带后缀都一样）。
        assert!(!pool_serves_route("sensenova_api_key", Some("nvidia")));
        assert!(!pool_serves_route(
            "sensenova_api_key",
            Some("nvidia-anthropic")
        ));
        // 名字本体恰以 -anthropic 结尾的独立 provider：剥后缀后不等于池基名 → 不误吸。
        assert!(!pool_serves_route(
            "mimo_api_key",
            Some("sensenova-anthropic")
        ));
        // 同前缀碰撞（codex 审出）：`foo-anthropic` 自带同名池须精确命中自己的池（先精确后剥），
        // 而 `foo` 基名请求不得被吸进 `foo-anthropic_api_key` 池。
        assert!(pool_serves_route(
            "foo-anthropic_api_key",
            Some("foo-anthropic")
        ));
        assert!(!pool_serves_route("foo-anthropic_api_key", Some("foo")));
        // 混链（None）保守全相关，行为不变。
        assert!(pool_serves_route("sensenova_api_key", None));
    }
}

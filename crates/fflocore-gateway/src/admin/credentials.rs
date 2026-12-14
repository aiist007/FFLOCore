//! `admin::credentials` —— 从 admin.rs 按域拆出（纯移动，无逻辑变更）。
use sha2::{Digest, Sha256};

use super::*;

// ───────────────────────── 供应商 API KEY（全局共享上游凭证，网关持密）─────────────────────────
//
// `GET /admin/credentials`（列已配 slot 名，0 明文）· `PUT /admin/credentials`（设一条全局共享 key）·
// `DELETE /admin/credentials/{slot}`（删一条）。**operator** 门（运维维护上游供应商信息，与添加模型/删除/
// 路由同档）+ 落审计（只记 slot 名）。落盘走 file 后端（写 FFLOCORE_TENANT_CREDENTIALS 的 `[__global__]`
// 表 + 失效缓存即时生效）；未配可写后端 → 409（提示改用 env / Vault 带外）。
// **凭证红线**：secret 绝不入日志 / 审计 / 响应。

/// `PUT /admin/credentials` 入参。`secret` = 上游厂商真 key（如 DeepSeek sk-…）。
#[derive(Deserialize)]
pub struct SetCredentialRequest {
    /// 凭证槽名，须与 provider 配置 `api_key_location = "dynamic::<slot>"` 一致（如 `deepseek_api_key`）。
    pub slot: String,
    /// 上游真 key 明文。**只入栈不回显**——服务端落盘后仅存、永不下发。
    pub secret: String,
}

/// **手写脱敏 Debug**（审计 F-197）：本结构**刻意不派生** `Debug` —— 派生实现会把 `secret`（上游厂商
/// 真 key）原样打进任何一句 `{:?}`（handler 的 `tracing` 字段、测试断言消息、panic 展开都够得着）。
/// 这里只透出 `slot`，`secret` 恒为 `***`（与 [`fflocore_config::SecretValue`] 同一约定）。
impl std::fmt::Debug for SetCredentialRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetCredentialRequest")
            .field("slot", &self.slot)
            .field("secret", &"***")
            .finish()
    }
}

/// `PUT /admin/credentials` 出参（**不含** secret）。
#[derive(Debug, Serialize)]
pub struct SetCredentialResponse {
    pub slot: String,
    pub note: String,
}

/// `GET /admin/credentials` 出参：已配全局 slot 名（**只名不值**）+ 是否可落盘。
#[derive(Debug, Serialize)]
pub struct CredentialsListResponse {
    /// 后端是否可落盘（file + 配了 `FFLOCORE_TENANT_CREDENTIALS`）；false 时 slots 恒空。
    pub writable: bool,
    /// 已配全局凭证 slot 名（排序，无值）。
    pub slots: Vec<String>,
    /// 凭证轮换池成员映射：`成员 slot → 池 base`。控制台据此把轮换成员标为「轮换成员 → base」而非
    /// 「未被引用」（它们不被模型 config 直接引用、但运行时在轮换在用），并禁用其删除按钮。无轮换 → 空。
    #[serde(default)]
    pub rotation: std::collections::HashMap<String, String>,
    /// 活轮换池（`base` 排序、成员保序）——控制台轮换池编辑器的渲染源。
    /// 与 [`Self::rotation`] 同一份数据的两种投影：那是扁平索引（禁删护栏用），这是有序结构（编辑用）。
    #[serde(default)]
    pub rotation_pools: Vec<RotationPoolView>,
    /// 轮换池能否**从控制台改**（= 配了 `FFLOCORE_CREDENTIAL_ROTATION_FILE`）。
    /// false = 池来自只读 inline env（或没配），编辑器置灰并提示改 env 重启。
    #[serde(default)]
    pub rotation_writable: bool,
    /// 当前池集的**乐观并发令牌**（16 hex）。控制台保存时原样回带作 `expected_version`，
    /// 与服务端此刻的不符即 409——防两个编辑者的全量替换互相静默覆盖。
    #[serde(default)]
    pub rotation_version: String,
    pub note: String,
}

/// 一个凭证轮换池（负载均衡池）：base 槽 + 逐请求轮询的成员槽有序表。
/// 同时用作 `GET` 出参与 `PUT /admin/credentials/rotation` 入参（同构，免两套类型漂移）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RotationPoolView {
    /// 基槽名 = 模型 provider 条目 `dynamic::<base>` 引用的那个槽；运行时其值被覆写为某成员的值。
    pub base: String,
    /// 成员槽有序表（≥2）；顺序即轮询序，重复出现 = 粗粒度加权。含 base 自身 base 那把 key 才参与轮转。
    pub members: Vec<String>,
}

/// `PUT /admin/credentials/rotation` 入参：**全量替换**池集（不是增量 patch）。
/// 全量语义让「删掉最后一个池」有确定表达（`pools: []`），也避免增量 API 在并发编辑下拼出半截状态。
///
/// `pools` **无 `serde(default)`、且 `deny_unknown_fields`**（codex 复核 P1）：全量替换语义下，漏传字段
/// 或把键拼错（`poolz`）若被默认成空表，就等于「一个手滑静默清空全部池、负载均衡无声消失」——正是本 PR
/// 要根治的那类退化。清空必须显式写 `{"pools":[]}`，缺字段 / 未知字段一律 422 打回。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetRotationRequest {
    pub pools: Vec<RotationPoolView>,
    /// 可选乐观并发令牌：调用方**编辑时看到的**那份池集的指纹（取自 `GET /admin/credentials` 的
    /// `rotation_version`）。带上则服务端在配置锁内重算，与当前不符 → 409，逼调用方按新状态重编辑
    /// （codex 复核 P2：全量替换 + 只靠进程锁，第二个陈旧请求会静默抹掉第一个人刚存的池）。
    /// 不带 = 「无条件覆盖此刻的池集」（脚本 / MCP 语义，同 `DELETE /admin/credentials/{slot}` 的
    /// `expected_version` 取舍）。
    #[serde(default)]
    pub expected_version: Option<String>,
}

/// `DELETE /admin/credentials/{slot}` 出参。
#[derive(Debug, Serialize)]
pub struct DeleteCredentialResponse {
    pub slot: String,
    /// 级联时**摘掉这条路后仍存活**的模型（还有别的 provider 可路由）。
    #[serde(default)]
    pub updated_models: Vec<String>,
    /// 级联时**被整个删除**的模型（摘掉这条路后已无 provider 可路由）。
    #[serde(default)]
    pub removed_models: Vec<String>,
    pub note: String,
}

/// `DELETE /admin/credentials/{slot}` 查询参数。
#[derive(Debug, Default, Deserialize)]
pub struct DeleteCredentialQuery {
    /// 级联删：先把**引用该槽的全部已接入模型**批量删掉（一次写 + 一次热重载），再删凭证。
    /// 缺省 `false` = 保守语义（仍被引用则 409 禁删），供脚本 / MCP 等非交互调用方防手滑连带删模型。
    #[serde(default)]
    pub cascade: bool,
    /// 可选：调用方**已向用户确认过**的那份引用集的**指纹**（16 hex，取自上一次 `credential_in_use`
    /// 409 的 `error.details.reference_version`）。带上则服务端在配置锁内重算引用集指纹，与之不符 →
    /// 再回一次 409 让人按新集合重新确认——绑死「确认框里展示的那批」与「真正被删的那批」，防两次
    /// 请求之间别人动了引用该槽的模型而被顺带无声删掉。不带 = 「删此刻引用它的任何模型」（脚本/MCP 语义）。
    ///
    /// 用**定长指纹**而非回带整份别名清单：别名是任意 TOML 表键（可含逗号/空格，拼接编码会改形），
    /// 且一把 key 可被大量模型引用，整份清单进 query 有超 ingress 请求行长度之虞（codex 三/四审 P2）。
    #[serde(default)]
    pub expected_version: Option<String>,
}

/// **后果**指纹（16 hex）：哈希「哪些模型只是少一条路、哪些会被整个删」，而非只哈希「谁引用了这个槽」。
/// 与 `overlay_version` 同法（sha256 前 8 字节），供乐观并发比对。
///
/// 为什么绑后果而不是绑引用集：级联的后果取决于每个模型**还剩几条路**——两次请求之间若有人删掉某模型
/// 的另一条 provider，引用集一字未变、旧指纹照样匹配，但那个模型会从「存活」变成「被整个删」，与确认框
/// 里告诉用户的相反（codex 复核 P1）。把两份名单一起喂进哈希，这种变化就必然改指纹、被确认闸挡下。
///
/// 喂的是 **JSON 序列化后的结构**（带引号与转义）而非拼接串：模型别名是任意 TOML 表键，
/// `[models."a\nb"]` 这种带转义换行的键合法，按分隔符拼接会让 `["a\nb"]` 与 `["a","b"]` 撞同一串。
pub(crate) fn outcome_version(outcome: &RemoveProviderOutcome) -> String {
    // 序列化不会失败；真失败也只会让指纹恒变（比对更严），不影响安全性。
    let framed = serde_json::to_string(&json!({
        "updated": outcome.updated_models,
        "removed": outcome.removed_models,
    }))
    .unwrap_or_default();
    let digest = Sha256::digest(framed.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// 校验 slot 名：非空 + 仅 `[a-z0-9_]`（与 `dynamic::<slot>` 约定一致，挡 TOML key 注入 / 怪字符）。
pub(crate) fn validate_slot(slot: &str) -> Result<(), AdminError> {
    if slot.is_empty() {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "slot 不能为空".to_string(),
        ));
    }
    if !slot
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            "slot 仅允许小写字母 / 数字 / 下划线（须与 provider 的 dynamic::<slot> 一致，如 deepseek_api_key）"
                .to_string(),
        ));
    }
    Ok(())
}

/// Owner 防纵深：slot 白名单——只允许凭证类 slot（`*_api_key` / `*_api_base`）。
/// 防止租户 Owner 注入任意 key-value 进凭证 map（如内部服务 URL、配置污染）。
/// 平台凭证（Operator / Superadmin）不受此约束，由 [`set_org_credential`] 按角色判断是否调用。
fn validate_slot_for_owner(slot: &str) -> Result<(), AdminError> {
    if slot.ends_with("_api_key") || slot.ends_with("_api_base") {
        Ok(())
    } else {
        Err(AdminError::with_status(
            StatusCode::BAD_REQUEST,
            format!(
                "slot `{slot}` 不在 Owner 可用白名单内（仅允许 `*_api_key` / `*_api_base`；平台运维可配任意 slot）"
            ),
        ))
    }
}

/// `GET /admin/credentials`：列全局共享凭证 slot 名（operator；**只名不值**，0 明文回显）。
pub async fn list_credentials(
    State(state): State<AppState>,
) -> Result<Json<CredentialsListResponse>, AdminError> {
    Ok(Json(live_credentials_response(&state).await?))
}

/// 凭证页的活状态（槽名 + 轮换池两投影 + 两个可写性开关）。`GET` 与轮换池 `PUT` 共用一份构造，
/// 保证「改完立刻看到的」与「重新拉一次看到的」逐字一致（无漂移）。
async fn live_credentials_response(
    state: &AppState,
) -> Result<CredentialsListResponse, AdminError> {
    let writable = state.credentials_writable();
    let slots = state.list_global_credentials().await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("凭证列举失败：{e}"))
    })?;
    let note = if writable {
        "全局共享凭证：网关持一把上游 key、全体租户公用，用量按 vkey 归因。配置文件零明文（密钥仅落 secret 后端）。".to_string()
    } else {
        "当前未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）；列表恒空。请用 env / Vault 带外配置上游凭证。".to_string()
    };
    Ok(CredentialsListResponse {
        writable,
        slots,
        rotation: state.credential_rotation_membership(),
        rotation_pools: state
            .credential_rotation_pools()
            .into_iter()
            .map(|(base, members)| RotationPoolView { base, members })
            .collect(),
        rotation_writable: rotation_file_path().is_some(),
        rotation_version: rotation_version(&state.credential_rotation_pools()),
        note,
    })
}

/// 池集指纹（16 hex，同 [`outcome_version`] 的 sha256 前 8 字节法），供乐观并发比对。
/// 喂 **JSON 序列化后的结构**而非拼接串：成员表长度与顺序都参与语义（顺序 = 轮询序），
/// 按分隔符拼接会让 `[["a"],["b"]]` 与 `[["a","b"]]` 撞同一串。`credential_rotation_pools()`
/// 已按 base 排序，故同一份池集恒得同一指纹（与 HashMap 迭代序无关）。
pub(crate) fn rotation_version(pools: &[(String, Vec<String>)]) -> String {
    let framed = serde_json::to_string(pools).unwrap_or_default();
    let digest = Sha256::digest(framed.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

// ───────────────────────── 凭证轮换池（同 provider 多账号负载均衡，方案 A）─────────────────────────
//
// `PUT /admin/credentials/rotation`（全量替换池集）。与 TZ routing 链是**两套机制**：链是顺序 failover
// （链首吃全部流量、其余只在报错后接力），池才是逐请求 round-robin 的负载均衡（换的是 base 槽的**值**，
// 候选条目一个不变）。故同厂多账号应收敛成「链上一个 provider 条目 + 池里 N 把 key」——把 N 把 key 各挂
// 一个 provider 条目进同一条链，既不均摊、又让账号级 failover 退化成同一把 key 重试（见 `state/credentials.rs`
// `apply_credential_rotation` 的已知取舍注）。
//
// 落盘走 `FFLOCORE_CREDENTIAL_ROTATION_FILE`（toml_edit 保留注释）+ 运行时 `swap_credential_rotation`
// 热切，无需重启；未配该 env → 409（池来自只读 inline env）。operator 门 + 落审计 `credential.rotation_change`。

/// 轮换池文件路径（`FFLOCORE_CREDENTIAL_ROTATION_FILE`，空串视为未配）。
pub(crate) fn rotation_file_path() -> Option<std::path::PathBuf> {
    std::env::var("FFLOCORE_CREDENTIAL_ROTATION_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
}

/// 校验待落盘的池集，返回 `base → 成员` 映射。**写侧至少与启动侧一样严**——它的职责是
/// 「别写出一份让下次启动 fail-fast 的文件」，故只能更严、不能更松：
/// slot 名合法 · base 不重复 · 成员 ≥2 · 成员不得引用**另一池的 base**（base 被逐请求覆写，写后读会让
/// 行为随池执行序漂移）——以上四条与 [`fflocore_config::parse_credential_rotation_toml`] 逐条对应。
///
/// **多的一条（写侧独有）**：同一个非-base 成员不得出现在**多个池**里，理由见循环内注释。
/// 刻意只加在写侧、**不动启动侧解析器**：那边任何新增拒绝都会让一份已在跑的池文件下次重启起不来
/// （P0-4 fail-fast 是双刃的），而本条拦的是「以后别再配出来」，对存量无诉求。
pub(crate) fn validate_rotation_pools(
    pools: &[RotationPoolView],
) -> Result<std::collections::HashMap<String, Vec<String>>, AdminError> {
    let bases: std::collections::HashSet<&str> = pools.iter().map(|p| p.base.as_str()).collect();
    // 非-base 成员 → 认领它的池 base。跨池撞见即拒；池内重复撞见的是自己，放行（= 加权）。
    let mut member_owner: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let mut out: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::with_capacity(pools.len());
    for pool in pools {
        validate_slot(&pool.base)?;
        if out.contains_key(&pool.base) {
            return Err(AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!("池 base `{}` 重复。", pool.base),
            ));
        }
        if pool.members.len() < 2 {
            return Err(AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!(
                    "池 `{}` 成员不足 2、无轮换意义；要停用该池请整条删掉。",
                    pool.base
                ),
            ));
        }
        for m in &pool.members {
            validate_slot(m)?;
            if m != &pool.base && bases.contains(m.as_str()) {
                return Err(AdminError::with_status(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "池 `{}` 的成员 `{m}` 是另一个池的 base——base 会被逐请求覆写，互相引用会让行为随池执行序漂移。",
                        pool.base
                    ),
                ));
            }
            // 同一非-base 成员横跨两个池：一个 slot 只装一把物理 key，跨池共用 = 拿 A 家的密钥去打 B 家，
            // 配置语义本身站不住。运行期倒是不会出错（#538 起 `RotatedPool` 带池身份快照，不再按成员名
            // 反查 base，见 `state::credentials::RotatedPool` 的文档），所以这纯粹是**把已知能配错的形状
            // 在入口拦掉**，别留给后人去 debug 一个「看着轮换了、其实两个池抢同一把 key」的现象。
            // ⚠️ 判据用 `prev != pool.base` 而非「见过就拒」：**池内**重复出现是刻意加权（模板注释写明
            // 「同一槽重复出现 = 粗粒度加权」），撞见的是自己，必须放行。
            if m != &pool.base
                && let Some(prev) = member_owner.insert(m.as_str(), pool.base.as_str())
                && prev != pool.base.as_str()
            {
                return Err(AdminError::with_status(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "成员 `{m}` 同时属于池 `{prev}` 和池 `{}`——同一个槽只有一把 key，跨池共用意味着拿一家的密钥去打另一家。（同一成员在**同一个池内**重复出现是允许的，那是加权。）",
                        pool.base
                    ),
                ));
            }
        }
        out.insert(pool.base.clone(), pool.members.clone());
    }
    Ok(out)
}

/// 把池集**全量重写**进轮换池 TOML 的 `[rotation]` 表；文件其余内容（运维手写的注释等）由 `toml_edit`
/// 原样保留。纯函数（无 IO），便于单测。仅解析失败 / 该键被手改成非表 → `Err`（handler 映射 502）。
///
/// 就地增删键、**不重建表**：表头前的注释在 toml_edit 里算作该表的 decor，整表替换会连带吃掉它
/// （运维写在文件顶上的说明就此消失）。清空池集时也保留空的 `[rotation]` 表，同理是为了留住注释。
///
/// 为什么全量而非逐条 patch：入参本就是全量语义（[`SetRotationRequest`]），逐条 diff 只会多一份与
/// 「文件里已有什么」耦合的状态机，却不改变结果。
pub(crate) fn set_rotation_pools_in_config(
    original: &str,
    pools: &[RotationPoolView],
) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string())?;
    let tbl = doc
        .entry("rotation")
        .or_insert_with(toml_edit::table)
        .as_table_mut()
        .ok_or_else(|| "rotation 不是表".to_string())?;
    // 空表也要显式渲染出 `[rotation]` 表头（implicit 表在无子键时整个消失，注释随之陪葬）。
    tbl.set_implicit(false);
    tbl.retain(|_, _| false);
    for pool in pools {
        let mut members = toml_edit::Array::new();
        for m in &pool.members {
            members.push(m.as_str());
        }
        tbl[pool.base.as_str()] = toml_edit::value(members);
    }
    Ok(doc.to_string())
}

/// `PUT /admin/credentials/rotation`：全量替换凭证轮换池（operator；落盘 + 热切，无需重启）。
pub async fn put_credential_rotation(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<SetRotationRequest>,
) -> Result<Json<CredentialsListResponse>, AdminError> {
    // 改前的池 base 集——审计要能归因**被删掉的**池（codex 复核 P2）：只记 `req.pools` 的话，
    // 「删 A 留 B」的高危动作会被记成「B」，那条删除永远查不到人。故落 `留=… 删=…` 两侧。
    let before: Vec<String> = state
        .credential_rotation_pools()
        .into_iter()
        .map(|(base, _)| base)
        .collect();
    let result = put_credential_rotation_inner(&state, &req).await;
    let audit_result = match &result {
        Ok(_) => AuditResult::Ok,
        Err(e) => AuditResult::Error(e.message.clone()),
    };
    // target = 存活池 + 被删池（成员表进不了 target，详情看池文件的版本历史）。
    let target = {
        let kept: Vec<&str> = req.pools.iter().map(|p| p.base.as_str()).collect();
        let removed: Vec<&str> = before
            .iter()
            .map(String::as_str)
            .filter(|b| !kept.contains(b))
            .collect();
        let mut t = if kept.is_empty() {
            "留=(清空)".to_string()
        } else {
            format!("留={}", kept.join(","))
        };
        if !removed.is_empty() {
            t.push_str(&format!(" 删={}", removed.join(",")));
        }
        Some(t)
    };
    audit_admin_action(
        &state,
        "credential.rotation_change",
        target,
        audit_result,
        actor.as_str(),
    )
    .await;
    result.map(Json)
}

/// 轮换池热切核心：校验 → 未配文件路径 409 → 读原文全量重写 `[[rotation_pool]]` + 原子落盘（失败 502）
/// → 运行时换池（infallible store）。全程持 [`CONFIG_WRITE_LOCK`]，与其他配置写串行。
async fn put_credential_rotation_inner(
    state: &AppState,
    req: &SetRotationRequest,
) -> Result<CredentialsListResponse, AdminError> {
    let cfg = validate_rotation_pools(&req.pools)?;
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    let Some(path) = rotation_file_path() else {
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "网关未配置 FFLOCORE_CREDENTIAL_ROTATION_FILE，轮换池当前来自只读的 inline env。\
             请设该 env 指向一个池文件并重启后再从控制台编辑（重启时文件不存在会自动创建）。"
                .to_string(),
        ));
    };
    // 乐观并发闸（锁内重算，与本次写盘同一临界区）：调用方带了它编辑时看到的那份指纹、而现状已被别人
    // 改过 → 409 让它按新状态重编辑，绝不拿陈旧全量表把别人刚存的池静默抹掉。不带 = 无条件覆盖。
    if let Some(expected) = &req.expected_version {
        let current = rotation_version(&state.credential_rotation_pools());
        if expected != &current {
            return Err(AdminError::with_status(
                StatusCode::CONFLICT,
                format!(
                    "轮换池已被其他会话改动（你编辑时的版本 {expected}，当前 {current}）。请刷新本页看到最新池集后重新编辑再保存。"
                ),
            ));
        }
    }
    let original = tokio::fs::read_to_string(&path).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("读取轮换池文件失败: {e}"))
    })?;
    let updated = set_rotation_pools_in_config(&original, &req.pools).map_err(|m| {
        AdminError::with_status(
            StatusCode::BAD_GATEWAY,
            format!("现有轮换池文件解析失败,拒绝改动: {m}"),
        )
    })?;
    atomic_write_config(&path, &updated).await.map_err(|e| {
        AdminError::with_status(StatusCode::BAD_GATEWAY, format!("写入轮换池文件失败: {e}"))
    })?;
    state.swap_credential_rotation(&cfg);
    live_credentials_response(state).await
}

/// `PUT /admin/credentials`：设一条全局共享上游凭证（operator；落盘 + 即时生效）。
pub async fn set_credential(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Json(req): Json<SetCredentialRequest>,
) -> Result<(StatusCode, Json<SetCredentialResponse>), AdminError> {
    validate_slot(&req.slot)?;
    require_non_empty("secret", &req.secret)?;
    if !state.credentials_writable() {
        audit_admin_action(
            &state,
            "credential.set_global",
            Some(req.slot.clone()),
            AuditResult::Error("未配置可落盘凭证后端".to_string()),
            actor.as_str(),
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）；请改用 env / Vault 带外配置上游凭证。"
                .to_string(),
        ));
    }
    // SecretValue 接管明文：自此 secret 仅以脱敏 Debug 存在,绝不入日志/审计/响应。
    match state
        .set_global_credential(&req.slot, SecretValue::new(req.secret))
        .await
    {
        Ok(()) => {
            audit_admin_action(
                &state,
                "credential.set_global",
                Some(req.slot.clone()),
                AuditResult::Ok,
                actor.as_str(),
            )
            .await;
            Ok((
                StatusCode::OK,
                Json(SetCredentialResponse {
                    note: format!(
                        "全局共享凭证 `{}` 已落盘并即时生效（已失效凭证缓存）。配置文件仍零明文,密钥仅存 secret 后端。",
                        req.slot
                    ),
                    slot: req.slot,
                }),
            ))
        }
        Err(e) => {
            audit_admin_action(
                &state,
                "credential.set_global",
                Some(req.slot.clone()),
                AuditResult::Error(format!("落盘失败：{e}")),
                actor.as_str(),
            )
            .await;
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("凭证落盘失败：{e}"),
            ))
        }
    }
}

/// 纯函数：活配置里哪些模型的某 provider 声明了 `dynamic::<slot>`（即引用该凭证槽）。返回**原始
/// `[models.<key>]` 表键**（升序）。可单测。
/// 按原始表键而非 [`parse_live_models`] 的展示别名：后者会把原生变体（`base#anthropic`）折叠进基名，
/// 于是仅被变体表引用的槽会被当「孤儿凭证」放行删除、级联删也会漏掉变体表。护栏与级联都须按真实表键。
pub(crate) fn models_referencing_slot_in_doc(doc: &toml::Value, slot: &str) -> Vec<String> {
    let Some(models) = doc.get("models").and_then(|v| v.as_table()) else {
        return Vec::new();
    };
    let mut aliases: Vec<String> = models
        .iter()
        .filter(|(_, mdef)| {
            mdef.get("providers")
                .and_then(|v| v.as_table())
                .is_some_and(|provs| {
                    provs.values().any(|p| {
                        parse_dynamic_slot(p.get("api_key_location")).as_deref() == Some(slot)
                    })
                })
        })
        .map(|(alias, _)| alias.clone())
        .collect();
    aliases.sort();
    aliases
}

/// 预演（**不写盘**）：此刻若按槽位摘 provider，哪些模型只是少一条路、哪些会因无路可走被整个删。
/// 供 409 如实告知后果（两者严重性差很多）。读/解析失败 → `None`：调用方须如实说"无法预判"，绝不假称。
async fn cascade_preview(state: &AppState, slot: &str) -> Option<RemoveProviderOutcome> {
    let path = state.tz_config_path()?;
    let raw = tokio::fs::read_to_string(path).await.ok()?;
    match remove_slot_providers_from_config(&raw, slot) {
        Ok((_, outcome)) => Some(outcome),
        // 无人引用该槽 = 「什么都不会发生」，是一种**确定**的后果（空后果），不是不可核验。
        Err(RemoveProviderError::NotFound) => Some(RemoveProviderOutcome::default()),
        // 配置损坏 → 无法预判后果：调用方须 fail-closed，绝不放行带 expected_version 的级联。
        Err(RemoveProviderError::Corrupt(_)) => None,
        // 槽维摘除不传 only_alias，结构上产不出这个变体；真出现了按「无法预判」处理（fail-closed）。
        Err(RemoveProviderError::WouldEmptyModel(_)) => None,
    }
}

/// 读活配置列出引用某凭证槽（`dynamic::<slot>`）的已接入模型。
/// - 无活配置源（`FFLOCORE_TZ_CONFIG` 未设）→ `Ok(vec![])`：本就无可路由模型，删凭证安全。
/// - 配了活配置但读/解析失败 → `Err`（**无法确认**是否被引用）：调用方据此 **fail-closed 禁删**。
///   理由（grok 复核 P1）：文件瞬时不可读 ≠ 内核没加载模型——内核早先已加载好配置在服务，此刻放行
///   恰会删掉仍被在用模型引用的 key → 502，正是护栏要防的；与 `get_live_models` 对同样失败返 502
///   的"配置损坏即严重"语义一致。级联删同样依赖这份名单，读不到就更不能盲删模型。
async fn slot_referencing_models(state: &AppState, slot: &str) -> Result<Vec<String>, String> {
    let Some(path) = state.tz_config_path() else {
        return Ok(Vec::new());
    };
    let raw = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| format!("读取活配置失败: {e}"))?;
    let doc: toml::Value = toml::from_str(&raw).map_err(|e| format!("解析活配置失败: {e}"))?;
    Ok(models_referencing_slot_in_doc(&doc, slot))
}

/// `DELETE /admin/credentials/{slot}`：删一条全局共享凭证（operator；落盘 + 即时生效）。
/// **`?cascade=true`（控制台删 Key 走这条）**：把引用该槽（`dynamic::<slot>`）的 **provider 从各模型摘掉**，
/// 摘完**无 provider 可路由的模型才整个删**——一次写 + 一次热重载（重载失败整体回滚），成功后再删凭证。
/// 即「删这把 Key = 停用它这条路」，无须先手工清模型；多路模型（如同时挂商汤/nvidia/中转的
/// deepseek-v4-flash）只少一条路、模型仍在。**先改配置再删 key**：反之若中途失败会留下引用着已消失
/// key 的模型 → 502。
/// **不带 cascade（默认）**：维持旧护栏——凭证仍被 ≥1 个模型引用则 **409 禁删**，防脚本 / MCP 等非交互调用方
/// 手滑连带删模型；孤儿凭证两种模式都直接删。
/// 无法读/解析活配置确认引用 → 两种模式都 409（fail-closed on uncertainty，见 [`slot_referencing_models`]）。
/// **并发**：扫引用起全程持 `CONFIG_WRITE_LOCK`（同一份配置快照做完级联删 + 删凭证）；跨请求的
/// 「确认框展示的那批 ≠ 真删的那批」由 `expected_models` 乐观并发绑定（不符 → 409 要求重新确认）。
pub async fn delete_credential(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Path(slot): Path<String>,
    Query(query): Query<DeleteCredentialQuery>,
) -> Result<Json<DeleteCredentialResponse>, AdminError> {
    // 输入校验：slot 格式（与 set_credential 对称——防御纵深一致性，三方审计 M-3）。slot 是 secrets
    // 后端 map key、非文件路径（无穿越风险），此校验仅求输入面与 set 对称、拒非法 slot 早返 400。
    validate_slot(&slot)?;
    // grok 复核 P2：删除全路径落审计（与 set_credential 对称——失败尝试也留痕,保审计完整性）。
    if !state.credentials_writable() {
        audit_admin_action(
            &state,
            "credential.delete_global",
            Some(slot.clone()),
            AuditResult::Error("未配置可落盘凭证后端".to_string()),
            actor.as_str(),
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）。".to_string(),
        ));
    }
    // 禁删凭证轮换池成员（防静默打破活轮换池）：轮换成员多不被模型 `dynamic::<slot>` 直接引用，模型
    // 引用计数为 0、会被下方护栏当「孤儿凭证」放行——但它其实由 `FFLOCORE_CREDENTIAL_ROTATION` 运行时
    // 覆写基槽在用。删掉即让该池少一把 key（甚至删基槽 → 整池瘫）。故这里先据轮换配置显式拦下。
    if let Some(base) = state.credential_rotation_membership().get(&slot) {
        let detail = if base == &slot {
            format!("凭证 `{slot}` 是凭证轮换池的基槽,删除将使整池失效")
        } else {
            format!("凭证 `{slot}` 是凭证轮换池(基槽 `{base}`)的成员,删除将使该池少一把轮换 key")
        };
        audit_admin_action(
            &state,
            "credential.delete_global",
            Some(slot.clone()),
            AuditResult::Error(format!("{detail},禁删")),
            actor.as_str(),
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            format!(
                "{detail}，无法删除。要调整轮换池请改 `FFLOCORE_CREDENTIAL_ROTATION` 后重启；换 key 请用「更新」(覆盖)。"
            ),
        ));
    }
    // 从这里起持配置写锁：**扫引用 → 级联删模型 → 删凭证**全程在同一份配置快照上做。
    // 不持锁的话，扫描与删除之间他人 apply 一个引用该槽的新模型 → 它不在删除名单里、却会在级联那步的
    // reload 后带着马上要被删的 key 上线 → 502（codex 二审 P2）。锁不可重入,故级联走 `_locked` 变体。
    let _cfg_guard = CONFIG_WRITE_LOCK.lock().await;
    // 引用该槽的已接入模型：cascade → 连同它们一并删（删 key = 停用这把 key 下面那批模型）；
    // 不带 cascade → 维持旧的 409 禁删；无法确认引用 → 两种模式都 fail-closed 禁删。
    let referencing = match slot_referencing_models(&state, &slot).await {
        Ok(models) => models,
        Err(reason) => {
            audit_admin_action(
                &state,
                "credential.delete_global",
                Some(slot.clone()),
                AuditResult::Error(format!("无法确认引用,fail-closed 禁删: {reason}")),
                actor.as_str(),
            )
            .await;
            return Err(AdminError::with_status(
                StatusCode::CONFLICT,
                format!(
                    "无法读取活配置确认凭证 `{slot}` 是否被模型引用,为安全起见暂禁删除(请先修复 FFLOCORE_TZ_CONFIG):{reason}"
                ),
            ));
        }
    };
    let mut removed_models: Vec<String> = Vec::new();
    let mut updated_models: Vec<String> = Vec::new();
    // 绑死「用户确认过的那份引用集」=「这一刻真要删的那份」：两次请求之间他人若增删/改了引用该槽的
    // 模型，不能顺带无声删掉没在确认框里出现过的那个（codex 二审 P1）。**无条件比对**、不放在
    // 「引用集非空」分支里：引用集被清空同样是一种变化，跳过校验就等于放行了一次未经确认的删除
    // （codex 四审 P2）。不带 expected_version 的调用方（脚本/MCP）语义不变。
    // 预演本次级联的后果（不写盘），既用于告知「哪些会被删」，也是确认令牌的哈希源。
    let preview = cascade_preview(&state, &slot).await;
    let current_version = preview.as_ref().map(outcome_version);
    let models_to_delete: Option<Vec<String>> = preview.as_ref().map(|o| o.removed_models.clone());
    // 绑死「用户确认过的后果」=「这一刻真会发生的后果」：引用集没变但某模型的另一条路被人删掉时，
    // 它会从「存活」变成「被整个删」——后果指纹必变、在此被挡下（codex 复核 P1）。
    // 无条件比对（引用集被清空同样算变化）；后果不可预判（配置损坏）时带令牌一律 fail-closed。
    if let Some(expected) = query.expected_version.as_deref()
        && current_version.as_deref() != Some(expected)
    {
        audit_admin_action(
            &state,
            "credential.delete_global",
            Some(slot.clone()),
            AuditResult::Error("确认后后果已变（或不可预判）,要求重新确认".to_string()),
            actor.as_str(),
        )
        .await;
        let detail = match (&current_version, &models_to_delete) {
            (None, _) => "现无法预判后果（活配置解析失败）".to_string(),
            _ if referencing.is_empty() => "现已无模型引用它".to_string(),
            (_, Some(d)) if d.is_empty() => format!(
                "现为 {} 个受影响、均只少一条路：{}",
                referencing.len(),
                referencing.join("、")
            ),
            (_, Some(d)) => format!(
                "现为 {} 个受影响（其中 {} 个会被删除：{}）",
                referencing.len(),
                d.len(),
                d.join("、")
            ),
            (_, None) => format!("现为 {} 个受影响", referencing.len()),
        };
        return Err(AdminError::with_code(
            StatusCode::CONFLICT,
            "credential_in_use",
            format!("凭证 `{slot}` 的级联后果在你确认之后发生了变化({detail})，为免误删已中止，请重新确认。"),
        )
        .with_details(json!({
            "models": referencing,
            "models_to_delete": models_to_delete,
            "reference_version": current_version,
        })));
    }
    if !referencing.is_empty() {
        if !query.cascade {
            let count = referencing.len();
            audit_admin_action(
                &state,
                "credential.delete_global",
                Some(slot.clone()),
                AuditResult::Error(format!("被 {count} 个模型引用,未带 cascade,禁删")),
                actor.as_str(),
            )
            .await;
            // 专属错误码 + 被引用模型清单（散文里给人看、`details.models` 给机器读）+ 该集合的定长指纹
            // `reference_version`：控制台把「服务端真实要删的那批」摆给用户看，再确认一次才带
            // cascade + expected_version 重发。控制台自己那份引用数按折叠别名算(变体表不单列、活配置
            // 读不到时更是全空)，靠它决定删多少会瞒着用户删东西——真值只有这里的原始表键扫描说了算。
            // 预演不出后果时**不发可确认的 409**：那条 409 的全部意义就是「让用户看着后果确认」，
            // 而此刻既说不出谁会被删、也发不出确认令牌（null），控制台会退化成「不带令牌直接级联」
            // ——等于在服务端最没把握时放行破坏性操作。故改回不可确认的普通冲突错误（codex 复核 P2）。
            if current_version.is_none() {
                audit_admin_action(
                    &state,
                    "credential.delete_global",
                    Some(slot.clone()),
                    AuditResult::Error("无法预判级联后果,fail-closed 禁删".to_string()),
                    actor.as_str(),
                )
                .await;
                return Err(AdminError::with_status(
                    StatusCode::CONFLICT,
                    format!(
                        "凭证 `{slot}` 仍被 {count} 个已接入模型引用,但当前无法预判删除后果(活配置解析失败),为安全起见暂拒绝删除。请先修复 FFLOCORE_TZ_CONFIG 再试。"
                    ),
                ));
            }
            // `models_to_delete` = 其中**会被整个删掉**的（摘掉这条路后无 provider 可路由），其余只是少
            // 一条 failover 路——两者后果差很多，必须分开告知，别让人以为删 key 就等于删光这些模型。
            let to_delete = models_to_delete.clone();
            let detail_msg = match &to_delete {
                Some(d) if d.is_empty() => {
                    "它们都还有别的 provider 可路由,级联只摘掉这条路、模型仍在".to_string()
                }
                Some(d) => format!(
                    "其中 {} 个会因再无 provider 可路由而被删除：{}",
                    d.len(),
                    d.join("、")
                ),
                None => "无法预判哪些会被删（活配置读取失败）".to_string(),
            };
            return Err(AdminError::with_code(
                StatusCode::CONFLICT,
                "credential_in_use",
                format!(
                    "凭证 `{slot}` 仍被 {count} 个已接入模型引用：{}（{detail_msg}）。换 key 请用「更新」(覆盖);要摘掉这条路,请带 `?cascade=true`。",
                    referencing.join("、")
                ),
            )
            .with_details(json!({
                "models": referencing,
                "models_to_delete": to_delete,
                "reference_version": current_version,
            })));
        }
        // 级联前先确认凭证确实存在：否则（如对「待填」槽名手滑）会先把模型删了再回 404 —— 那批模型
        // 只是在等 key,不该被一个删不存在凭证的请求连带毁掉。
        // 列举失败也要落审计再返回（与本 handler 其它失败路径一致：删凭证是高危动作，失败尝试同样留痕）。
        let existing = match state.list_global_credentials().await {
            Ok(slots) => slots,
            Err(e) => {
                audit_admin_action(
                    &state,
                    "credential.delete_global",
                    Some(slot.clone()),
                    AuditResult::Error(format!("凭证列举失败,未删除任何东西：{e}")),
                    actor.as_str(),
                )
                .await;
                return Err(AdminError::with_status(
                    StatusCode::BAD_GATEWAY,
                    format!("凭证列举失败：{e}"),
                ));
            }
        };
        let exists = existing.iter().any(|s| s == &slot);
        if !exists {
            audit_admin_action(
                &state,
                "credential.delete_global",
                Some(slot.clone()),
                AuditResult::Error("无此 slot（404）,不级联删模型".to_string()),
                actor.as_str(),
            )
            .await;
            return Err(AdminError::with_status(
                StatusCode::NOT_FOUND,
                format!(
                    "无此全局凭证 slot：{slot}（该槽仍被 {} 个模型引用但从未配置过 key,未删除任何模型）。",
                    referencing.len()
                ),
            ));
        }
        match trim_slot_providers_locked(&state, &slot).await {
            Ok(outcome) => {
                // 与 remove_provider 同口径落审计（这一步本质就是「按槽位移除 provider」）：
                // target 记「摘了哪些模型 / 删了哪些模型」，两类分开可归因。
                audit_admin_action(
                    &state,
                    "provider.remove",
                    Some(format!(
                        "slot={slot} updated={} removed={}",
                        outcome.updated_models.join("|"),
                        outcome.removed_models.join("|")
                    )),
                    AuditResult::Ok,
                    actor.as_str(),
                )
                .await;
                updated_models = outcome.updated_models;
                removed_models = outcome.removed_models;
            }
            Err(e) => {
                audit_admin_action(
                    &state,
                    "provider.remove",
                    Some(format!("slot={slot}")),
                    AuditResult::Error(e.message.clone()),
                    actor.as_str(),
                )
                .await;
                audit_admin_action(
                    &state,
                    "credential.delete_global",
                    Some(slot.clone()),
                    AuditResult::Error(format!("级联摘除 provider 失败,凭证未删: {}", e.message)),
                    actor.as_str(),
                )
                .await;
                // 只陈述本层确定的事实（凭证未删），活配置/内核到底回滚没回滚由内层原话说了算——
                // 内层在「重载失败且回滚也失败」时会明说要人工核对配置文件，本层绝不能盖一句"已回滚"
                // 的假保证上去（codex 复核）。
                return Err(AdminError::with_status(
                    e.status,
                    format!(
                        "级联摘除引用凭证 `{slot}` 的 provider 失败,凭证未删除: {}",
                        e.message
                    ),
                ));
            }
        }
    }
    match state.delete_global_credential(&slot).await {
        Ok(true) => {
            audit_admin_action(
                &state,
                "credential.delete_global",
                Some(slot.clone()),
                AuditResult::Ok,
                actor.as_str(),
            )
            .await;
            let note = if updated_models.is_empty() && removed_models.is_empty() {
                format!("全局共享凭证 `{slot}` 已删除并即时生效。")
            } else {
                let mut parts = vec![format!("全局共享凭证 `{slot}` 已删除并热重载生效")];
                if !updated_models.is_empty() {
                    parts.push(format!(
                        "{} 个模型摘掉了这条路、仍可用: {}",
                        updated_models.len(),
                        updated_models.join(", ")
                    ));
                }
                if !removed_models.is_empty() {
                    parts.push(format!(
                        "{} 个模型因已无 provider 可路由被删除: {}",
                        removed_models.len(),
                        removed_models.join(", ")
                    ));
                }
                parts.join("；")
            };
            Ok(Json(DeleteCredentialResponse {
                note,
                updated_models,
                removed_models,
                slot,
            }))
        }
        Ok(false) => {
            audit_admin_action(
                &state,
                "credential.delete_global",
                Some(slot.clone()),
                AuditResult::Error("无此 slot（404）".to_string()),
                actor.as_str(),
            )
            .await;
            Err(AdminError::with_status(
                StatusCode::NOT_FOUND,
                format!(
                    "无此全局凭证 slot：{slot}{}",
                    cascade_tail(&updated_models, &removed_models)
                ),
            ))
        }
        Err(e) => {
            audit_admin_action(
                &state,
                "credential.delete_global",
                Some(slot.clone()),
                AuditResult::Error(format!("删除失败：{e}")),
                actor.as_str(),
            )
            .await;
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!(
                    "凭证删除失败：{e}{}",
                    cascade_tail(&updated_models, &removed_models)
                ),
            ))
        }
    }
}

/// 级联已改动活配置但**凭证本身删除失败**时，把「已经动了什么」如实缀在错误信息尾部
/// （不让用户以为零改动）。
fn cascade_tail(updated_models: &[String], removed_models: &[String]) -> String {
    if updated_models.is_empty() && removed_models.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    if !updated_models.is_empty() {
        parts.push(format!(
            "{} 个模型已摘掉这条路（仍可用）: {}",
            updated_models.len(),
            updated_models.join(", ")
        ));
    }
    if !removed_models.is_empty() {
        parts.push(format!(
            "{} 个模型已被删除: {}",
            removed_models.len(),
            removed_models.join(", ")
        ));
    }
    format!("（注意：活配置已先行改动——{}）", parts.join("；"))
}

// ── per-org BYOK 凭证写端点（ADR 0017 D5 兑现写侧）─────────────────────────────────────────────
// `GET /admin/tenants/{org}/credentials`（列该 org 自有 slot 名，0 明文）· `PUT`（设一条 org 专属覆盖 key）·
// `DELETE .../{slot}`（删一条）。**operator** 门 + **PlatformOnly** 作用域（平台代租户配 BYOK key，租户凭证
// 够不着，与全局 `/admin/credentials` 同档同姿态）。落审计走 **org 维**（`credential.set_for_org` /
// `delete_for_org`，记到该租户名下、只记 slot 名）。落盘走 file 后端写 `[<org>]` 表 + 失效缓存即时生效；
// 未配可写后端 → 409。保留作用域 `__global__` / 非法 slug → 400。读侧由 PR#193 `resolve_genmedia_credential`
// 消费（org 自备该家 slot → 覆盖平台 baked-in key）。**凭证红线**：secret 绝不入日志 / 审计 / 响应。

/// `GET /admin/tenants/{org}/credentials`：列某 org 自有上游凭证 slot 名（operator；**只名不值**，0 明文回显）。
/// 与全局 [`list_credentials`] 对偶——本者是 per-org BYOK 覆盖层（org 自备 key 盖过平台共享 key，仅本租户用）。
pub async fn list_org_credentials(
    State(state): State<AppState>,
    Path(org): Path<String>,
) -> Result<Json<CredentialsListResponse>, AdminError> {
    let writable = state.credentials_writable();
    let slots = state.list_org_credentials(&org).await.map_err(|e| {
        let status = match e {
            fflocore_secrets::SecretsError::InvalidOrg => StatusCode::BAD_REQUEST,
            _ => StatusCode::BAD_GATEWAY,
        };
        AdminError::with_status(status, format!("凭证列举失败：{e}"))
    })?;
    let note = if writable {
        format!(
            "租户 `{org}` 专属上游凭证（per-org BYOK 覆盖：盖过平台共享 key，仅本租户用量走自备 key）。配置文件零明文（密钥仅落 secret 后端）。"
        )
    } else {
        "当前未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）；列表恒空。请用 env / Vault 带外配置上游凭证。".to_string()
    };
    Ok(Json(CredentialsListResponse {
        writable,
        slots,
        // rotation 恒空（codex P2）：轮换是**全局共享层**概念，且软 BYOK 下 `rotate_for_shared_org` 显式
        // 跳过与 org 自备 slot 相交的池（该 org 的 slot **不**为它轮换）、`delete_org_credential` 亦有意允许删除。
        // 若在此回全局 membership,会把租户自有 slot 错标为「轮换成员」并错误禁删。故本 per-org 端点不标注轮换。
        rotation: std::collections::HashMap::new(),
        // 同理：轮换池是全局共享层的编辑面，per-org 页不渲染、更不可从这里改（恒空 + 恒只读 + 无令牌）。
        rotation_pools: Vec::new(),
        rotation_writable: false,
        rotation_version: String::new(),
        note,
    }))
}

/// `PUT /admin/tenants/{org}/credentials`：设一条某 org 专属上游凭证（operator；落盘 + 即时生效）。
pub async fn set_org_credential(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Extension(principal): Extension<crate::admin_auth::AdminPrincipal>,
    Path(org): Path<String>,
    Json(req): Json<SetCredentialRequest>,
) -> Result<(StatusCode, Json<SetCredentialResponse>), AdminError> {
    validate_slot(&req.slot)?;
    // Owner 防纵深：租户 Owner 只能写凭证类 slot（*_api_key / *_api_base），不可注入任意 key-value。
    // 平台凭证（Operator / Superadmin）不受此限——平台运维拥有全局配置能力。
    if let crate::admin_auth::AdminPrincipal::Tenant { role, .. } = &principal
        && *role == crate::admin_auth::AdminRole::Owner
    {
        validate_slot_for_owner(&req.slot)?;
    }
    require_non_empty("secret", &req.secret)?;
    if !state.credentials_writable() {
        audit_org_action(
            &state,
            &org,
            "credential.set_for_org",
            Some(req.slot.clone()),
            AuditResult::Error("未配置可落盘凭证后端".to_string()),
            actor.as_str(),
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）；请改用 env / Vault 带外配置上游凭证。"
                .to_string(),
        ));
    }
    // SecretValue 接管明文：自此 secret 仅以脱敏 Debug 存在,绝不入日志/审计/响应。
    match state
        .set_org_credential(&org, &req.slot, SecretValue::new(req.secret))
        .await
    {
        Ok(()) => {
            audit_org_action(
                &state,
                &org,
                "credential.set_for_org",
                Some(req.slot.clone()),
                AuditResult::Ok,
                actor.as_str(),
            )
            .await;
            Ok((
                StatusCode::OK,
                Json(SetCredentialResponse {
                    note: format!(
                        "租户 `{org}` 专属凭证 `{}` 已落盘并即时生效（已失效凭证缓存）。配置文件仍零明文,密钥仅存 secret 后端。",
                        req.slot
                    ),
                    slot: req.slot,
                }),
            ))
        }
        Err(fflocore_secrets::SecretsError::InvalidOrg) => {
            audit_org_action(
                &state,
                &org,
                "credential.set_for_org",
                Some(req.slot.clone()),
                AuditResult::Error("org slug 非法或为保留作用域".to_string()),
                actor.as_str(),
            )
            .await;
            Err(AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!(
                    "租户 id `{org}` 非法或为保留作用域（`__global__` 须用全局凭证端点 /admin/credentials；slug 仅 a-z0-9_-）。"
                ),
            ))
        }
        Err(e) => {
            audit_org_action(
                &state,
                &org,
                "credential.set_for_org",
                Some(req.slot.clone()),
                AuditResult::Error(format!("落盘失败：{e}")),
                actor.as_str(),
            )
            .await;
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("凭证落盘失败：{e}"),
            ))
        }
    }
}

/// `DELETE /admin/tenants/{org}/credentials/{slot}`：删某 org 一条专属凭证（operator；落盘 + 即时生效）。
/// 与全局删凭证不同：删 per-org 覆盖层只是让该 org **回落平台共享 key**（或强制 BYOK 下 403），不会令模型
/// 彻底缺凭证 → 故**不设**全局删凭证的「被模型引用则禁删」护栏（删覆盖=降级到平台 key，非断 key）。
pub async fn delete_org_credential(
    State(state): State<AppState>,
    Extension(actor): Extension<crate::admin_auth::AdminActor>,
    Extension(principal): Extension<crate::admin_auth::AdminPrincipal>,
    Path((org, slot)): Path<(String, String)>,
) -> Result<Json<DeleteCredentialResponse>, AdminError> {
    // 输入校验：slot 格式（与 set_org_credential 对称——防御纵深一致性，三方审计 M-3）。
    validate_slot(&slot)?;
    // Owner 防纵深：同 set 对称——只允许删凭证类 slot。
    if let crate::admin_auth::AdminPrincipal::Tenant { role, .. } = &principal
        && *role == crate::admin_auth::AdminRole::Owner
    {
        validate_slot_for_owner(&slot)?;
    }
    // 删除全路径落审计（与 set 对称——失败尝试也留痕,保审计完整性）。
    if !state.credentials_writable() {
        audit_org_action(
            &state,
            &org,
            "credential.delete_for_org",
            Some(slot.clone()),
            AuditResult::Error("未配置可落盘凭证后端".to_string()),
            actor.as_str(),
        )
        .await;
        return Err(AdminError::with_status(
            StatusCode::CONFLICT,
            "未配置可落盘凭证后端（FFLOCORE_TENANT_CREDENTIALS）。".to_string(),
        ));
    }
    match state.delete_org_credential(&org, &slot).await {
        Ok(true) => {
            audit_org_action(
                &state,
                &org,
                "credential.delete_for_org",
                Some(slot.clone()),
                AuditResult::Ok,
                actor.as_str(),
            )
            .await;
            Ok(Json(DeleteCredentialResponse {
                note: format!(
                    "租户 `{org}` 专属凭证 `{slot}` 已删除并即时生效（该 org 回落平台共享 key,或强制 BYOK 下 403）。"
                ),
                // per-org 覆盖层删除不动活配置模型（删覆盖=降级到平台 key,非断 key）→ 恒空。
                updated_models: Vec::new(),
                removed_models: Vec::new(),
                slot,
            }))
        }
        Ok(false) => {
            audit_org_action(
                &state,
                &org,
                "credential.delete_for_org",
                Some(slot.clone()),
                AuditResult::Error("无此 slot（404）".to_string()),
                actor.as_str(),
            )
            .await;
            Err(AdminError::with_status(
                StatusCode::NOT_FOUND,
                format!("租户 `{org}` 无此专属凭证 slot：{slot}"),
            ))
        }
        Err(fflocore_secrets::SecretsError::InvalidOrg) => {
            audit_org_action(
                &state,
                &org,
                "credential.delete_for_org",
                Some(slot.clone()),
                AuditResult::Error("org slug 非法或为保留作用域".to_string()),
                actor.as_str(),
            )
            .await;
            Err(AdminError::with_status(
                StatusCode::BAD_REQUEST,
                format!(
                    "租户 id `{org}` 非法或为保留作用域（`__global__` 须用全局凭证端点 /admin/credentials；slug 仅 a-z0-9_-）。"
                ),
            ))
        }
        Err(e) => {
            audit_org_action(
                &state,
                &org,
                "credential.delete_for_org",
                Some(slot.clone()),
                AuditResult::Error(format!("删除失败：{e}")),
                actor.as_str(),
            )
            .await;
            Err(AdminError::with_status(
                StatusCode::BAD_GATEWAY,
                format!("凭证删除失败：{e}"),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SetCredentialRequest;

    /// 脱敏 Debug（审计 F-197）：`secret` = 上游厂商真 key，绝不得进 `{:?}`。
    #[test]
    fn set_credential_request_debug_redacts_secret() {
        let req = SetCredentialRequest {
            slot: "deepseek_api_key".to_string(),
            secret: "sk-SUPER-SECRET-UPSTREAM".to_string(),
        };
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("SUPER-SECRET-UPSTREAM"), "{dbg}");
        assert!(dbg.contains("***"), "{dbg}");
        assert!(
            dbg.contains("deepseek_api_key"),
            "槽名不是秘密，排障要用：{dbg}"
        );
    }
}

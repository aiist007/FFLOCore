//! L0 控制面 —— 租户治理读侧（P3 密钥与租户）。
//!
//! [`TenantAdmin`] 抽象 + [`DbTenantAdmin`] 生产实现：把某租户的组织树（Org→Team→Project→VirtualKey）
//! 读出来供控制台「密钥与租户」视图。行级隔离仍**单一收口**在 `fflocore-tenancy::OrgScope`（本模块只持
//! [`TenantStore`]、按 org 降为 `OrgScope` 委派 list_*，不写裸 SQL、不暴露 `key_hash`）。
//!
//! 与 `fflocore_metering::UsageReader` 同款 `Option<Arc<dyn _>>` 注入：离线可 mock，生产据 `DATABASE_URL`
//! 装配。后续预算读 / 租户 CRUD 写复用本 trait（按需加方法，不再新增 AppState 字段）。

use async_trait::async_trait;
use fflocore_tenancy::model::{
    BreakGlassRequest, Budget, BudgetScope, JoinCode, NewExternalEvent, OrgAdminCredential,
    OrgProfileRow, Organization, Project, ResetWindow, Team, VirtualKey,
};
use fflocore_tenancy::{
    JoinRedeemError, OrgId, ProfilePutError, TenancyError, TenantStore, hash_key,
};
use fflocore_types::{ProjectId, TeamId, VirtualKeyId};
use rust_decimal::Decimal;

/// 生成「`<prefix>` + 32 字节 OS CSPRNG 的 hex（64 hex）」高熵秘密凭证明文。落库仅存其 `hash_key`,
/// 明文只回一次。熵源不可用极罕见 → panic（宁可不签发也不出弱密钥；admin/vkey 写均低频、非热路）。
///
/// **前缀仅供人眼一眼辨用途**——入站 [`parse_credential`](crate::ingress) 与管理面鉴权均按 `key_hash`
/// 精确命中、**不校验前缀**,故改前缀是纯 cosmetic、历史其它前缀签发的凭证仍有效、无需迁移。
fn generate_prefixed_secret(prefix: &str) -> String {
    use std::fmt::Write as _;
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).expect("OS CSPRNG 不可用,拒绝签发弱密钥");
    let mut s = String::with_capacity(prefix.len() + 64);
    s.push_str(prefix);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 生成**虚拟 Key（调大模型用）**明文：`sk_`（secret key）+ 64 hex。区别于业界 `pk_`（publishable/public
/// key,可公开）的惯例,避免把秘密 key 误标成可公开。
pub fn generate_vkey_secret() -> String {
    generate_prefixed_secret("sk_")
}

/// 生成**租户管理凭证（Owner/运维等登录管理面用）**明文：`mk_`（management key）+ 64 hex。
///
/// **刻意区别于 vkey 的 `sk_`**：管理凭证用于登录控制台 / 审批 break-glass,vkey 用于调大模型,二者绝不
/// 可混用。原先二者同走 `sk_` 易混（用户反馈),故管理凭证独用 `mk_` 前缀一眼区分。鉴权按 hash 精确命中、
/// 不看前缀,历史 `sk_` 签发的管理凭证仍有效、无需迁移（见 [`generate_prefixed_secret`]）。
pub fn generate_admin_credential_secret() -> String {
    generate_prefixed_secret("mk_")
}

/// 生成 **break-glass 内容读 key** 明文：`bgk_`（break-glass key）+ 64 hex（migration 0015）。Owner 审批一个
/// pending 请求时铸一把；落库仅存其 `hash_key` + 供**原请求者**窗口期内取回的明文。鉴权按 hash 命中、不看前缀。
/// **刻意区别于** vkey 的 `sk_` / 管理凭证的 `mk_`：break-glass key 只用于平台经审批读某租户限时内容，绝不混用。
pub fn generate_break_glass_key() -> String {
    generate_prefixed_secret("bgk_")
}

/// vkey id 的 base62 字母表（`0-9A-Za-z`）。
const VKEY_ID_ALPHABET: &[u8; 62] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
/// vkey id 随机段长度（base62 字符数）。22 字符 ≈ 131 bit,租户内主键唯一性远超碰撞阈值。
const VKEY_ID_RAND_LEN: usize = 22;

/// 生成**不透明** vkey id：`vk_` + 22 字符 base62（OS CSPRNG + 拒绝采样去取模偏置）。
///
/// **id 不携带任何业务语义**——服务端铸造、调用方不可指定。部门/岗位等归属在 `team_id`/`project_id`
/// 列建模(可变、可经 `update_vkey` 改),绝不编进 id。理由:id 会写进**审计 actor**(`bottega:<id>`,
/// append-only、租户删了都留)、**计费账本**、**限流归因**、**trace span**——把组织结构编进 id 等于把它
/// 泄进这些高留存面;且 id 是不可变主键,编入可变属性必与真相漂移。安全来自 `sk_` 密钥、不是 id,故 id
/// 只需唯一+稳定+无含义。熵源不可用 → panic（同 [`generate_vkey_secret`]）。
pub fn generate_vkey_id() -> String {
    generate_prefixed_id("vk_")
}

/// RBAC Step 2c：break-glass 请求 id（`bg_` + 22×base62）。同 vkey id 纪律——不透明、无业务语义、稳定唯一
/// （编进可变属性必与真相漂移，见上）；供审计 target 引用一个审批生命周期。
pub fn generate_break_glass_id() -> String {
    generate_prefixed_id("bg_")
}

/// 企业 P1（契约 D3，Q1 签认）：join code 明文 = `jc_`（join code）+ 64 hex（256-bit）。
/// 复用 [`generate_prefixed_secret`]（32 字节 CSPRNG）——原计划文里「jc_+32hex/128-bit」不是
/// 该生成器的行为，契约已按实际实现定为 64 hex。
pub fn generate_join_code_secret() -> String {
    generate_prefixed_secret("jc_")
}

/// 企业 P1：join code 不透明 id（`jcode_` + 22×base62）。同 vkey id 纪律——无业务语义、
/// 稳定唯一；展示/吊销用它，绝不把 code 本体或组织结构编进 id。
pub fn generate_join_code_id() -> String {
    generate_prefixed_id("jcode_")
}

/// 生成 `<prefix>` + [`VKEY_ID_RAND_LEN`]×base62 的不透明随机 id（拒绝采样消除 `% 62` 取模偏置；熵源
/// 不可用 → panic，宁可不签发也不出弱 id）。vkey/break-glass/genmedia 产物等内部主键共用。
pub(crate) fn generate_prefixed_id(prefix: &str) -> String {
    let mut id = String::with_capacity(prefix.len() + VKEY_ID_RAND_LEN);
    id.push_str(prefix);
    let mut buf = [0u8; 32];
    let mut filled = 0;
    while filled < VKEY_ID_RAND_LEN {
        getrandom::getrandom(&mut buf).expect("OS CSPRNG 不可用,拒绝签发弱 id");
        for &b in &buf {
            if filled >= VKEY_ID_RAND_LEN {
                break;
            }
            // 拒绝采样:仅接受 < 248（62×4）的字节,消除 `% 62` 的取模偏置。
            if b < 248 {
                id.push(VKEY_ID_ALPHABET[(b % 62) as usize] as char);
                filled += 1;
            }
        }
    }
    id
}

/// 某租户的组织树快照（一次读出 org + 三层子结构）。
pub struct TenantTree {
    /// 租户根（`None` = 该 org 不存在,但仍可能有历史子行——隔离读不臆造）。
    pub org: Option<Organization>,
    pub teams: Vec<Team>,
    pub projects: Vec<Project>,
    /// VirtualKey 列表 —— **绝不含 `key_hash`**（由 handler 映射 DTO 时剔除）。
    pub vkeys: Vec<VirtualKey>,
}

/// 一条预算 + 其窗口内**实算已用**（`spent` 由账本 `SUM(cost)` 算,非 `budget.used` 列——
/// 后者非真源；P2b.2 预算闸读时聚合账本）。`spent` 已转 `String`（精确货币,避免 gateway 引 rust_decimal）。
pub struct BudgetStatus {
    pub budget: Budget,
    /// 当前重置窗口内已用额度（账本聚合,Decimal 转串）。
    pub spent: String,
}

/// 租户治理读 + 写抽象（gateway 经 `dyn` 注入；离线可 mock）。读方法收 `org` 强制行级隔离；
/// 写方法的 `org_id`/层级一律取自作用域 + `EXISTS` 守（OrgScope 收口），`actor` 由 handler 传入落审计。
#[async_trait]
pub trait TenantAdmin: Send + Sync {
    /// 列**全部**企业租户（root；admin 控制台用量页多选组织用）。仅 id/name,不触租户数据。
    async fn list_orgs(&self) -> Result<Vec<Organization>, TenancyError>;

    /// 读某租户的组织树（org + teams + projects + vkeys）。
    async fn tree(&self, org: &OrgId) -> Result<TenantTree, TenancyError>;

    /// 读某租户的分层预算 + 每条的窗口内实算已用（org/team/project/vkey 四层）。
    async fn budgets(&self, org: &OrgId) -> Result<Vec<BudgetStatus>, TenancyError>;

    // ---- 写侧（P3 CRUD）：建租户结构（org→team→project）。每个写**幂等性由库唯一约束守**；----
    // ---- team/project 的审计在 OrgScope 同事务落（org-scoped）;org 创建为根级,审计由 handler 全局落。----

    /// 建租户根（根级；返回已建 [`Organization`]）。
    async fn create_org(&self, id: &str, name: &str) -> Result<Organization, TenancyError>;

    /// 在某租户下建部门（`org_id` 取自作用域;**同事务**落 `team.create` 审计）。
    async fn create_team(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<Team, TenancyError>;

    /// 在某租户某部门下建项目（`team` 必须同属本租户,`EXISTS` 守;**同事务**落 `project.create` 审计）。
    async fn create_project(
        &self,
        org: &OrgId,
        id: &str,
        team: &str,
        name: &str,
        actor: &str,
    ) -> Result<Project, TenancyError>;

    // ---- 写侧（改名）：name 是展示字段可改;id（slug）是主键/归因键不可改,填错只能删重建。----

    /// 改租户名（根级）。不存在 → `None`;审计由 handler 全局落 `org.rename`（同 create_org 口径）。
    async fn rename_org(&self, id: &str, name: &str) -> Result<Option<Organization>, TenancyError>;

    /// 删租户根（根级，**不可逆**）。PG 外键 `ON DELETE CASCADE` 连带清子层级与治理行
    /// （team/project/vkey/budget/budget_alert/inference_usage/org_admin_credential/break_glass）；
    /// `audit_log` 无 FK 故审计留痕。返回是否删到行（`false` = org 不存在）。CH/S3 留存内容 + 配置文件
    /// per-org 行清理 + 鉴权缓存失效由 gateway handler 编排（跨存储、非本层职责），审计 `org.delete`
    /// 由 handler **全局**落（平台级销毁租户动作，org 已亡 org 维审计页无处可看）。
    async fn delete_org(&self, id: &str) -> Result<bool, TenancyError>;

    /// 改部门名。他租户/不存在 → `false`（404）;命中**同事务**落 `team.rename` 审计。
    async fn rename_team(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<bool, TenancyError>;

    /// 改项目名。他租户/不存在 → `false`（404）;命中**同事务**落 `project.rename` 审计。
    async fn rename_project(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<bool, TenancyError>;

    /// 签发虚拟 Key：**服务端铸造不透明 id**（[`generate_vkey_id`]）→ 生成明文 → `hash_key` → 落库
    /// （仅存 hash）。返回 `(VirtualKey 元数据, 明文)`——**明文只在此返回一次**,调用方须立即交给用户、
    /// 绝不再存。id 由服务端生成（调用方不可指定,避免把业务语义编进不可变主键）;`(project, team)`
    /// 须同属本租户（EXISTS 守）。
    async fn create_vkey(
        &self,
        org: &OrgId,
        team: &str,
        project: &str,
        allowed_models: &[String],
        label: &str,
        actor: &str,
    ) -> Result<(VirtualKey, String), TenancyError>;

    // ---- 企业 P1（plan W4/W5/W6，契约 D3-D6）：join code / org profile / 外部审计事件 ----

    /// 签发 join code：服务端铸造不透明 id（[`generate_join_code_id`]）+ 生成明文
    ///（[`generate_join_code_secret`]，`jc_`+64hex）→ `hash_key` → 落库（仅存 hash）。
    /// 返回 `(code 元数据, 明文)`——**明文只此返回一次**，列表接口永不回 code/hash。
    /// `expires_in_secs` ∈ [3600, 7776000] 由 handler 校验；`(project, team)` 须同属本租户。
    #[allow(clippy::too_many_arguments)] // org+team+project+白名单+label+有效期+actor+self。
    async fn create_join_code(
        &self,
        org: &OrgId,
        team: &str,
        project: &str,
        allowed_models: &[String],
        label: &str,
        expires_in_secs: i64,
        actor: &str,
    ) -> Result<(JoinCode, String), TenancyError>;

    /// 列本 org 全部 join code（元数据视图 [`JoinCode`]——无明文/hash 列；状态由时间列计算）。
    async fn list_join_codes(&self, org: &OrgId) -> Result<Vec<JoinCode>, TenancyError>;

    /// 吊销 join code（幂等：命中未吊销行 → `true` + 同事务审计；他租户/不存在 → `false`）。
    /// ⚠️ 契约 D4：吊销**不停用**该 code 已兑换出的 vkey——孤儿席位须显式停用。
    async fn revoke_join_code(
        &self,
        org: &OrgId,
        id: &str,
        actor: &str,
    ) -> Result<bool, TenancyError>;

    /// 事务内兑换（契约 D4 核心）：按明文 code 的 hash 一次性条件消费 + 插席位 vkey
    ///（白名单/层级全取自 code 行）+ 同事务审计，整提交或整回滚。
    /// **不走 [`Self::create_vkey`]**——那会自行 commit，套不进兑换事务（plan W4 缺口修正）。
    /// 返回 `(code 元数据, 新席位 vkey, vkey 明文)`——明文只此一次。
    async fn redeem_join_code(
        &self,
        code: &str,
    ) -> Result<(JoinCode, VirtualKey, String), JoinRedeemError>;

    /// 取 org 自定义策略档案行；无 → `None`（读侧回逻辑默认 revision=1，不入库，契约 D5）。
    async fn get_org_profile(&self, org: &OrgId) -> Result<Option<OrgProfileRow>, TenancyError>;

    /// 整份替换策略档案：revision 单调（首 PUT=2 起）、`expected_revision` 乐观锁（409
    /// revision_conflict）、单事务审计。`document_json` 为已过校验器的正文 JSON 文本。
    async fn put_org_profile(
        &self,
        org: &OrgId,
        document_json: &str,
        expected_revision: Option<i64>,
        actor: &str,
    ) -> Result<OrgProfileRow, ProfilePutError>;

    /// 外部审计事件批量摄取（契约 D6）：单事务；seq-hash 去重后返回 `(accepted, duplicates)`
    ///（和 == 输入条数）。DB 故障 → `Err`（handler 503，绝不回成功确认）。
    async fn ingest_external_events(
        &self,
        org: &OrgId,
        events: &[NewExternalEvent],
    ) -> Result<(u64, u64), TenancyError>;

    /// 停用 / 恢复虚拟 Key（治理）。他租户行影响 0 行 → `false`;命中**同事务**落 vkey.disable/enable 审计。
    async fn set_vkey_disabled(
        &self,
        org: &OrgId,
        id: &str,
        disabled: bool,
        actor: &str,
    ) -> Result<bool, TenancyError>;

    /// 更新虚拟 Key 的部门 / 项目 / 模型白名单 / 名称（治理）。`(project, team)` 须同属本租户。
    /// 本租户无此 key → `None`（404）;目标层级跨租户 → [`TenancyError::CrossTenant`]（409）;
    /// 命中**同事务**落 `vkey.update` 审计。`key_hash`/`disabled` 不变。
    #[allow(clippy::too_many_arguments)] // org+id+team+project+白名单+名称+actor+self。
    async fn update_vkey(
        &self,
        org: &OrgId,
        id: &str,
        team: &str,
        project: &str,
        allowed_models: &[String],
        label: &str,
        actor: &str,
    ) -> Result<Option<VirtualKey>, TenancyError>;

    /// 设置 / 更新一条分层预算（幂等 upsert,id 由 `(org,scope,scope_id)` 派生）。返回 budget id。
    /// 货币精度用 [`Decimal`]（禁 float）;阈值是 amount 的占比(0..1)。
    #[allow(clippy::too_many_arguments)] // 预算 6 字段 + org + self;镜像 OrgScope::upsert_budget 参数面。
    async fn set_budget(
        &self,
        org: &OrgId,
        scope: BudgetScope,
        scope_id: &str,
        amount: Decimal,
        soft: Option<Decimal>,
        hard: Option<Decimal>,
        window: ResetWindow,
    ) -> Result<String, TenancyError>;

    /// 删除一条分层预算（org 作用域）。`id` = `set_budget` 返回 / `GET /admin/budgets/{org}` 列出的 budget id。
    /// 命中删除 → `true`；他租户 / 不存在 → `false`（handler 映射 404）。关联告警经 `ON DELETE CASCADE` 清理。
    async fn delete_budget(&self, org: &OrgId, id: &str) -> Result<bool, TenancyError>;

    // ---- 租户管理凭证（RBAC Step 2a，ADR 0015 D3）：签发 / 列出 / 吊销绑 `(org,角色)` 的客户公司账户。----

    /// 签发一条**租户管理凭证**：**服务端铸造不透明 id** + 生成明文（`mk_…`,管理凭证前缀,区别于 vkey
    /// 的 `sk_`）→ `hash_key` → 落库（仅存
    /// hash）。返回 `(凭证元数据, 明文)`——**明文只此返回一次**。`role` 须为租户侧功能角色（库层 CHECK 兜底）。
    /// **同事务**落 `admin_cred.create` 审计。
    async fn create_admin_credential(
        &self,
        org: &OrgId,
        role: &str,
        label: &str,
        actor: &str,
    ) -> Result<(OrgAdminCredential, String), TenancyError>;

    /// 列某租户全部管理凭证（**绝不含 `key_hash`** —— 由 handler 映射 DTO 时剔除）。
    async fn list_admin_credentials(
        &self,
        org: &OrgId,
    ) -> Result<Vec<OrgAdminCredential>, TenancyError>;

    /// 取某租户一条管理凭证的**角色**（org 作用域；他租户/不存在 → `None`；**绝不含 hash/明文**）。
    /// 供吊销前的角色守卫用（RBAC Step 2b：租户 Owner 不可吊销 owner 凭证，与签发对称）。
    async fn admin_credential_role(
        &self,
        org: &OrgId,
        id: &str,
    ) -> Result<Option<String>, TenancyError>;

    /// 吊销（删除）某租户一条管理凭证。他租户/不存在 → `false`（404）；命中**同事务**落 `admin_cred.delete`
    /// 审计。删除后须由 handler 即时失效凭证解析缓存（撤销零传播延迟）。
    async fn delete_admin_credential(
        &self,
        org: &OrgId,
        id: &str,
        actor: &str,
    ) -> Result<bool, TenancyError>;

    // ── RBAC Step 2c：break-glass 内容读取审批（ADR 0015 D6，consent flow）──

    /// 平台发起 break-glass 内容读取请求（pending）。`ttl_seconds` 是审批后窗口时长。同事务落审计。
    async fn create_break_glass_request(
        &self,
        org: &OrgId,
        reason: &str,
        requested_by: &str,
        ttl_seconds: i32,
    ) -> Result<BreakGlassRequest, TenancyError>;

    /// 列某租户全部 break-glass 请求（最近优先）。
    async fn list_break_glass_requests(
        &self,
        org: &OrgId,
    ) -> Result<Vec<BreakGlassRequest>, TenancyError>;

    /// 取某租户一条 break-glass 请求（org 作用域；不存在 → `None`）。
    async fn get_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
    ) -> Result<Option<BreakGlassRequest>, TenancyError>;

    /// 租户 Owner 审批/拒绝一个 **pending** 请求（approve=true→approved+开窗，false→denied）。
    /// 非 pending/不存在 → `None`。同事务落审计。
    async fn decide_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
        approve: bool,
        approver: &str,
    ) -> Result<Option<BreakGlassRequest>, TenancyError>;

    /// 提前吊销一个 pending/approved 请求。命中 → `true`（404 否）。同事务落审计。
    async fn revoke_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
        actor: &str,
    ) -> Result<bool, TenancyError>;

    /// 某 org 是否有 active break-glass 窗口（approved 且未过期）。授权热路径（平台读本 org 内容前查）。
    async fn has_active_break_glass(&self, org: &OrgId) -> Result<bool, TenancyError>;

    /// 校验 presented 是否为某 org 的 **active**（approved 且未过期）break-glass 颁发 key（migration 0015）。
    /// 命中 → `Some(requested_by)`（供审计「谁破窗」）；否则 `None`。**取代静态 content-read token** 作内容读凭证校验。
    async fn validate_break_glass_key(
        &self,
        org: &OrgId,
        presented: &str,
    ) -> Result<Option<String>, TenancyError>;

    /// reaper（D6「到期自动回收」）：把所有过期 approved 窗口标 expired（**跨租户**）。返回回收条数。
    async fn expire_stale_break_glass(&self) -> Result<u64, TenancyError>;
}

/// 生产实现：持 [`TenantStore`]，按 org 降为 `OrgScope` 委派（隔离收口仍在 tenancy）。
pub struct DbTenantAdmin {
    store: TenantStore,
}

impl DbTenantAdmin {
    pub fn new(store: TenantStore) -> Self {
        Self { store }
    }
}

#[async_trait]
impl TenantAdmin for DbTenantAdmin {
    async fn list_orgs(&self) -> Result<Vec<Organization>, TenancyError> {
        self.store.list_organizations().await
    }

    async fn tree(&self, org: &OrgId) -> Result<TenantTree, TenancyError> {
        // org 根经根句柄查（`get_org` 不带 org 过滤——它本就是按 id 取单租户）；
        // 子层级一律经 `OrgScope` 强制 `WHERE org_id`，调用方无从读他租户。
        let organization = self.store.get_org(org).await?;
        let scope = self.store.scope(org.clone());
        let teams = scope.list_teams().await?;
        let projects = scope.list_projects().await?;
        let vkeys = scope.list_virtual_keys().await?;
        Ok(TenantTree {
            org: organization,
            teams,
            projects,
            vkeys,
        })
    }

    async fn budgets(&self, org: &OrgId) -> Result<Vec<BudgetStatus>, TenancyError> {
        let scope = self.store.scope(org.clone());
        let rows = scope.list_budgets().await?;
        let mut out = Vec::with_capacity(rows.len());
        for b in rows {
            // scope_level/reset_window 是库内规范串 → 枚举（未知串保守:scope=None 跳过算用、window=None 全历史）。
            let window = ResetWindow::from_db(b.reset_window.as_deref());
            let spent = match BudgetScope::from_db_str(&b.scope_level) {
                // 币种取预算闸默认 cny（账本单币种;Budget 无 currency 列,与 P2b.2 enforcer 口径一致）。
                Some(bscope) => scope
                    .spent_in_window(bscope, &b.scope_id, window, "cny")
                    .await?
                    .to_string(),
                None => "0".to_string(),
            };
            out.push(BudgetStatus { budget: b, spent });
        }
        Ok(out)
    }

    async fn create_org(&self, id: &str, name: &str) -> Result<Organization, TenancyError> {
        self.store.create_org(&OrgId(id.to_string()), name).await
    }

    async fn create_team(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<Team, TenancyError> {
        self.store
            .scope(org.clone())
            .create_team(&TeamId(id.to_string()), name, actor)
            .await
    }

    async fn create_project(
        &self,
        org: &OrgId,
        id: &str,
        team: &str,
        name: &str,
        actor: &str,
    ) -> Result<Project, TenancyError> {
        self.store
            .scope(org.clone())
            .create_project(
                &ProjectId(id.to_string()),
                &TeamId(team.to_string()),
                name,
                actor,
            )
            .await
    }

    async fn rename_org(&self, id: &str, name: &str) -> Result<Option<Organization>, TenancyError> {
        self.store.rename_org(&OrgId(id.to_string()), name).await
    }

    async fn delete_org(&self, id: &str) -> Result<bool, TenancyError> {
        self.store.delete_org(&OrgId(id.to_string())).await
    }

    async fn rename_team(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<bool, TenancyError> {
        self.store
            .scope(org.clone())
            .rename_team(&TeamId(id.to_string()), name, actor)
            .await
    }

    async fn rename_project(
        &self,
        org: &OrgId,
        id: &str,
        name: &str,
        actor: &str,
    ) -> Result<bool, TenancyError> {
        self.store
            .scope(org.clone())
            .rename_project(&ProjectId(id.to_string()), name, actor)
            .await
    }

    async fn create_vkey(
        &self,
        org: &OrgId,
        team: &str,
        project: &str,
        allowed_models: &[String],
        label: &str,
        actor: &str,
    ) -> Result<(VirtualKey, String), TenancyError> {
        // id 服务端铸造（不透明、无业务语义）;明文只此生成、只此返回一次;落库仅存 hash（绝不存明文）。
        let id = generate_vkey_id();
        let secret = generate_vkey_secret();
        let key_hash = hash_key(&secret);
        let vk = self
            .store
            .scope(org.clone())
            .create_virtual_key(
                &VirtualKeyId(id),
                &TeamId(team.to_string()),
                &ProjectId(project.to_string()),
                &key_hash,
                allowed_models,
                label,
                actor,
            )
            .await?;
        Ok((vk, secret))
    }

    #[allow(clippy::too_many_arguments)] // org+team+project+白名单+label+有效期+actor+self。
    async fn create_join_code(
        &self,
        org: &OrgId,
        team: &str,
        project: &str,
        allowed_models: &[String],
        label: &str,
        expires_in_secs: i64,
        actor: &str,
    ) -> Result<(JoinCode, String), TenancyError> {
        // id 服务端铸造（`jcode_` 不透明）；明文只此生成、只此返回一次；落库仅存 hash。
        let id = generate_join_code_id();
        let secret = generate_join_code_secret();
        let code_hash = hash_key(&secret);
        let code = self
            .store
            .scope(org.clone())
            .create_join_code(
                &id,
                &TeamId(team.to_string()),
                &ProjectId(project.to_string()),
                &code_hash,
                allowed_models,
                label,
                expires_in_secs,
                actor,
            )
            .await?;
        Ok((code, secret))
    }

    async fn list_join_codes(&self, org: &OrgId) -> Result<Vec<JoinCode>, TenancyError> {
        self.store.scope(org.clone()).list_join_codes().await
    }

    async fn revoke_join_code(
        &self,
        org: &OrgId,
        id: &str,
        actor: &str,
    ) -> Result<bool, TenancyError> {
        self.store
            .scope(org.clone())
            .revoke_join_code(id, actor)
            .await
    }

    async fn redeem_join_code(
        &self,
        code: &str,
    ) -> Result<(JoinCode, VirtualKey, String), JoinRedeemError> {
        // 席位 vkey 的 id/明文同签发纪律：服务端铸造、明文只此一次、落库仅存 hash。
        // 一次性检查+消费在 store 的单个事务内（含 vkey INSERT 与审计），见 TenantStore::redeem_join_code。
        let secret = generate_vkey_secret();
        let key_hash = hash_key(&secret);
        let id = generate_vkey_id();
        let (code, vk) = self
            .store
            .redeem_join_code(&hash_key(code), &VirtualKeyId(id), &key_hash)
            .await?;
        Ok((code, vk, secret))
    }

    async fn get_org_profile(&self, org: &OrgId) -> Result<Option<OrgProfileRow>, TenancyError> {
        self.store.scope(org.clone()).get_org_profile().await
    }

    async fn put_org_profile(
        &self,
        org: &OrgId,
        document_json: &str,
        expected_revision: Option<i64>,
        actor: &str,
    ) -> Result<OrgProfileRow, ProfilePutError> {
        self.store
            .scope(org.clone())
            .put_org_profile(document_json, expected_revision, actor)
            .await
    }

    async fn ingest_external_events(
        &self,
        org: &OrgId,
        events: &[NewExternalEvent],
    ) -> Result<(u64, u64), TenancyError> {
        self.store
            .scope(org.clone())
            .insert_external_events(events)
            .await
            .map_err(TenancyError::Db)
    }

    async fn set_vkey_disabled(
        &self,
        org: &OrgId,
        id: &str,
        disabled: bool,
        actor: &str,
    ) -> Result<bool, TenancyError> {
        self.store
            .scope(org.clone())
            .set_virtual_key_disabled(&VirtualKeyId(id.to_string()), disabled, actor)
            .await
    }

    #[allow(clippy::too_many_arguments)] // org+id+team+project+白名单+名称+actor+self。
    async fn update_vkey(
        &self,
        org: &OrgId,
        id: &str,
        team: &str,
        project: &str,
        allowed_models: &[String],
        label: &str,
        actor: &str,
    ) -> Result<Option<VirtualKey>, TenancyError> {
        self.store
            .scope(org.clone())
            .update_virtual_key(
                &VirtualKeyId(id.to_string()),
                &TeamId(team.to_string()),
                &ProjectId(project.to_string()),
                allowed_models,
                label,
                actor,
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_budget(
        &self,
        org: &OrgId,
        scope: BudgetScope,
        scope_id: &str,
        amount: Decimal,
        soft: Option<Decimal>,
        hard: Option<Decimal>,
        window: ResetWindow,
    ) -> Result<String, TenancyError> {
        let s = self.store.scope(org.clone());
        s.check_budget_sum_constraints(scope, scope_id, amount)
            .await?;
        s.upsert_budget(scope, scope_id, amount, soft, hard, window)
            .await
    }

    async fn delete_budget(&self, org: &OrgId, id: &str) -> Result<bool, TenancyError> {
        self.store.scope(org.clone()).delete_budget(id).await
    }

    async fn create_admin_credential(
        &self,
        org: &OrgId,
        role: &str,
        label: &str,
        actor: &str,
    ) -> Result<(OrgAdminCredential, String), TenancyError> {
        // id 服务端铸造（不透明）;明文（mk_…）只此生成、只此返回一次;落库仅存 hash（绝不存明文）。
        // id 复用 vkey 同款铸造原语（同为不透明高熵主键）;secret 用 `mk_` 前缀**区别于 vkey 的 `sk_`**
        // （管理凭证 vs 调模型 key,绝不混用,见 [`generate_admin_credential_secret`]）。
        let id = generate_vkey_id();
        let secret = generate_admin_credential_secret();
        let key_hash = hash_key(&secret);
        let cred = self
            .store
            .scope(org.clone())
            .create_admin_credential(&id, role, label, &key_hash, actor)
            .await?;
        Ok((cred, secret))
    }

    async fn list_admin_credentials(
        &self,
        org: &OrgId,
    ) -> Result<Vec<OrgAdminCredential>, TenancyError> {
        self.store.scope(org.clone()).list_admin_credentials().await
    }

    async fn admin_credential_role(
        &self,
        org: &OrgId,
        id: &str,
    ) -> Result<Option<String>, TenancyError> {
        self.store
            .scope(org.clone())
            .admin_credential_role(id)
            .await
    }

    async fn delete_admin_credential(
        &self,
        org: &OrgId,
        id: &str,
        actor: &str,
    ) -> Result<bool, TenancyError> {
        self.store
            .scope(org.clone())
            .delete_admin_credential(id, actor)
            .await
    }

    // ── RBAC Step 2c：break-glass 内容读取审批（委派 OrgScope；reaper 走 store 全局）──

    async fn create_break_glass_request(
        &self,
        org: &OrgId,
        reason: &str,
        requested_by: &str,
        ttl_seconds: i32,
    ) -> Result<BreakGlassRequest, TenancyError> {
        let id = generate_break_glass_id();
        self.store
            .scope(org.clone())
            .create_break_glass_request(&id, reason, requested_by, ttl_seconds)
            .await
    }

    async fn list_break_glass_requests(
        &self,
        org: &OrgId,
    ) -> Result<Vec<BreakGlassRequest>, TenancyError> {
        self.store
            .scope(org.clone())
            .list_break_glass_requests()
            .await
    }

    async fn get_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
    ) -> Result<Option<BreakGlassRequest>, TenancyError> {
        self.store
            .scope(org.clone())
            .get_break_glass_request(id)
            .await
    }

    async fn decide_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
        approve: bool,
        approver: &str,
    ) -> Result<Option<BreakGlassRequest>, TenancyError> {
        // 审批即铸一把短命 break-glass key（migration 0015）：明文供原请求者取回、hash 落库供校验；拒绝不铸。
        let key = approve.then(generate_break_glass_key);
        let key_hash = key.as_deref().map(fflocore_tenancy::hash::hash_key);
        self.store
            .scope(org.clone())
            .decide_break_glass_request(id, approve, approver, key_hash.as_deref(), key.as_deref())
            .await
    }

    async fn validate_break_glass_key(
        &self,
        org: &OrgId,
        presented: &str,
    ) -> Result<Option<String>, TenancyError> {
        // 按 hash 命中本 org 的 active 窗口（approved 且未过期）→ 返回 requested_by（供审计「谁破窗」）。
        let hash = fflocore_tenancy::hash::hash_key(presented);
        Ok(self
            .store
            .scope(org.clone())
            .find_active_break_glass_by_key_hash(&hash)
            .await?
            .map(|r| r.requested_by))
    }

    async fn revoke_break_glass_request(
        &self,
        org: &OrgId,
        id: &str,
        actor: &str,
    ) -> Result<bool, TenancyError> {
        self.store
            .scope(org.clone())
            .revoke_break_glass_request(id, actor)
            .await
    }

    async fn has_active_break_glass(&self, org: &OrgId) -> Result<bool, TenancyError> {
        self.store.scope(org.clone()).has_active_break_glass().await
    }

    async fn expire_stale_break_glass(&self) -> Result<u64, TenancyError> {
        self.store.expire_stale_break_glass().await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        VKEY_ID_ALPHABET, VKEY_ID_RAND_LEN, generate_admin_credential_secret, generate_vkey_id,
        generate_vkey_secret,
    };

    #[test]
    fn vkey_secret_format_and_uniqueness() {
        let a = generate_vkey_secret();
        let b = generate_vkey_secret();
        assert!(a.starts_with("sk_"), "前缀 sk_（secret key 语义）: {a}");
        assert_eq!(a.len(), 3 + 64, "sk_ + 32 字节 hex(64)");
        assert!(
            a[3..].chars().all(|c| c.is_ascii_hexdigit()),
            "正文应全 hex: {a}"
        );
        assert_ne!(a, b, "两次签发应不同（CSPRNG）");
    }

    #[test]
    fn admin_credential_secret_uses_mk_prefix_distinct_from_vkey() {
        let a = generate_admin_credential_secret();
        let b = generate_admin_credential_secret();
        // 管理凭证用 `mk_`（management key）前缀,**刻意区别于 vkey 的 `sk_`**——避免登录凭证与调模型 key 混淆。
        assert!(a.starts_with("mk_"), "前缀 mk_（management key 语义）: {a}");
        assert!(!a.starts_with("sk_"), "绝不可撞 vkey 的 sk_ 前缀: {a}");
        assert_eq!(a.len(), 3 + 64, "mk_ + 32 字节 hex(64)");
        assert!(
            a[3..].chars().all(|c| c.is_ascii_hexdigit()),
            "正文应全 hex: {a}"
        );
        assert_ne!(a, b, "两次签发应不同（CSPRNG）");
    }

    #[test]
    fn vkey_id_is_opaque_base62_and_unique() {
        let a = generate_vkey_id();
        let b = generate_vkey_id();
        assert!(a.starts_with("vk_"), "前缀 vk_: {a}");
        assert_eq!(
            a.len(),
            3 + VKEY_ID_RAND_LEN,
            "vk_ + {VKEY_ID_RAND_LEN} base62"
        );
        assert!(
            a[3..].bytes().all(|c| VKEY_ID_ALPHABET.contains(&c)),
            "正文应全 base62（0-9A-Za-z）: {a}"
        );
        assert_ne!(a, b, "两次铸造应不同（CSPRNG）");
    }
}

//! 租户持久化访问层 —— [`TenantStore`]（根句柄）+ [`OrgScope`]（行级隔离单一收口）。
//!
//! ⚙️ 查询用 sqlx **运行时 API**（`query` / `query_as`）而非 `query!` 宏：本机无需 Postgres 即可
//! `cargo check / clippy / test` 全程离线绿。ADR 0001 D2 的 `query!` + `.sqlx` 编译期 SQL 校验俟本地
//! PG 起栈后机械升级（见 docs/adr/0001-data-stack-postgres-sqlx-redis.md §5）。
//!
//! **SQL 注入红线**：用户值一律 `.bind(...)` 绑定参数，绝不 `format!` 拼 SQL。

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

use fflocore_types::{OrgId, ProjectId, TeamId, VirtualKeyId};

use crate::TenancyError;
use crate::model::{
    BreakGlassRequest, GenerationJob, JoinCode, NewExternalEvent, NewGenerationJob,
    OrgAdminCredential, OrgProfileRow, Organization, Project, Team, VirtualKey,
};

type Result<T> = std::result::Result<T, TenancyError>;

/// join code 兑换失败分类（契约 D3 错误闭集的服务端判定面；判定序 **revoked → used → expired**）。
/// 兑换是单事务条件消费——任一 `Err` 返回时事务已回滚，**code 必然未被消费**。
#[derive(Debug, thiserror::Error)]
pub enum JoinRedeemError {
    /// hash 未命中（→ 401 join_code_invalid）。
    #[error("join code 未命中")]
    Invalid,
    /// 已吊销（→ 403 join_code_revoked）。
    #[error("join code 已吊销")]
    Revoked,
    /// 已兑换（→ 409 join_code_used）。
    #[error("join code 已兑换")]
    Used,
    /// 已过期（→ 410 join_code_expired；服务端时钟 `now() >= expires_at`）。
    #[error("join code 已过期")]
    Expired,
    /// code 指向的层级已失效（签发后 team/project 被删、或不属同 org）——事务回滚、code 未消费；
    /// 该码已不可用，管理员应重签（客户端按 503 backend_error 处理）。
    #[error("join code 指向的部门/项目已失效: {0}")]
    CrossTenant(String),
    #[error("数据库错误: {0}")]
    Db(#[from] sqlx::Error),
}

/// org_profile PUT 失败（契约 D5）：仅乐观锁冲突与 DB 错误两类。
#[derive(Debug, thiserror::Error)]
pub enum ProfilePutError {
    /// `expected_revision` 不符（→ 409 revision_conflict）。`current` = 服务端当前 revision
    ///（`None` = 仍无自定义行、处于逻辑默认 revision 1）。
    #[error("revision 冲突")]
    Conflict { current: Option<i64> },
    #[error("数据库错误: {0}")]
    Db(#[from] sqlx::Error),
}

/// sqlx 错误是否为唯一索引违反（23505）——并发首 PUT 竞争的兜底判别。
fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.is_unique_violation())
}

/// P2b.5 审计检索过滤器（按 actor / action / target 维度，任一 `None` = 不过滤该维）。
#[derive(Default)]
pub struct AuditFilter {
    pub actor: Option<String>,
    pub action: Option<String>,
    pub target: Option<String>,
}

/// 租户持久化**根句柄**。持 [`PgPool`]；**根级**操作（建租户、按 `key_hash` 全局解析 VirtualKey）在此，
/// 一旦进入某租户即 [`scope`](Self::scope) 降为 [`OrgScope`]，此后所有读写强制 `WHERE org_id`。
#[derive(Clone)]
pub struct TenantStore {
    pool: PgPool,
}

impl TenantStore {
    /// 以既有连接池构造（连接池生命周期由调用方管理；可 `clone` 进 axum state）。
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 以 `DATABASE_URL` 建**惰性**连接池并装配（P2a.2 网关 bootstrap 用）。
    ///
    /// `connect_lazy`：不在构造时触网，首次查询才真正连库 —— 网关启动不被 DB 可达性阻塞（与 L4 内核
    /// 「构建失败不致命」同款韧性）。仅当 URL **形态非法**才在此报错（配了租户库就必须可解析，fail-fast）；
    /// 库不可达的运行期故障留给查询期暴露（鉴权侧据此 fail-closed 503，绝不静默放行）。
    ///
    /// `max_connections` 默认 16（可经 `FFLOCORE_PG_MAX_CONNECTIONS` / `PANTHEON_PG_MAX_CONNECTIONS` 覆盖），
    /// `acquire_timeout` 5s（审计 R7/F14）：sqlx 默认 30s——PG 慢时每个等连接的调用方（鉴权 / 计量 /
    /// 预算）挂满 30s 且持有载荷，detached 任务随请求率无界堆积；收紧让故障快速暴露（鉴权侧
    /// fail-closed 503、sink 侧写失败打点丢弃，皆有界）。
    pub fn connect_lazy(database_url: &str) -> Result<Self> {
        let max_conns = std::env::var("FFLOCORE_PG_MAX_CONNECTIONS")
            .or_else(|_| std::env::var("PANTHEON_PG_MAX_CONNECTIONS"))
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(16);
        let pool = PgPoolOptions::new()
            .max_connections(max_conns)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_lazy(database_url)?;
        Ok(Self::new(pool))
    }

    /// 应用内嵌迁移（`migrations/`，编译期嵌入二进制；幂等：已应用的版本自动跳过）。
    pub async fn migrate(&self) -> Result<()> {
        sqlx::migrate!().run(&self.pool).await?;
        Ok(())
    }

    /// 轻量连通性探针（`SELECT 1`，走连接池的 5s acquire 超时）。启动期用于区分「PG 不可达」（暂态连接
    /// 错 → [`TenancyError::is_transient`] 为真、可降级自愈）与迁移/schema 错（跑 [`migrate`](Self::migrate)
    /// 才暴露、确定性失败 → fail-fast）。惰性连接池首次真连即在此发生（F0/P0-4）。
    pub async fn ping(&self) -> Result<()> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    /// 建企业租户（根操作）。`id` = [`OrgId`] slug。
    pub async fn create_org(&self, id: &OrgId, name: &str) -> Result<Organization> {
        let org = sqlx::query_as::<_, Organization>(
            "INSERT INTO organization (id, name) VALUES ($1, $2) RETURNING *",
        )
        .bind(&id.0)
        .bind(name)
        .fetch_one(&self.pool)
        .await?;
        Ok(org)
    }

    /// 按 id 取租户（根操作；admin 用）。
    pub async fn get_org(&self, id: &OrgId) -> Result<Option<Organization>> {
        let org = sqlx::query_as::<_, Organization>("SELECT * FROM organization WHERE id = $1")
            .bind(&id.0)
            .fetch_optional(&self.pool)
            .await?;
        Ok(org)
    }

    /// 删租户（根操作；CASCADE 连带清子层级与治理行）。返回是否删到行。
    pub async fn delete_org(&self, id: &OrgId) -> Result<bool> {
        let r = sqlx::query("DELETE FROM organization WHERE id = $1")
            .bind(&id.0)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// 改租户名（根操作）；不存在 → `None`。name 是展示字段可改,id（slug）是主键不可改。
    /// 根级写无 org-scoped 审计,`org.rename` 由 gateway handler 全局落（同 `create_org` 口径）。
    pub async fn rename_org(&self, id: &OrgId, name: &str) -> Result<Option<Organization>> {
        let org = sqlx::query_as::<_, Organization>(
            "UPDATE organization SET name = $2, updated_at = now() WHERE id = $1 RETURNING *",
        )
        .bind(&id.0)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?;
        Ok(org)
    }

    /// 列**全部**企业租户（根操作；admin 控制台用量页多选用）。跨租户枚举，故在 `TenantStore` 而非
    /// [`OrgScope`]（后者每查强制 `WHERE org_id`）—— 与 [`find_virtual_key_by_hash`] 同属「确立 org 上下文
    /// 之前」的少数不带 org_id 的查询。仅返回 id/name/created_at，不触任何租户数据/密钥。
    pub async fn list_organizations(&self) -> Result<Vec<Organization>> {
        let orgs = sqlx::query_as::<_, Organization>("SELECT * FROM organization ORDER BY id")
            .fetch_all(&self.pool)
            .await?;
        Ok(orgs)
    }

    /// **鉴权入口**（P2a.2 消费）：按 `key_hash` 全局解析 VirtualKey —— 这是**唯一不带 org_id** 的查询，
    /// 因为此刻 org 上下文尚未建立，正由本次解析**确立**（返回行携带 org_id）。停用键照常返回，
    /// 由上层据 `disabled` 区分「无此键」(None) 与「键被停用」(`Some` + disabled) 决策 401/403。
    pub async fn find_virtual_key_by_hash(&self, key_hash: &str) -> Result<Option<VirtualKey>> {
        let vk = sqlx::query_as::<_, VirtualKey>("SELECT * FROM virtual_key WHERE key_hash = $1")
            .bind(key_hash)
            .fetch_optional(&self.pool)
            .await?;
        Ok(vk)
    }

    /// RBAC Step 2a（ADR 0015 D3）：按 `key_hash` 全局解析**租户管理凭证**——管理面鉴权入口（仿
    /// [`find_virtual_key_by_hash`](Self::find_virtual_key_by_hash) 是唯一不带 org 的 vkey 读，因 org
    /// 上下文正由该解析确立）。命中行携带 `(org_id, role)`，由 gateway `AdminCredentialResolver` 据此
    /// 构造 `TenantPrincipal` 并强制 org 谓词（修 F45）。上层据 `disabled` 决定是否放行。
    pub async fn find_admin_credential_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<OrgAdminCredential>> {
        let cred = sqlx::query_as::<_, OrgAdminCredential>(
            "SELECT * FROM org_admin_credential WHERE key_hash = $1",
        )
        .bind(key_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(cred)
    }

    /// RBAC Step 2c（ADR 0015 D6「到期自动回收」）：把所有已过期的 break-glass 窗口标 `expired`
    /// （status='approved' 且 `expires_at <= now()`）。返回回收条数。**跨租户全局扫**（非 OrgScope，由周期
    /// reaper 任务调）。授权判定本就按 `expires_at` 惰性过期（[`OrgScope::has_active_break_glass`] 不计过期行），
    /// 本扫描只为把状态落到 'expired' 让列表/审计干净。不逐条落审计（过期是系统行为、非人动作，量大）。
    pub async fn expire_stale_break_glass(&self) -> Result<u64> {
        let r = sqlx::query(
            // 到期回收即清明文 key（migration 0015）：降静态明文驻留面（过期行本就 status≠approved 不再通过校验）。
            "UPDATE break_glass_request SET status='expired', key_plaintext=NULL
             WHERE status='approved' AND expires_at <= now()",
        )
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected())
    }

    /// 降为某租户的**行级隔离作用域**。此后所有操作经 [`OrgScope`] 强制 `WHERE org_id`。
    pub fn scope(&self, org: OrgId) -> OrgScope<'_> {
        OrgScope {
            pool: &self.pool,
            org,
        }
    }

    /// append-only 写一条**全局** admin 审计（`org_id = NULL`，P2b.5）——唯一不带 org 的审计写，
    /// 用于内核重载 / provider 接入等不属于任何单租户的管理面动作（仿 [`find_virtual_key_by_hash`]
    /// 是唯一不带 org 的读）。同步落库强保证：失败 `Err` 上传播。
    pub async fn record_global_audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        result: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO audit_log (org_id, actor, action, target, result) VALUES (NULL,$1,$2,$3,$4)",
        )
        .bind(actor)
        .bind(action)
        .bind(target)
        .bind(result)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ───────────────── 企业 P1（plan W4 / 契约 D3·D4）：join code 事务内兑换 ─────────────────

    /// 用 join code 的 hash **一次性兑换**席位 vkey（plan D4 单事务）：
    /// ① 条件消费 code（`used_at IS NULL AND revoked_at IS NULL AND expires_at > now()`，服务端时钟）→
    /// ② 插入席位 vkey（`EXISTS` 守 project∈team∈org，同 [`OrgScope::create_virtual_key`]；白名单/层级
    /// **全取自 code 行**——客户端无权威输入）→ ③ 同事务写 `vkey.create` 与 `org.join.redeemed` 审计
    ///（actor = code id，不含 code/secret/hash）。**任一步失败整事务回滚——code 未消费**。
    ///
    /// 并发双兑：条件 UPDATE 持行锁，第二个事务在首个提交后重评估 WHERE → 0 行 → [`JoinRedeemError::Used`]；
    /// 吊销竞争同理（plan D3「过期/吊销在消费的 SQL 条件中再次检查」）。hash 无命中时按
    /// **revoked → used → expired → invalid** 固定序分类（0 行仅代表「条件未中」，四态补查只做文案归因）。
    ///
    /// 由 hash 定位、无 org 前置（兑换方尚无身份）——同 [`Self::find_virtual_key_by_hash`] 的
    /// root 级按 hash 精确命中先例。不直接调用会自行 commit 的签发服务（plan W4：事务内兑换方法）。
    pub async fn redeem_join_code(
        &self,
        code_hash: &str,
        vkey_id: &VirtualKeyId,
        vkey_hash: &str,
    ) -> std::result::Result<(JoinCode, VirtualKey), JoinRedeemError> {
        let mut tx = self.pool.begin().await?;
        // ① 条件消费（过期/吊销/已用全部在 SQL 条件里再判一次，防校验与写入之间的竞争）。
        let consumed = sqlx::query_as::<_, JoinCode>(
            "UPDATE org_join_code SET used_at = now(), used_by_vkey_id = $2
             WHERE code_hash = $1 AND used_at IS NULL AND revoked_at IS NULL AND expires_at > now()
             RETURNING *",
        )
        .bind(code_hash)
        .bind(vkey_id.0.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(code) = consumed else {
            // ② 未消费 → 固定判定序分类（revoked → used → expired；未命中垫底）。
            let row =
                sqlx::query_as::<_, JoinCode>("SELECT * FROM org_join_code WHERE code_hash = $1")
                    .bind(code_hash)
                    .fetch_optional(&mut *tx)
                    .await?;
            return Err(match row {
                None => JoinRedeemError::Invalid,
                Some(c) if c.revoked_at.is_some() => JoinRedeemError::Revoked,
                Some(c) if c.used_at.is_some() => JoinRedeemError::Used,
                Some(c) if Utc::now() >= c.expires_at => JoinRedeemError::Expired,
                // 理论不可达（条件未中且四态皆非）：按 invalid 拒，不给模糊成功面。
                Some(_) => JoinRedeemError::Invalid,
            });
        };
        // ③ 插入席位 vkey：层级校验与列集同 create_virtual_key（0 行 → 层级已坏 → 整事务回滚）。
        // label 取 code 自带 label（code 是唯一权威材料，客户端无输入；D4）。
        let vk = sqlx::query_as::<_, VirtualKey>(
            "INSERT INTO virtual_key (id, org_id, team_id, project_id, key_hash, allowed_models, label)
                 SELECT $1, $2, $3, $4, $5, $6, $7
                 WHERE EXISTS (SELECT 1 FROM project WHERE id = $4 AND team_id = $3 AND org_id = $2)
             RETURNING *",
        )
        .bind(vkey_id.0.as_str())
        .bind(&code.org_id.0)
        .bind(&code.team_id.0)
        .bind(&code.project_id.0)
        .bind(vkey_hash)
        .bind(&code.allowed_models)
        .bind(&code.label)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            JoinRedeemError::CrossTenant(format!(
                "project {}/team {} 不同属 org {}（签发后结构已变化）",
                code.project_id.0, code.team_id.0, code.org_id.0
            ))
        })?;
        // ④ 同事务审计：签发 + 兑换（actor = code id；target = 新席位 id）。
        for action in ["vkey.create", "org.join.redeemed"] {
            Self::audit_in_tx_root(&mut tx, &code.org_id.0, &code.id, action, &vkey_id.0).await?;
        }
        tx.commit().await?;
        Ok((code, vk))
    }

    /// 事务内 org-scoped 审计（根句柄版；兑换等跨 org 前置的操作用——org 取自数据行而非作用域）。
    async fn audit_in_tx_root(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        org: &str,
        actor: &str,
        action: &str,
        target: &str,
    ) -> std::result::Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO audit_log (org_id, actor, action, target, result) VALUES ($1,$2,$3,$4,'ok')",
        )
        .bind(org)
        .bind(actor)
        .bind(action)
        .bind(target)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

/// 行级隔离**单一收口**（architecture §5.1 / F5.4 High）：握一个 [`OrgId`]，经它的**每一个**查询都强制
/// `WHERE org_id = $org`（写则 `org_id` 取自 `self.org`）。
///
/// 越权防线 = `pool` 私有、不暴露任何裸执行口，故除非走本类型方法（皆已绑定 org）否则无从触达任何行 ——
/// 「漏一处即跨租户泄漏」被收敛成「只需审计此一文件」。新增任何租户级查询**必须**带 `AND org_id = $`。
pub struct OrgScope<'a> {
    pool: &'a PgPool,
    org: OrgId,
}

/// 预算节点 key：`(scope_level, scope_id)`（[`OrgScope::check_budget_sum_constraints`] 内部用）。
type BudgetNodeKey = (String, String);
/// 一行预算 + 其祖先归属列：`(scope_level, scope_id, amount, project.team_id, vkey.project_id, vkey.team_id)`。
type BudgetAncestryRow = (
    String,
    String,
    Decimal,
    Option<String>,
    Option<String>,
    Option<String>,
);

impl OrgScope<'_> {
    /// 本作用域的租户根 id（只读；用于成本归因 tag / 断言）。
    pub fn org(&self) -> &OrgId {
        &self.org
    }

    /// 在某事务内追加一条本租户审计行（P2b.5）——供生命周期 CRUD 与动作 INSERT **同事务**提交，
    /// 任一失败一起回滚（强一致）。`org_id` 取自作用域，调用方无从写他租户行。
    /// 返回 sqlx 错误（调用方按各自 Result 别名经 `From` 收敛——TenancyError/JoinRedeemError 均实现）。
    async fn audit_in_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        org: &str,
        actor: &str,
        action: &str,
        target: &str,
    ) -> std::result::Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO audit_log (org_id, actor, action, target, result) VALUES ($1,$2,$3,$4,'ok')",
        )
        .bind(org)
        .bind(actor)
        .bind(action)
        .bind(target)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    // ---------------- Team ----------------

    /// 在本租户下建部门（`org_id` 取自作用域，调用方无从指定他租户）。
    /// **同事务**写一条 `team.create` 审计（`actor` 由调用方传入，未来 admin CRUD API 提供）。
    pub async fn create_team(&self, id: &TeamId, name: &str, actor: &str) -> Result<Team> {
        let mut tx = self.pool.begin().await?;
        let team = sqlx::query_as::<_, Team>(
            "INSERT INTO team (id, org_id, name) VALUES ($1, $2, $3) RETURNING *",
        )
        .bind(&id.0)
        .bind(&self.org.0)
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit_in_tx(&mut tx, &self.org.0, actor, "team.create", &id.0).await?;
        tx.commit().await?;
        Ok(team)
    }

    /// 取本租户的部门；他租户行返回 `None`（`AND org_id` 强制）。
    pub async fn get_team(&self, id: &TeamId) -> Result<Option<Team>> {
        let team = sqlx::query_as::<_, Team>("SELECT * FROM team WHERE id = $1 AND org_id = $2")
            .bind(&id.0)
            .bind(&self.org.0)
            .fetch_optional(self.pool)
            .await?;
        Ok(team)
    }

    /// 列本租户全部部门（绝不含他租户行）。
    pub async fn list_teams(&self) -> Result<Vec<Team>> {
        let teams = sqlx::query_as::<_, Team>("SELECT * FROM team WHERE org_id = $1 ORDER BY id")
            .bind(&self.org.0)
            .fetch_all(self.pool)
            .await?;
        Ok(teams)
    }

    /// 改部门名；他租户行影响 0 行 → 返回 `false`。命中才**同事务**写 `team.rename` 审计
    ///（跨租户 no-op 不伪造审计史，维持隔离不变量）。
    pub async fn rename_team(&self, id: &TeamId, name: &str, actor: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query(
            "UPDATE team SET name = $3, updated_at = now() WHERE id = $1 AND org_id = $2",
        )
        .bind(&id.0)
        .bind(&self.org.0)
        .bind(name)
        .execute(&mut *tx)
        .await?;
        let hit = r.rows_affected() > 0;
        if hit {
            Self::audit_in_tx(&mut tx, &self.org.0, actor, "team.rename", &id.0).await?;
        }
        tx.commit().await?;
        Ok(hit)
    }

    /// 删部门；他租户行影响 0 行 → 返回 `false`（CASCADE 连带本租户子层级）。命中才**同事务**
    /// 写 `team.delete` 审计。
    pub async fn delete_team(&self, id: &TeamId, actor: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query("DELETE FROM team WHERE id = $1 AND org_id = $2")
            .bind(&id.0)
            .bind(&self.org.0)
            .execute(&mut *tx)
            .await?;
        let hit = r.rows_affected() > 0;
        if hit {
            Self::audit_in_tx(&mut tx, &self.org.0, actor, "team.delete", &id.0).await?;
        }
        tx.commit().await?;
        Ok(hit)
    }

    // ---------------- Project ----------------

    /// 建岗位：`org_id` 取自作用域，且 `team_id` **必须属于本租户**（`EXISTS` 子查询守，
    /// 杜绝「把 project 挂到他租户 team」）—— 不满足则 0 行 → [`TenancyError::CrossTenant`]。
    pub async fn create_project(
        &self,
        id: &ProjectId,
        team_id: &TeamId,
        name: &str,
        actor: &str,
    ) -> Result<Project> {
        let mut tx = self.pool.begin().await?;
        let project = sqlx::query_as::<_, Project>(
            "INSERT INTO project (id, team_id, org_id, name)
                 SELECT $1, $2, $3, $4
                 WHERE EXISTS (SELECT 1 FROM team WHERE id = $2 AND org_id = $3)
             RETURNING *",
        )
        .bind(&id.0)
        .bind(&team_id.0)
        .bind(&self.org.0)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await?
        // 0 行（team 不属本租户）→ CrossTenant；tx 随 drop 回滚，不留审计。
        .ok_or_else(|| {
            TenancyError::CrossTenant(format!("team {team_id} 不属于 org {}", self.org))
        })?;
        Self::audit_in_tx(&mut tx, &self.org.0, actor, "project.create", &id.0).await?;
        tx.commit().await?;
        Ok(project)
    }

    /// 取本租户岗位；他租户行 `None`。
    pub async fn get_project(&self, id: &ProjectId) -> Result<Option<Project>> {
        let project =
            sqlx::query_as::<_, Project>("SELECT * FROM project WHERE id = $1 AND org_id = $2")
                .bind(&id.0)
                .bind(&self.org.0)
                .fetch_optional(self.pool)
                .await?;
        Ok(project)
    }

    /// 列本租户全部岗位。
    pub async fn list_projects(&self) -> Result<Vec<Project>> {
        let projects =
            sqlx::query_as::<_, Project>("SELECT * FROM project WHERE org_id = $1 ORDER BY id")
                .bind(&self.org.0)
                .fetch_all(self.pool)
                .await?;
        Ok(projects)
    }

    /// 改岗位名；他租户行影响 0 行 → 返回 `false`。命中才**同事务**写 `project.rename` 审计
    ///（跨租户 no-op 不伪造审计史,与 [`rename_team`](Self::rename_team) 同纪律）。
    pub async fn rename_project(&self, id: &ProjectId, name: &str, actor: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query(
            "UPDATE project SET name = $3, updated_at = now() WHERE id = $1 AND org_id = $2",
        )
        .bind(&id.0)
        .bind(&self.org.0)
        .bind(name)
        .execute(&mut *tx)
        .await?;
        let hit = r.rows_affected() > 0;
        if hit {
            Self::audit_in_tx(&mut tx, &self.org.0, actor, "project.rename", &id.0).await?;
        }
        tx.commit().await?;
        Ok(hit)
    }

    // ---------------- VirtualKey ----------------

    /// 建 VirtualKey：`org_id` 取自作用域，且 `(project, team)` **必须同属本租户**（`EXISTS` 守）。
    /// 仅存 `key_hash`（绝不存明文 / 真实 provider key）。层级不一致则 [`TenancyError::CrossTenant`]。
    #[allow(clippy::too_many_arguments)] // vkey 7 列（id/team/project/hash/白名单/名称）+ self + actor。
    pub async fn create_virtual_key(
        &self,
        id: &VirtualKeyId,
        team_id: &TeamId,
        project_id: &ProjectId,
        key_hash: &str,
        allowed_models: &[String],
        label: &str,
        actor: &str,
    ) -> Result<VirtualKey> {
        let mut tx = self.pool.begin().await?;
        let vk = sqlx::query_as::<_, VirtualKey>(
            "INSERT INTO virtual_key (id, org_id, team_id, project_id, key_hash, allowed_models, label)
                 SELECT $1, $2, $3, $4, $5, $6, $7
                 WHERE EXISTS (SELECT 1 FROM project WHERE id = $4 AND team_id = $3 AND org_id = $2)
             RETURNING *",
        )
        .bind(&id.0)
        .bind(&self.org.0)
        .bind(&team_id.0)
        .bind(&project_id.0)
        .bind(key_hash)
        .bind(allowed_models)
        .bind(label)
        .fetch_optional(&mut *tx)
        .await?
        // 0 行（层级不同属本租户）→ CrossTenant；tx 随 drop 回滚，不留审计。
        .ok_or_else(|| {
            TenancyError::CrossTenant(format!(
                "project {project_id} / team {team_id} 不同属 org {}",
                self.org
            ))
        })?;
        Self::audit_in_tx(&mut tx, &self.org.0, actor, "vkey.create", &id.0).await?;
        tx.commit().await?;
        Ok(vk)
    }

    /// 取本租户 VirtualKey；他租户行 `None`。
    pub async fn get_virtual_key(&self, id: &VirtualKeyId) -> Result<Option<VirtualKey>> {
        let vk = sqlx::query_as::<_, VirtualKey>(
            "SELECT * FROM virtual_key WHERE id = $1 AND org_id = $2",
        )
        .bind(&id.0)
        .bind(&self.org.0)
        .fetch_optional(self.pool)
        .await?;
        Ok(vk)
    }

    /// 列本租户全部 VirtualKey。
    pub async fn list_virtual_keys(&self) -> Result<Vec<VirtualKey>> {
        let vks = sqlx::query_as::<_, VirtualKey>(
            "SELECT * FROM virtual_key WHERE org_id = $1 ORDER BY id",
        )
        .bind(&self.org.0)
        .fetch_all(self.pool)
        .await?;
        Ok(vks)
    }

    /// 删 VirtualKey；他租户行影响 0 行 → 返回 `false`。命中才**同事务**写 `vkey.delete` 审计。
    pub async fn delete_virtual_key(&self, id: &VirtualKeyId, actor: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query("DELETE FROM virtual_key WHERE id = $1 AND org_id = $2")
            .bind(&id.0)
            .bind(&self.org.0)
            .execute(&mut *tx)
            .await?;
        let hit = r.rows_affected() > 0;
        if hit {
            Self::audit_in_tx(&mut tx, &self.org.0, actor, "vkey.delete", &id.0).await?;
        }
        tx.commit().await?;
        Ok(hit)
    }

    /// 停用 / 恢复 VirtualKey（治理操作；admin 与生命周期用）。他租户行影响 0 行 → 返回 `false`。
    /// 停用后鉴权解析按 `disabled` 拒 403；缓存 TTL 内有至多一个窗口的传播延迟（见 `fflocore_gateway::auth`）。
    /// 命中才**同事务**写审计（停用 `vkey.disable` / 恢复 `vkey.enable`，准确反映动作方向）。
    pub async fn set_virtual_key_disabled(
        &self,
        id: &VirtualKeyId,
        disabled: bool,
        actor: &str,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query(
            "UPDATE virtual_key SET disabled = $3, updated_at = now() WHERE id = $1 AND org_id = $2",
        )
        .bind(&id.0)
        .bind(&self.org.0)
        .bind(disabled)
        .execute(&mut *tx)
        .await?;
        let hit = r.rows_affected() > 0;
        if hit {
            let action = if disabled {
                "vkey.disable"
            } else {
                "vkey.enable"
            };
            Self::audit_in_tx(&mut tx, &self.org.0, actor, action, &id.0).await?;
        }
        tx.commit().await?;
        Ok(hit)
    }

    /// 更新 VirtualKey 的治理属性（部门 / 项目 / 模型白名单 / 名称）；`key_hash` 与 `disabled` 不动。
    /// `(project, team)` 须同属本租户（`EXISTS` 守，同 [`Self::create_virtual_key`]）。
    /// 命中 → `Some(更新后 VirtualKey)` 并**同事务**写 `vkey.update` 审计；本租户无此 key → `None`（handler 404）；
    /// key 存在但目标层级跨租户 → [`TenancyError::CrossTenant`]（handler 409）。
    pub async fn update_virtual_key(
        &self,
        id: &VirtualKeyId,
        team_id: &TeamId,
        project_id: &ProjectId,
        allowed_models: &[String],
        label: &str,
        actor: &str,
    ) -> Result<Option<VirtualKey>> {
        let mut tx = self.pool.begin().await?;
        let updated = sqlx::query_as::<_, VirtualKey>(
            "UPDATE virtual_key
                SET team_id = $3, project_id = $4, allowed_models = $5, label = $6, updated_at = now()
              WHERE id = $1 AND org_id = $2
                AND EXISTS (SELECT 1 FROM project WHERE id = $4 AND team_id = $3 AND org_id = $2)
             RETURNING *",
        )
        .bind(&id.0)
        .bind(&self.org.0)
        .bind(&team_id.0)
        .bind(&project_id.0)
        .bind(allowed_models)
        .bind(label)
        .fetch_optional(&mut *tx)
        .await?;
        match updated {
            Some(vk) => {
                Self::audit_in_tx(&mut tx, &self.org.0, actor, "vkey.update", &id.0).await?;
                tx.commit().await?;
                Ok(Some(vk))
            }
            None => {
                // 0 行有两因:本租户无此 key（→ None,404），或目标 project/team 跨租户（→ CrossTenant,409）。
                // 用同事务的只读探测区分（无写入;tx 随 drop 回滚，无副作用）。
                let key_exists = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM virtual_key WHERE id = $1 AND org_id = $2)",
                )
                .bind(&id.0)
                .bind(&self.org.0)
                .fetch_one(&mut *tx)
                .await?;
                if key_exists {
                    Err(TenancyError::CrossTenant(format!(
                        "project {project_id} / team {team_id} 不同属 org {}",
                        self.org
                    )))
                } else {
                    Ok(None)
                }
            }
        }
    }

    // ---------------- 租户管理凭证（RBAC Step 2a，ADR 0015 D3）----------------

    /// 签发本租户一条**管理凭证**：`org_id` 取自作用域（调用方无从写他租户行），仅存 `key_hash`。
    /// `role` 须为租户侧功能角色（auditor/finance/operator/**owner**；库层 CHECK 兜底，越权角色写入直接报错）。
    /// 谁能签发哪个角色（平台超管 vs 租户 Owner 仅下级）由 gateway handler 执法，store 仅落库。
    /// **同事务**写一条 `admin_cred.create` 审计（actor 由调用方传入——平台超管或租户 Owner）。
    pub async fn create_admin_credential(
        &self,
        id: &str,
        role: &str,
        label: &str,
        key_hash: &str,
        actor: &str,
    ) -> Result<OrgAdminCredential> {
        let mut tx = self.pool.begin().await?;
        let cred = sqlx::query_as::<_, OrgAdminCredential>(
            "INSERT INTO org_admin_credential (id, org_id, role, label, key_hash)
                 VALUES ($1, $2, $3, $4, $5)
             RETURNING *",
        )
        .bind(id)
        .bind(&self.org.0)
        .bind(role)
        .bind(label)
        .bind(key_hash)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit_in_tx(&mut tx, &self.org.0, actor, "admin_cred.create", id).await?;
        tx.commit().await?;
        Ok(cred)
    }

    /// 列本租户全部管理凭证（绝不含他租户行；**含 `key_hash`**——调用方出参须剥离，绝不回显 hash）。
    pub async fn list_admin_credentials(&self) -> Result<Vec<OrgAdminCredential>> {
        let creds = sqlx::query_as::<_, OrgAdminCredential>(
            "SELECT * FROM org_admin_credential WHERE org_id = $1 ORDER BY id",
        )
        .bind(&self.org.0)
        .fetch_all(self.pool)
        .await?;
        Ok(creds)
    }

    /// 取本租户某管理凭证的**角色**（org 作用域；他租户/不存在 → `None`；**绝不含 hash/明文**）。
    /// 供 gateway 吊销前的角色守卫用（RBAC Step 2b：租户 Owner 不可吊销 owner 凭证——owner 名额由平台
    /// 超管掌控，与签发对称）。平台超管吊销无须此守卫（可吊销任意角色）。
    pub async fn admin_credential_role(&self, id: &str) -> Result<Option<String>> {
        let role: Option<String> = sqlx::query_scalar(
            "SELECT role FROM org_admin_credential WHERE id = $1 AND org_id = $2",
        )
        .bind(id)
        .bind(&self.org.0)
        .fetch_optional(self.pool)
        .await?;
        Ok(role)
    }

    /// 吊销（删除）本租户一条管理凭证；他租户行影响 0 行 → 返回 `false`。命中才**同事务**写
    /// `admin_cred.delete` 审计。删除后须由 gateway 即时失效凭证解析缓存（撤销零传播延迟，同 vkey）。
    pub async fn delete_admin_credential(&self, id: &str, actor: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query("DELETE FROM org_admin_credential WHERE id = $1 AND org_id = $2")
            .bind(id)
            .bind(&self.org.0)
            .execute(&mut *tx)
            .await?;
        let hit = r.rows_affected() > 0;
        if hit {
            Self::audit_in_tx(&mut tx, &self.org.0, actor, "admin_cred.delete", id).await?;
        }
        tx.commit().await?;
        Ok(hit)
    }

    // ---------------- break-glass 内容读取审批（RBAC Step 2c，ADR 0015 D6）----------------

    /// 平台运营发起一个 break-glass 内容读取请求（status=pending）；`org_id` 取自作用域（调用方无从写他租户）。
    /// `ttl_seconds` 是**审批后**窗口时长（请求时给定、approve 时据此算 expires_at）。同事务落
    /// `break_glass.request` 审计（actor=平台请求者）。
    pub async fn create_break_glass_request(
        &self,
        id: &str,
        reason: &str,
        requested_by: &str,
        ttl_seconds: i32,
    ) -> Result<BreakGlassRequest> {
        let mut tx = self.pool.begin().await?;
        let req = sqlx::query_as::<_, BreakGlassRequest>(
            "INSERT INTO break_glass_request (id, org_id, reason, requested_by, ttl_seconds)
                 VALUES ($1, $2, $3, $4, $5)
             RETURNING *",
        )
        .bind(id)
        .bind(&self.org.0)
        .bind(reason)
        .bind(requested_by)
        .bind(ttl_seconds)
        .fetch_one(&mut *tx)
        .await?;
        Self::audit_in_tx(
            &mut tx,
            &self.org.0,
            requested_by,
            "break_glass.request",
            id,
        )
        .await?;
        tx.commit().await?;
        Ok(req)
    }

    /// 列本租户全部 break-glass 请求（OrgScope；最近优先）。Owner 据此审批 pending、平台看自己请求状态。
    pub async fn list_break_glass_requests(&self) -> Result<Vec<BreakGlassRequest>> {
        let rows = sqlx::query_as::<_, BreakGlassRequest>(
            "SELECT * FROM break_glass_request WHERE org_id = $1 ORDER BY requested_at DESC",
        )
        .bind(&self.org.0)
        .fetch_all(self.pool)
        .await?;
        Ok(rows)
    }

    /// 取本租户某 break-glass 请求（OrgScope；他租户/不存在 → `None`）。
    pub async fn get_break_glass_request(&self, id: &str) -> Result<Option<BreakGlassRequest>> {
        let row = sqlx::query_as::<_, BreakGlassRequest>(
            "SELECT * FROM break_glass_request WHERE id = $1 AND org_id = $2",
        )
        .bind(id)
        .bind(&self.org.0)
        .fetch_optional(self.pool)
        .await?;
        Ok(row)
    }

    /// 租户 Owner 审批/拒绝一个 **pending** 请求：`approve=true` → status=approved + decided_at=now() +
    /// `expires_at = now() + ttl_seconds`（窗口开启）；`approve=false` → status=denied。**仅作用于 pending**
    /// （已决/过期不可再决——`WHERE status='pending'`，0 行 → `None`）。同事务落 `break_glass.approve|deny`
    /// 审计（actor=租户 Owner）。撤销/过期另由 [`revoke_break_glass_request`]/[`TenantStore::expire_stale_break_glass`]。
    pub async fn decide_break_glass_request(
        &self,
        id: &str,
        approve: bool,
        approver: &str,
        key_hash: Option<&str>,
        key_plaintext: Option<&str>,
    ) -> Result<Option<BreakGlassRequest>> {
        let mut tx = self.pool.begin().await?;
        let row = if approve {
            // 审批开窗：同时铸入颁发 key（key_hash 供校验、key_plaintext 供原请求者取回；migration 0015）。
            sqlx::query_as::<_, BreakGlassRequest>(
                "UPDATE break_glass_request
                     SET status='approved', approved_by=$3, decided_at=now(),
                         expires_at = now() + make_interval(secs => ttl_seconds),
                         key_hash=$4, key_plaintext=$5
                 WHERE id=$1 AND org_id=$2 AND status='pending'
                 RETURNING *",
            )
            .bind(id)
            .bind(&self.org.0)
            .bind(approver)
            .bind(key_hash)
            .bind(key_plaintext)
        } else {
            sqlx::query_as::<_, BreakGlassRequest>(
                "UPDATE break_glass_request
                     SET status='denied', approved_by=$3, decided_at=now()
                 WHERE id=$1 AND org_id=$2 AND status='pending'
                 RETURNING *",
            )
            .bind(id)
            .bind(&self.org.0)
            .bind(approver)
        }
        .fetch_optional(&mut *tx)
        .await?;
        if row.is_some() {
            let action = if approve {
                "break_glass.approve"
            } else {
                "break_glass.deny"
            };
            Self::audit_in_tx(&mut tx, &self.org.0, approver, action, id).await?;
        }
        tx.commit().await?;
        Ok(row)
    }

    /// 提前吊销一个 pending/approved 请求（任一方终止窗口）：status=revoked + decided_at=now()。
    /// 0 行（不存在/已是终态）→ `false`。命中才同事务落 `break_glass.revoke` 审计。active 判定每次查库
    /// （无缓存），故吊销立即生效、无需额外失效传播。
    pub async fn revoke_break_glass_request(&self, id: &str, actor: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query(
            // 吊销即清明文 key（migration 0015）：窗口提前终止，颁发 key 立即不可再取回/校验。
            "UPDATE break_glass_request SET status='revoked', decided_at=now(), key_plaintext=NULL
             WHERE id=$1 AND org_id=$2 AND status IN ('pending', 'approved')",
        )
        .bind(id)
        .bind(&self.org.0)
        .execute(&mut *tx)
        .await?;
        let hit = r.rows_affected() > 0;
        if hit {
            Self::audit_in_tx(&mut tx, &self.org.0, actor, "break_glass.revoke", id).await?;
        }
        tx.commit().await?;
        Ok(hit)
    }

    /// 本 org 是否有 **active** break-glass 窗口（status='approved' 且 `expires_at > now()`）。授权热路径用
    /// （平台读本 org 内容前查；窗口惰性过期——过期行不计 active，无需先 reaper）。
    pub async fn has_active_break_glass(&self) -> Result<bool> {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM break_glass_request
                 WHERE org_id=$1 AND status='approved' AND expires_at > now())",
        )
        .bind(&self.org.0)
        .fetch_one(self.pool)
        .await?;
        Ok(exists)
    }

    /// 按 key_hash 命中本 org 的 **active**（status='approved' 且 `expires_at > now()`）break-glass 行——
    /// 颁发 key 作内容读凭证的校验热路径（migration 0015）。返回整行（含 `requested_by` 供审计「谁破窗」）；
    /// 未命中 / 已过期 / 非本 org / 非 approved → `None`（惰性过期，无需先 reaper）。
    pub async fn find_active_break_glass_by_key_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<BreakGlassRequest>> {
        let row = sqlx::query_as::<_, BreakGlassRequest>(
            "SELECT * FROM break_glass_request
                 WHERE key_hash=$1 AND org_id=$2 AND status='approved' AND expires_at > now()",
        )
        .bind(key_hash)
        .bind(&self.org.0)
        .fetch_optional(self.pool)
        .await?;
        Ok(row)
    }

    // ---------------- Metering（P2b.1 四维成本归因账本）----------------

    /// append-only 写一条推理用量（幂等：同 `inference_id` 再写 `ON CONFLICT DO NOTHING`）。
    /// `org_id` 取自作用域、覆盖入参 —— 调用方无从写他租户行（F5.4 收口不变量）。
    pub async fn record_usage(&self, u: &crate::model::InferenceUsage) -> Result<()> {
        sqlx::query(
            // `created_at` 显式绑定（不再用库侧 DEFAULT now()）：写侧用**给本行定价的那个时刻**落库，
            // 使对账重算取回同一时刻 → 峰谷时段档在窗口边界不会因「网关钟 vs 库钟」的毫秒差假报 Drift。
            "INSERT INTO inference_usage \
             (inference_id, org_id, team_id, project_id, virtual_key_id, model, provider, upstream_model, \
              input_tokens, output_tokens, reasoning_tokens, cached_tokens, cache_write_tokens, billed_seconds, billed_characters, cost, currency, price_provenance, created_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19) \
             ON CONFLICT (inference_id) DO NOTHING",
        )
        .bind(&u.inference_id)
        .bind(&self.org.0)
        .bind(&u.team_id)
        .bind(&u.project_id)
        .bind(&u.virtual_key_id)
        .bind(&u.model)
        .bind(&u.provider)
        .bind(&u.upstream_model)
        .bind(u.input_tokens)
        .bind(u.output_tokens)
        .bind(u.reasoning_tokens)
        .bind(u.cached_tokens)
        .bind(u.cache_write_tokens)
        .bind(u.billed_seconds)
        .bind(u.billed_characters)
        .bind(u.cost)
        .bind(&u.currency)
        .bind(&u.price_provenance)
        .bind(u.created_at)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// 四维聚合（本租户内按 `project|model|provider` 拆解；账号维度=本作用域 org）。
    /// 维度列由 [`CostDimension`](crate::model::CostDimension) 限定为固定字面量（**绝不**拼接
    /// 用户串）——防注入；用户值（`org`）仍走 `.bind`。故 `format!` 结果以 `AssertSqlSafe` 显式
    /// 断言「已审计」（sqlx 0.9 `SqlSafeStr` 护栏：运行时拼串不再隐式可执行）。
    /// `SUM(bigint)` 在 PG 返回 `numeric`，显式 `::BIGINT` 回收 `i64` 解码（未开 sqlx decimal feature）。
    pub async fn aggregate_cost(
        &self,
        by: crate::model::CostDimension,
    ) -> Result<Vec<crate::model::CostBucket>> {
        let col = by.column();
        let sql = format!(
            "SELECT {col} AS key, SUM(cost) AS total_cost, \
             COALESCE(SUM(input_tokens), 0)::BIGINT AS total_input, \
             COALESCE(SUM(output_tokens), 0)::BIGINT AS total_output, \
             COUNT(*) AS requests \
             FROM inference_usage WHERE org_id = $1 GROUP BY {col} ORDER BY total_cost DESC NULLS LAST"
        );
        let rows = sqlx::query_as::<_, crate::model::CostBucket>(sqlx::AssertSqlSafe(sql))
            .bind(&self.org.0)
            .fetch_all(self.pool)
            .await?;
        Ok(rows)
    }

    // ---------------- Generation jobs（ADR 0017 切片 2，生成类异步 job）----------------

    /// 落一条新生成 job（`status='pending'`，`org_id` 取自作用域）。job_id 是网关签发的不透明主键，
    /// 客户端唯一可见句柄；`upstream_ref` 内部映射、绝不外泄。`ON CONFLICT DO NOTHING` 幂等（同 job_id 重提不覆盖）。
    pub async fn insert_generation_job(&self, j: &NewGenerationJob) -> Result<()> {
        sqlx::query(
            "INSERT INTO generation_job \
             (job_id, org_id, team_id, project_id, virtual_key_id, model, upstream_ref, status, duration_seconds, billing_family, expires_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,'pending',$8,$9,$10) \
             ON CONFLICT (job_id) DO NOTHING",
        )
        .bind(&j.job_id)
        .bind(&self.org.0)
        .bind(&j.team_id)
        .bind(&j.project_id)
        .bind(&j.virtual_key_id)
        .bind(&j.model)
        .bind(&j.upstream_ref)
        .bind(j.duration_seconds)
        .bind(&j.billing_family)
        .bind(j.expires_at)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// 取本租户的某 job（`WHERE job_id AND org_id` —— 跨租户取不到，F5.4 收口不变量）。
    pub async fn get_generation_job(&self, job_id: &str) -> Result<Option<GenerationJob>> {
        let row = sqlx::query_as::<_, GenerationJob>(
            "SELECT job_id, team_id, project_id, virtual_key_id, model, upstream_ref, status, \
             artifact_s3_key, output_tokens, duration_seconds, billing_family, error_detail, created_at, updated_at, expires_at \
             FROM generation_job WHERE job_id = $1 AND org_id = $2",
        )
        .bind(job_id)
        .bind(&self.org.0)
        .fetch_optional(self.pool)
        .await?;
        Ok(row)
    }

    /// pending → running（惰性回源命中 running 时反映上游态）。条件式：仅 `pending` 才迁移，
    /// 返回是否真迁移（`true` = 本调用赢得迁移；并发轮询天然幂等）。
    pub async fn mark_generation_job_running(&self, job_id: &str) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE generation_job SET status='running', updated_at=now() \
             WHERE job_id=$1 AND org_id=$2 AND status='pending'",
        )
        .bind(job_id)
        .bind(&self.org.0)
        .execute(self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// 非终态 → succeeded（带产物 S3 key + 用量）。**条件式 + 返回是否赢得迁移**：`WHERE status IN ('pending','running')`，
    /// 并发轮询只有一个调用 `rows_affected==1`——调用方据此**仅一次**计费 + 转存（防重复计费/重复转存，ADR 切片 2 硬骨头）。
    pub async fn finalize_generation_job_succeeded(
        &self,
        job_id: &str,
        artifact_s3_key: &str,
        output_tokens: i64,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE generation_job \
             SET status='succeeded', artifact_s3_key=$3, output_tokens=$4, error_detail=NULL, updated_at=now() \
             WHERE job_id=$1 AND org_id=$2 AND status IN ('pending','running')",
        )
        .bind(job_id)
        .bind(&self.org.0)
        .bind(artifact_s3_key)
        .bind(output_tokens)
        .execute(self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// 非终态 → 失败/过期终态（带脱敏摘要）。条件式 `WHERE status IN ('pending','running')` + 返回是否赢得迁移
    /// （并发幂等）。`status` 仅允 `failed|expired`（调用方约束）；失败/过期 job **绝不计费**。
    pub async fn finalize_generation_job_terminal(
        &self,
        job_id: &str,
        status: &str,
        error_detail: Option<&str>,
    ) -> Result<bool> {
        let res = sqlx::query(
            "UPDATE generation_job SET status=$3, error_detail=$4, updated_at=now() \
             WHERE job_id=$1 AND org_id=$2 AND status IN ('pending','running')",
        )
        .bind(job_id)
        .bind(&self.org.0)
        .bind(status)
        .bind(error_detail)
        .execute(self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    // ---------------- Budget（P2b.2 分层预算）----------------

    /// 取本租户下命中四层级（org 自身 + 指定 team/project/vkey）的预算行。
    pub async fn budgets_for(
        &self,
        team: &TeamId,
        project: &ProjectId,
        vkey: &VirtualKeyId,
    ) -> Result<Vec<crate::model::Budget>> {
        let rows = sqlx::query_as::<_, crate::model::Budget>(
            "SELECT id, org_id, scope_level, scope_id, amount, used, reset_window, soft_threshold, hard_threshold \
             FROM budget WHERE org_id = $1 AND ( \
                (scope_level = 'org'         AND scope_id = $1) OR \
                (scope_level = 'team'        AND scope_id = $2) OR \
                (scope_level = 'project'     AND scope_id = $3) OR \
                (scope_level = 'virtual_key' AND scope_id = $4))",
        )
        .bind(&self.org.0)
        .bind(&team.0)
        .bind(&project.0)
        .bind(&vkey.0)
        .fetch_all(self.pool)
        .await?;
        Ok(rows)
    }

    /// 列本租户**全部**预算行（admin 读侧；按 scope_level/scope_id 排序,稳定展示）。
    pub async fn list_budgets(&self) -> Result<Vec<crate::model::Budget>> {
        let rows = sqlx::query_as::<_, crate::model::Budget>(
            "SELECT id, org_id, scope_level, scope_id, amount, used, reset_window, soft_threshold, hard_threshold \
             FROM budget WHERE org_id = $1 ORDER BY scope_level, scope_id",
        )
        .bind(&self.org.0)
        .fetch_all(self.pool)
        .await?;
        Ok(rows)
    }

    /// 某层级在重置窗口内的已用额度（`SUM(cost)`，缺价行 NULL 被 SUM 天然剔除 + 单一币种过滤）。
    /// 维度列由 [`BudgetScope`](crate::model::BudgetScope) 字面量限定（防注入，复用 `aggregate_cost`
    /// 范式：`format!` 串经 `sqlx::AssertSqlSafe`；窗口下界在 SQL 内按 Asia/Shanghai 自然月/日算）。
    pub async fn spent_in_window(
        &self,
        scope: crate::model::BudgetScope,
        scope_id: &str,
        window: crate::model::ResetWindow,
        currency: &str,
    ) -> Result<Decimal> {
        let col = scope.usage_column();
        let window_pred = match window {
            crate::model::ResetWindow::Monthly => {
                "AND created_at >= date_trunc('month', now() AT TIME ZONE 'Asia/Shanghai') AT TIME ZONE 'Asia/Shanghai'"
            }
            crate::model::ResetWindow::Daily => {
                "AND created_at >= date_trunc('day', now() AT TIME ZONE 'Asia/Shanghai') AT TIME ZONE 'Asia/Shanghai'"
            }
            crate::model::ResetWindow::None => "",
        };
        let sql = format!(
            "SELECT COALESCE(SUM(cost), 0)::NUMERIC AS total \
             FROM inference_usage \
             WHERE org_id = $1 AND {col} = $2 AND currency = $3 {window_pred}"
        );
        let total: Decimal = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(&self.org.0)
            .bind(scope_id)
            .bind(currency)
            .fetch_one(self.pool)
            .await?;
        Ok(total)
    }

    /// F9（审计 R8）：[`spent_in_window`](Self::spent_in_window) 的预算闸变体——一把查同时返回
    /// **窗口内已用**（`SUM(cost)` FILTER 窗口）与**最大单笔成本**（`MAX(cost)`，预留估算源）。
    /// MAX 取「近 90 天」（有重置窗口时）而非当前窗口：窗口翻新（月初/日初）后估算不清零，否则每个新窗口的
    /// 首波并发又能裸奔（审计 F9「每窗口重复」利用面）；90d ≫ 任何重置窗口故该保护不变，同时此下界让
    /// `(org_id, created_at)` 索引可裁剪原本的全史扫描（审计 HIGH #4）。MAX 天然忽略 NULL；同币种过滤。
    pub async fn spent_and_max_in_window(
        &self,
        scope: crate::model::BudgetScope,
        scope_id: &str,
        window: crate::model::ResetWindow,
        currency: &str,
    ) -> Result<(Decimal, Option<Decimal>)> {
        let col = scope.usage_column();
        let sum_expr = match window {
            crate::model::ResetWindow::Monthly => {
                "SUM(cost) FILTER (WHERE created_at >= date_trunc('month', now() AT TIME ZONE 'Asia/Shanghai') AT TIME ZONE 'Asia/Shanghai')"
            }
            crate::model::ResetWindow::Daily => {
                "SUM(cost) FILTER (WHERE created_at >= date_trunc('day', now() AT TIME ZONE 'Asia/Shanghai') AT TIME ZONE 'Asia/Shanghai')"
            }
            crate::model::ResetWindow::None => "SUM(cost)",
        };
        // 审计 HIGH #4：原 WHERE 无 created_at 下界 → 每请求每预算层随账本线性增长的全史扫描（热路径越来越慢）。
        // 对有重置窗口的预算加 90 天回看下界，让 (org_id, created_at) 索引按时间裁剪：SUM 的窗口 FILTER 仍精确
        // （月/日窗 ≪ 90d），MAX 改「近 90 天最大单笔」——仍 ≫ 任何重置窗口，故 F9「窗口翻新后估算不清零」保护不变。
        // None（终身预算）须 all-time SUM，故不加界（其全史扫描是终身语义固有，不在本优化范畴）。
        const LOOKBACK_DAYS: i64 = 90;
        let lookback_pred = match window {
            crate::model::ResetWindow::Monthly | crate::model::ResetWindow::Daily => {
                format!("AND created_at >= now() - interval '{LOOKBACK_DAYS} days'")
            }
            crate::model::ResetWindow::None => String::new(),
        };
        let sql = format!(
            "SELECT COALESCE({sum_expr}, 0)::NUMERIC AS total, MAX(cost)::NUMERIC AS max_cost \
             FROM inference_usage \
             WHERE org_id = $1 AND {col} = $2 AND currency = $3 {lookback_pred}"
        );
        let row: (Decimal, Option<Decimal>) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&self.org.0)
            .bind(scope_id)
            .bind(currency)
            .fetch_one(self.pool)
            .await?;
        Ok(row)
    }

    /// 播种 / 更新一条预算（config 播种用）。id 由 `(org, scope, scope_id)` 派生稳定串 → 幂等。返回 budget id。
    /// 审计 2026-09-23 F-13：非 org 级的 `scope_id` 须归属本 org（team/project/virtual_key 表的 org 列
    /// EXISTS 校验，复用 [`Self::create_project`] 范式）——否则会写出**永不生效**的预算行（执行期按层级列
    /// 匹配不到他租户的 id），读侧却可见；更糟的是他租户 vkey id 会进 [`crate::budget`] 的进程级
    /// presence 缓存（键无 org 维度），在 PG 读故障期令他租户被 fail-closed 误拒。fail-closed 拒写。
    pub async fn upsert_budget(
        &self,
        scope: crate::model::BudgetScope,
        scope_id: &str,
        amount: Decimal,
        soft: Option<Decimal>,
        hard: Option<Decimal>,
        window: crate::model::ResetWindow,
    ) -> Result<String> {
        // 非 org 级先做归属校验（org 级由 handler 校验 scope_id == org，见 admin/limits.rs）。
        match scope {
            crate::model::BudgetScope::Org => {}
            crate::model::BudgetScope::Team => {
                let ok = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM team WHERE id = $1 AND org_id = $2",
                )
                .bind(scope_id)
                .bind(&self.org.0)
                .fetch_one(self.pool)
                .await?;
                if ok == 0 {
                    return Err(TenancyError::CrossTenant(format!(
                        "team {scope_id} 不属于 org {}（预算 scope_id 须归属本租户）",
                        self.org
                    )));
                }
            }
            crate::model::BudgetScope::Project => {
                let ok = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM project WHERE id = $1 AND org_id = $2",
                )
                .bind(scope_id)
                .bind(&self.org.0)
                .fetch_one(self.pool)
                .await?;
                if ok == 0 {
                    return Err(TenancyError::CrossTenant(format!(
                        "project {scope_id} 不属于 org {}（预算 scope_id 须归属本租户）",
                        self.org
                    )));
                }
            }
            crate::model::BudgetScope::VirtualKey => {
                let ok = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM virtual_key WHERE id = $1 AND org_id = $2",
                )
                .bind(scope_id)
                .bind(&self.org.0)
                .fetch_one(self.pool)
                .await?;
                if ok == 0 {
                    return Err(TenancyError::CrossTenant(format!(
                        "virtual_key {scope_id} 不属于 org {}（预算 scope_id 须归属本租户）",
                        self.org
                    )));
                }
            }
        }
        let id = format!("{}:{}:{}", self.org.0, scope.as_db_str(), scope_id);
        let reset = match window {
            crate::model::ResetWindow::Monthly => Some("monthly"),
            crate::model::ResetWindow::Daily => Some("daily"),
            crate::model::ResetWindow::None => None,
        };
        sqlx::query(
            "INSERT INTO budget (id, org_id, scope_level, scope_id, amount, used, reset_window, soft_threshold, hard_threshold) \
             VALUES ($1,$2,$3,$4,$5,0,$6,$7,$8) \
             ON CONFLICT (id) DO UPDATE SET \
                amount = EXCLUDED.amount, reset_window = EXCLUDED.reset_window, \
                soft_threshold = EXCLUDED.soft_threshold, hard_threshold = EXCLUDED.hard_threshold, \
                updated_at = now()",
        )
        .bind(&id)
        .bind(&self.org.0)
        .bind(scope.as_db_str())
        .bind(scope_id)
        .bind(amount)
        .bind(reset)
        .bind(soft)
        .bind(hard)
        .execute(self.pool)
        .await?;
        Ok(id)
    }

    /// 删除一条分层预算（admin 写侧；org 作用域）。`id` = `upsert_budget` 派生的 `{org}:{scope}:{scope_id}`。
    /// `org_id = $1` 双重隔离（即便传入他租户的 id 也删不到）。命中 → `true`，他租户/不存在 → `false`（404）。
    /// 关联 `budget_alert` 经 `ON DELETE CASCADE`（migration 0003）随之清理，不残留孤儿告警。
    pub async fn delete_budget(&self, id: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM budget WHERE org_id = $1 AND id = $2")
            .bind(&self.org.0)
            .bind(id)
            .execute(self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    /// 预算层级和约束预检（`upsert_budget` 前调用）。
    ///
    /// **有效父层模型**：每个有预算的节点，其约束父层是「最近的**有预算**祖先」（隔层穿透——中间层
    /// 无预算则归属更上层；org 是所有非 org 节点的兜底祖先）。不变量：对任意有预算节点 P，所有「最近
    /// 有预算祖先 = P」的节点预算之和 ≤ P 的预算。
    ///
    /// 本函数模拟「将 `scope`=`scope_id` 设为 `new_amount` 之后」的整棵组织预算树，把每个有预算节点
    /// 归集到其最近有预算祖先的资金池，逐池校验是否超额。一次覆盖**向上 / 向下 / 隔层**全部情形：
    /// - 新设 X 后，原本穿过未设预算的 X 归到更上层的子孙，改归到 X（向下约束随之收紧）。
    /// - 父层完全缺失（无任何有预算祖先）→ 该节点不受约束（无父=无约束语义）。
    ///
    /// ⚠️ 非原子：check + upsert 之间极低概率的并发写可令和约束瞬间失效；admin 低频写路径可接受。
    pub async fn check_budget_sum_constraints(
        &self,
        scope: crate::model::BudgetScope,
        scope_id: &str,
        new_amount: Decimal,
    ) -> Result<()> {
        use std::collections::HashMap;

        // 取本组织全部预算 + 推导祖先链所需的归属列（project→team_id；vkey→project_id/team_id）。
        // 预算条数受组织内 团队+项目+密钥 数量上界约束，admin 低频写路径一次性载入可接受。
        let rows: Vec<BudgetAncestryRow> = sqlx::query_as(
            "SELECT b.scope_level, b.scope_id, b.amount::NUMERIC, \
                    p.team_id, vk.project_id, vk.team_id \
             FROM budget b \
             LEFT JOIN project p \
                 ON b.scope_level = 'project' AND p.id = b.scope_id AND p.org_id = b.org_id \
             LEFT JOIN virtual_key vk \
                 ON b.scope_level = 'virtual_key' AND vk.id = b.scope_id AND vk.org_id = b.org_id \
             WHERE b.org_id = $1",
        )
        .bind(&self.org.0)
        .fetch_all(self.pool)
        .await?;

        // 由一行预算的归属列推导「由近及远」的祖先链（不含节点本身；org 始终是非 org 节点的最终祖先）。
        let chain_of = |level: &str,
                        proj_team: Option<&str>,
                        vk_project: Option<&str>,
                        vk_team: Option<&str>|
         -> Vec<BudgetNodeKey> {
            let mut chain = Vec::new();
            match level {
                "project" => {
                    if let Some(t) = proj_team {
                        chain.push(("team".to_string(), t.to_string()));
                    }
                }
                "virtual_key" => {
                    if let Some(p) = vk_project {
                        chain.push(("project".to_string(), p.to_string()));
                    }
                    if let Some(t) = vk_team {
                        chain.push(("team".to_string(), t.to_string()));
                    }
                }
                _ => {}
            }
            if level != "org" {
                chain.push(("org".to_string(), self.org.0.clone()));
            }
            chain
        };

        // 全组织预算节点：key=(level,id) → (amount, 祖先链)。
        let mut nodes: HashMap<BudgetNodeKey, (Decimal, Vec<BudgetNodeKey>)> = HashMap::new();
        for (level, id, amount, proj_team, vk_project, vk_team) in &rows {
            let chain = chain_of(
                level,
                proj_team.as_deref(),
                vk_project.as_deref(),
                vk_team.as_deref(),
            );
            nodes.insert((level.clone(), id.clone()), (*amount, chain));
        }

        // 本次设值节点 X 的祖先链（权威值；X 可能尚无预算行，须独立查归属）。
        let x_level = scope.as_db_str().to_string();
        let x_id = scope_id.to_string();
        let x_chain: Vec<BudgetNodeKey> = match scope {
            crate::model::BudgetScope::Org => Vec::new(),
            crate::model::BudgetScope::Team => chain_of("team", None, None, None),
            crate::model::BudgetScope::Project => {
                let team_id: Option<String> =
                    sqlx::query_scalar("SELECT team_id FROM project WHERE id = $1 AND org_id = $2")
                        .bind(scope_id)
                        .bind(&self.org.0)
                        .fetch_optional(self.pool)
                        .await?;
                chain_of("project", team_id.as_deref(), None, None)
            }
            crate::model::BudgetScope::VirtualKey => {
                let pt: Option<(String, String)> = sqlx::query_as(
                    "SELECT project_id, team_id FROM virtual_key WHERE id = $1 AND org_id = $2",
                )
                .bind(scope_id)
                .bind(&self.org.0)
                .fetch_optional(self.pool)
                .await?;
                let (vp, vt) = match &pt {
                    Some((p, t)) => (Some(p.as_str()), Some(t.as_str())),
                    None => (None, None),
                };
                chain_of("virtual_key", None, vp, vt)
            }
        };

        // 模拟「设值后」状态：X 以 new_amount 覆盖（既有则改、不存在则增）。
        nodes.insert((x_level.clone(), x_id.clone()), (new_amount, x_chain));

        // 每个有预算节点归集到其「最近有预算祖先」的资金池（仅归最近一个）。
        let mut pool: HashMap<BudgetNodeKey, Decimal> = HashMap::new();
        for (amount, chain) in nodes.values() {
            for ancestor in chain {
                if nodes.contains_key(ancestor) {
                    *pool.entry(ancestor.clone()).or_insert(Decimal::ZERO) += *amount;
                    break;
                }
            }
        }

        // 校验顺序：先查 X 自身（向下）与 X 的有效父层（向上），再兜底全量（保证任何被波及的池都被覆盖）。
        fn label(lvl: &str) -> &str {
            match lvl {
                "org" => "组织",
                "team" => "部门",
                "project" => "项目",
                "virtual_key" => "密钥",
                other => other,
            }
        }
        let x_key = (x_level.clone(), x_id.clone());
        let mut check_order: Vec<BudgetNodeKey> = vec![x_key.clone()];
        if let Some((_, chain)) = nodes.get(&x_key) {
            for ancestor in chain {
                if nodes.contains_key(ancestor) {
                    check_order.push(ancestor.clone());
                    break;
                }
            }
        }
        for key in nodes.keys() {
            if !check_order.contains(key) {
                check_order.push(key.clone());
            }
        }
        for key in &check_order {
            let (Some(routed), Some((cap, _))) = (pool.get(key), nodes.get(key)) else {
                continue;
            };
            if routed > cap {
                return Err(crate::TenancyError::BudgetConstraint(format!(
                    "{}预算 {} 小于其下有效子层分配之和 {}（含无中间层预算而隔层归属至此的子层）",
                    label(&key.0),
                    cap,
                    routed
                )));
            }
        }
        Ok(())
    }

    /// 记一次软阈告警（幂等）。返回 `true` = 首次（应真正发告警）、`false` = 同窗口已记（跳过）。
    pub async fn record_budget_alert(
        &self,
        budget_id: &str,
        window_start: DateTime<Utc>,
        level: &str,
    ) -> Result<bool> {
        let id = format!("{budget_id}:{}:{level}", window_start.to_rfc3339());
        let r = sqlx::query(
            "INSERT INTO budget_alert (id, org_id, budget_id, window_start, level) \
             VALUES ($1,$2,$3,$4,$5) ON CONFLICT (budget_id, window_start, level) DO NOTHING",
        )
        .bind(&id)
        .bind(&self.org.0)
        .bind(budget_id)
        .bind(window_start)
        .bind(level)
        .execute(self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }

    // ---------------- Audit（P2b.5 L6 actor 审计）----------------

    /// append-only 写一条 org-scoped 审计（`org_id` 取自作用域，调用方无从写他租户行）。
    /// 同步落库强保证：失败 `Err` 上传播，由调用方决定是否让被审计动作失败（合规语义）。
    pub async fn record_audit(
        &self,
        actor: &str,
        action: &str,
        target: Option<&str>,
        result: &str,
    ) -> Result<()> {
        sqlx::query(
            "INSERT INTO audit_log (org_id, actor, action, target, result) VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(&self.org.0)
        .bind(actor)
        .bind(action)
        .bind(target)
        .bind(result)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// 检索本租户审计（`WHERE org_id` 强制隔离 + 可选 actor/action/target 过滤），按时间倒序。
    pub async fn list_audit(
        &self,
        f: AuditFilter,
        limit: i64,
    ) -> Result<Vec<crate::model::AuditLogRow>> {
        sqlx::query_as::<_, crate::model::AuditLogRow>(
            "SELECT id, org_id, actor, action, target, result, at FROM audit_log \
             WHERE org_id = $1 AND ($2::text IS NULL OR actor = $2) \
               AND ($3::text IS NULL OR action = $3) AND ($4::text IS NULL OR target = $4) \
             ORDER BY at DESC LIMIT $5",
        )
        .bind(&self.org.0)
        .bind(f.actor)
        .bind(f.action)
        .bind(f.target)
        .bind(limit)
        .fetch_all(self.pool)
        .await
        .map_err(Into::into)
    }

    // ---------------- P1 用量 / 成本读侧（账本只读，auditor tier）----------------

    /// 用量/成本读查询的**共享 WHERE 过滤片段**（占位符 `$2..$7`，`$1` 恒为 org）。
    /// 全是字面量列名 + `($n IS NULL OR col = $n)` 半开窗——用户值由调用方 `.bind` 注入，绝不拼串（防注入）。
    ///
    /// **provider 用 `COALESCE(provider,'unknown')`**（codex 复核 P2）：成本归因把 NULL provider（TZ 未暴露）
    /// 显示成 `unknown` 桶（见 [`CostDimension::column`](crate::model::CostDimension::column)），过滤侧必须同款
    /// 归一化——否则「按 provider 维下钻 unknown 桶」会因 `NULL = 'unknown'` 恒 false 而返回空，破坏下钻闭环。
    /// 真实 provider 绝不叫 `unknown`，故归一化无歧义。其余维（model/project/vkey）库内 NOT NULL，无此问题。
    const USAGE_FILTER_SQL: &'static str = "AND ($2::timestamptz IS NULL OR created_at >= $2) \
         AND ($3::timestamptz IS NULL OR created_at < $3) \
         AND ($4::text IS NULL OR model = $4) \
         AND ($5::text IS NULL OR COALESCE(provider, 'unknown') = $5) \
         AND ($6::text IS NULL OR project_id = $6) \
         AND ($7::text IS NULL OR virtual_key_id = $7)";

    /// 用量概览（本租户内 KPI）：token/请求合计（一查）+ 按币种成本（再查，绝不跨币种相加）。
    /// 缺价行（cost NULL）计入 `unpriced_requests`、不入任何币种桶（D4：不超收）。
    pub async fn usage_summary(
        &self,
        f: &crate::model::UsageFilter,
    ) -> Result<crate::model::UsageSummary> {
        let totals_sql = format!(
            "SELECT COUNT(*) AS requests, \
             COALESCE(SUM(input_tokens), 0)::BIGINT AS input_tokens, \
             COALESCE(SUM(output_tokens), 0)::BIGINT AS output_tokens, \
             COALESCE(SUM(reasoning_tokens), 0)::BIGINT AS reasoning_tokens, \
             COALESCE(SUM(cached_tokens), 0)::BIGINT AS cached_tokens, \
             COALESCE(SUM(cache_write_tokens), 0)::BIGINT AS cache_write_tokens, \
             COUNT(*) FILTER (WHERE cost IS NULL) AS unpriced_requests \
             FROM inference_usage WHERE org_id = $1 {}",
            Self::USAGE_FILTER_SQL
        );
        let totals = self
            .bind_usage_filter(
                sqlx::query_as::<_, crate::model::UsageTotals>(sqlx::AssertSqlSafe(totals_sql)),
                f,
            )
            .fetch_one(self.pool)
            .await?;

        let cost_sql = format!(
            "SELECT currency, COALESCE(SUM(cost), 0)::double precision AS total_cost, \
             COUNT(*) AS requests \
             FROM inference_usage \
             WHERE org_id = $1 AND cost IS NOT NULL AND currency IS NOT NULL {} \
             GROUP BY currency ORDER BY total_cost DESC",
            Self::USAGE_FILTER_SQL
        );
        let cost_by_currency = self
            .bind_usage_filter(
                sqlx::query_as::<_, crate::model::CurrencyCost>(sqlx::AssertSqlSafe(cost_sql)),
                f,
            )
            .fetch_all(self.pool)
            .await?;

        Ok(crate::model::UsageSummary {
            totals,
            cost_by_currency,
        })
    }

    /// 用量时序（按 Asia/Shanghai 自然日/时归桶；`bucket` = 该桶起点 UTC 瞬时）。
    /// 归桶单位由 [`TimeBucket`](crate::model::TimeBucket) 字面量限定（防注入），与预算窗口同款双 `AT TIME ZONE`。
    pub async fn usage_series(
        &self,
        f: &crate::model::UsageFilter,
        bucket: crate::model::TimeBucket,
    ) -> Result<Vec<crate::model::UsageSeriesPoint>> {
        let unit = bucket.trunc_unit();
        // 双 AT TIME ZONE：timestamptz → 上海墙钟 timestamp → date_trunc → 回 timestamptz（桶起点瞬时）。
        let sql = format!(
            "SELECT date_trunc('{unit}', created_at AT TIME ZONE 'Asia/Shanghai') \
                 AT TIME ZONE 'Asia/Shanghai' AS bucket, \
             COUNT(*) AS requests, \
             COALESCE(SUM(input_tokens), 0)::BIGINT AS input_tokens, \
             COALESCE(SUM(output_tokens), 0)::BIGINT AS output_tokens \
             FROM inference_usage WHERE org_id = $1 {} \
             GROUP BY bucket ORDER BY bucket",
            Self::USAGE_FILTER_SQL
        );
        self.bind_usage_filter(
            sqlx::query_as::<_, crate::model::UsageSeriesPoint>(sqlx::AssertSqlSafe(sql)),
            f,
        )
        .fetch_all(self.pool)
        .await
        .map_err(Into::into)
    }

    /// 用量明细（本租户内逐次推理行，含 `created_at`），按时间倒序、`limit` 由调用方夹顶。
    pub async fn list_inferences(
        &self,
        f: &crate::model::UsageFilter,
        limit: i64,
    ) -> Result<Vec<crate::model::InferenceRecord>> {
        let sql = format!(
            "SELECT inference_id, team_id, project_id, virtual_key_id, model, provider, upstream_model, \
             input_tokens, output_tokens, reasoning_tokens, cached_tokens, cache_write_tokens, \
             billed_seconds, billed_characters, cost, currency, price_provenance, created_at \
             FROM inference_usage WHERE org_id = $1 {} \
             ORDER BY created_at DESC LIMIT $8",
            Self::USAGE_FILTER_SQL
        );
        self.bind_usage_filter(
            sqlx::query_as::<_, crate::model::InferenceRecord>(sqlx::AssertSqlSafe(sql)),
            f,
        )
        .bind(limit)
        .fetch_all(self.pool)
        .await
        .map_err(Into::into)
    }

    /// 成本归因（本租户内按 `by` 维度 × 币种拆解）。维度列由 [`CostDimension`](crate::model::CostDimension)
    /// 字面量限定（防注入）；**币种入分组**——账本可混币，跨币种求和无意义（缺价行 `currency=None`、`cost=NULL`）。
    pub async fn cost_breakdown(
        &self,
        by: crate::model::CostDimension,
        f: &crate::model::UsageFilter,
    ) -> Result<Vec<crate::model::CostBreakdownBucket>> {
        let col = by.column();
        let sql = format!(
            "SELECT {col} AS key, currency, SUM(cost) AS total_cost, \
             COALESCE(SUM(input_tokens), 0)::BIGINT AS total_input, \
             COALESCE(SUM(output_tokens), 0)::BIGINT AS total_output, \
             COUNT(*) AS requests \
             FROM inference_usage WHERE org_id = $1 {} \
             GROUP BY {col}, currency ORDER BY total_cost DESC NULLS LAST",
            Self::USAGE_FILTER_SQL
        );
        self.bind_usage_filter(
            sqlx::query_as::<_, crate::model::CostBreakdownBucket>(sqlx::AssertSqlSafe(sql)),
            f,
        )
        .fetch_all(self.pool)
        .await
        .map_err(Into::into)
    }

    /// 把 [`UsageFilter`](crate::model::UsageFilter) 的 6 个可选维按 `$2..$7` **顺序**绑定到查询。
    /// org（`$1`）由各方法自绑。集中此处保证「占位符顺序 ↔ 绑定顺序」单一真源（错位即全错）。
    fn bind_usage_filter<'q, O>(
        &self,
        q: sqlx::query::QueryAs<'q, sqlx::Postgres, O, sqlx::postgres::PgArguments>,
        f: &crate::model::UsageFilter,
    ) -> sqlx::query::QueryAs<'q, sqlx::Postgres, O, sqlx::postgres::PgArguments> {
        q.bind(self.org.0.clone())
            .bind(f.since)
            .bind(f.until)
            .bind(f.model.clone())
            .bind(f.provider.clone())
            .bind(f.project_id.clone())
            .bind(f.virtual_key_id.clone())
    }

    // ───────────────── 企业 P1（plan W4 / 契约 D3）：join code 管理 ─────────────────

    /// 签发 join code：层级校验同 `create_virtual_key`（`EXISTS` 守 project∈team∈org），
    /// 同事务写 `org.joincode.create` 审计。明文由调用方（gateway 签发服务）生成并持有，
    /// 这里只落 `code_hash`——明文/hash 都不进 [`JoinCode`]（结构体无该列，杜绝误序列化）。
    /// `expires_in_secs` ∈ [3600, 7776000] 由调用方校验；过期判定用服务端时钟。
    #[allow(clippy::too_many_arguments)] // code 9 列（id/team/project/hash/白名单/label/有效期/签发者）+ self。
    pub async fn create_join_code(
        &self,
        id: &str,
        team_id: &TeamId,
        project_id: &ProjectId,
        code_hash: &str,
        allowed_models: &[String],
        label: &str,
        expires_in_secs: i64,
        created_by: &str,
    ) -> Result<JoinCode> {
        let mut tx = self.pool.begin().await?;
        let code = sqlx::query_as::<_, JoinCode>(
            "INSERT INTO org_join_code
                 (id, org_id, team_id, project_id, code_hash, allowed_models, label, created_by, expires_at)
                 SELECT $1, $2, $3, $4, $5, $6, $7, $8, now() + make_interval(secs => $9)
                 WHERE EXISTS (SELECT 1 FROM project WHERE id = $4 AND team_id = $3 AND org_id = $2)
             RETURNING *",
        )
        .bind(id)
        .bind(&self.org.0)
        .bind(&team_id.0)
        .bind(&project_id.0)
        .bind(code_hash)
        .bind(allowed_models)
        .bind(label)
        .bind(created_by)
        .bind(expires_in_secs)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            TenancyError::CrossTenant(format!(
                "project {project_id} / team {team_id} 不同属 org {}",
                self.org
            ))
        })?;
        Self::audit_in_tx(&mut tx, &self.org.0, created_by, "org.joincode.create", id).await?;
        tx.commit().await?;
        Ok(code)
    }

    /// 列本 org 全部 join code（管理面元数据）。列集 = [`JoinCode`] 结构体——**无 code_hash 列**，
    /// 明文/阴影面从类型层面就不可能外返（契约 D3：列表接口永不回 code/hash）。
    pub async fn list_join_codes(&self) -> Result<Vec<JoinCode>> {
        let codes = sqlx::query_as::<_, JoinCode>(
            "SELECT * FROM org_join_code WHERE org_id = $1 ORDER BY created_at DESC, id",
        )
        .bind(&self.org.0)
        .fetch_all(self.pool)
        .await?;
        Ok(codes)
    }

    /// 吊销 join code（幂等安全：已吊销/他租户/不存在 → `false`）；命中才同事务写审计。
    /// ⚠️ plan D4：吊销**不会**停用该 code 已兑换出的 vkey——丢响应恢复须先按 `used_by_vkey_id`
    /// 停用孤儿席位再重签，仅吊销堵不住已发出的席位。
    pub async fn revoke_join_code(&self, id: &str, actor: &str) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query(
            "UPDATE org_join_code SET revoked_at = now()
             WHERE id = $1 AND org_id = $2 AND revoked_at IS NULL",
        )
        .bind(id)
        .bind(&self.org.0)
        .execute(&mut *tx)
        .await?;
        let hit = r.rows_affected() > 0;
        if hit {
            Self::audit_in_tx(&mut tx, &self.org.0, actor, "org.joincode.revoke", id).await?;
        }
        tx.commit().await?;
        Ok(hit)
    }

    // ───────────────── 企业 P1（plan W5 / 契约 D5）：org profile ─────────────────

    /// 取本 org 的自定义策略档案行；无 → `None`（读侧回逻辑默认档案 revision=1 的
    /// `{"schemaVersion":1}`，**不入库**——plan D5：GET 不为默认档案写库）。
    /// `document` 以 `document::text` 取 JSONB 正则化文本 ⇒ 同 revision 逐字节相同。
    pub async fn get_org_profile(&self) -> Result<Option<OrgProfileRow>> {
        let row = sqlx::query_as::<_, OrgProfileRow>(
            "SELECT org_id, revision, document::text AS document, updated_at
             FROM org_profile WHERE org_id = $1",
        )
        .bind(&self.org.0)
        .fetch_optional(self.pool)
        .await?;
        Ok(row)
    }

    /// 整份替换策略档案（契约 D5）：revision 单调（首 PUT = 2，此后事务内 +1；绝不用 0/不复用）。
    /// `expected_revision` 乐观锁（并发管理员编辑防覆盖）：`Some(x)` 时无行要求 x==1（逻辑默认）、
    /// 有行要求 x==当前，不符 → [`ProfilePutError::Conflict`]（HTTP 409 revision_conflict）。
    /// 单事务：UPSERT + `org.profile.put` 审计。`document_json` 为**已过校验器**的正文 JSON 文本，
    /// 写入经 `CAST(.. AS jsonb)` 正则化（读回 `::text` 与同 revision 逐字节相同）。
    pub async fn put_org_profile(
        &self,
        document_json: &str,
        expected_revision: Option<i64>,
        actor: &str,
    ) -> std::result::Result<OrgProfileRow, ProfilePutError> {
        let mut tx = self.pool.begin().await?;
        // ① 锁定/读取当前行（FOR UPDATE 串行化并发编辑；无行则两个并发首 PUT 都读到 None）。
        let cur: Option<i64> =
            sqlx::query_scalar("SELECT revision FROM org_profile WHERE org_id = $1 FOR UPDATE")
                .bind(&self.org.0)
                .fetch_optional(&mut *tx)
                .await?;
        // ② 乐观锁判定（契约 D5）：无行期待默认（None/1）才放行；有行期待值须等于当前。
        let expected_ok = match (cur, expected_revision) {
            (None, None) | (None, Some(1)) => true,
            (None, Some(_)) => false,
            (Some(_), None) => true,
            (Some(c), Some(e)) => c == e,
        };
        if !expected_ok {
            return Err(ProfilePutError::Conflict { current: cur });
        }
        // ③ 写入：有行 → 条件 UPDATE（行锁在手，revision 单调 +1）；无行 → INSERT revision=2
        //（并发首 PUT 的竞争窗口由唯一索引兜底：撞线方按 Conflict 报出对手刚提交的 revision）。
        let row = if cur.is_some() {
            sqlx::query_as::<_, OrgProfileRow>(
                "UPDATE org_profile SET
                     revision = revision + 1,
                     document = CAST($2 AS jsonb),
                     updated_by = $3,
                     updated_at = now()
                 WHERE org_id = $1
                 RETURNING org_id, revision, document::text AS document, updated_at",
            )
            .bind(&self.org.0)
            .bind(document_json)
            .bind(actor)
            .fetch_one(&mut *tx)
            .await?
        } else {
            match sqlx::query_as::<_, OrgProfileRow>(
                "INSERT INTO org_profile (org_id, revision, document, updated_by)
                 VALUES ($1, 2, CAST($2 AS jsonb), $3)
                 RETURNING org_id, revision, document::text AS document, updated_at",
            )
            .bind(&self.org.0)
            .bind(document_json)
            .bind(actor)
            .fetch_one(&mut *tx)
            .await
            {
                Ok(row) => row,
                Err(e) if is_unique_violation(&e) => {
                    let current = sqlx::query_scalar::<_, i64>(
                        "SELECT revision FROM org_profile WHERE org_id = $1",
                    )
                    .bind(&self.org.0)
                    .fetch_one(&mut *tx)
                    .await?;
                    return Err(ProfilePutError::Conflict {
                        current: Some(current),
                    });
                }
                Err(e) => return Err(e.into()),
            }
        };
        Self::audit_in_tx(
            &mut tx,
            &self.org.0,
            actor,
            "org.profile.put",
            &row.revision.to_string(),
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    // ───────────────── 企业 P1（plan W6 / 契约 D6）：外部审计事件摄取 ─────────────────

    /// 批量摄取外部审计事件：**单事务单语句**（`unnest` 列式绑定），任一行 DB 约束违反
    ///（如链三列同有同无 CHECK）→ 整批 `Err`、零新增。seq-hash@1 重推经唯一索引
    /// `(org_id, virtual_key_id, family, chain_seq, chain_hash)` `ON CONFLICT DO NOTHING` 兜底——
    /// none 模式三链列全 NULL、PG 唯一索引对 NULL 互异 ⇒ 永不冲突、`duplicates` 恒 0。
    /// 返回 `(accepted, duplicates)`，两者之和 == 输入条数（确认回体 `{"accepted":N,"duplicates":K}` 的不变量）。
    /// org 取自作用域；行内 vkey/team/project 由调用方从认证态 `TenantContext` 快照填入
    ///（服务端不信客户端自报）。**不验链**——P1 只保存外部锚点（plan D6）。
    pub async fn insert_external_events(
        &self,
        rows: &[NewExternalEvent],
    ) -> std::result::Result<(u64, u64), sqlx::Error> {
        if rows.is_empty() {
            return Ok((0, 0)); // 上游校验器已拒空批；此处兜底恒等式。
        }
        let n = rows.len();
        let mut orgs: Vec<&str> = Vec::with_capacity(n);
        let mut vks: Vec<&str> = Vec::with_capacity(n);
        let mut teams: Vec<&str> = Vec::with_capacity(n);
        let mut projs: Vec<&str> = Vec::with_capacity(n);
        let mut families: Vec<&str> = Vec::with_capacity(n);
        let mut pvs: Vec<&str> = Vec::with_capacity(n);
        let mut seqs: Vec<Option<i64>> = Vec::with_capacity(n);
        let mut hashes: Vec<Option<String>> = Vec::with_capacity(n);
        let mut prevs: Vec<Option<String>> = Vec::with_capacity(n);
        let mut poss: Vec<Option<String>> = Vec::with_capacity(n);
        let mut sess: Vec<Option<String>> = Vec::with_capacity(n);
        let mut payloads: Vec<&str> = Vec::with_capacity(n);
        for r in rows {
            orgs.push(&self.org.0);
            vks.push(&r.virtual_key_id);
            teams.push(&r.team_id);
            projs.push(&r.project_id);
            families.push(&r.family);
            pvs.push(&r.payload_version);
            match &r.chain {
                Some((seq, hash, prev)) => {
                    seqs.push(Some(*seq));
                    hashes.push(Some(hash.clone()));
                    prevs.push(Some(prev.clone()));
                }
                None => {
                    seqs.push(None);
                    hashes.push(None);
                    prevs.push(None);
                }
            }
            poss.push(r.client_position_id.clone());
            sess.push(r.client_session_id.clone());
            payloads.push(&r.payload);
        }
        let inserted: Vec<i64> = sqlx::query_scalar(
            "INSERT INTO audit_external_event
                 (org_id, virtual_key_id, team_id, project_id, family, payload_version,
                  chain_seq, chain_hash, chain_prev, client_position_id, client_session_id, payload)
             SELECT org, vk, team, proj, family, pv, seq, h, prev, pos, ses, CAST(pl AS jsonb)
             FROM unnest(
                 $1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[],
                 $7::bigint[], $8::text[], $9::text[], $10::text[], $11::text[], $12::text[]
             ) AS t(org, vk, team, proj, family, pv, seq, h, prev, pos, ses, pl)
             ON CONFLICT DO NOTHING
             RETURNING id",
        )
        .bind(&orgs)
        .bind(&vks)
        .bind(&teams)
        .bind(&projs)
        .bind(&families)
        .bind(&pvs)
        .bind(&seqs)
        .bind(&hashes)
        .bind(&prevs)
        .bind(&poss)
        .bind(&sess)
        .bind(&payloads)
        .fetch_all(self.pool)
        .await?;
        let accepted = inserted.len() as u64;
        Ok((accepted, rows.len() as u64 - accepted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    /// 非触库单测：隔离收口须**携带传入的 org 根 id**（用 `connect_lazy` 惰性构造连接池，仅需 Tokio
    /// 上下文、不发起任何连接，因为 `scope()` / `org()` 不产生查询）。这把「OrgScope 绑定的就是调用方
    /// 指定的租户」钉成离线可验证 —— 触库越权矩阵见 `tests/isolation_matrix.rs`（env-gated）。
    #[tokio::test]
    async fn scope_carries_org_id_without_touching_db() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://invalid/db")
            .expect("connect_lazy 仅构造、不触库，不应失败");
        let store = TenantStore::new(pool);
        let scope = store.scope(OrgId("acme".to_string()));
        assert_eq!(
            scope.org(),
            &OrgId("acme".to_string()),
            "OrgScope 必须携带传入的 org 根 id（隔离收口的绑定源）"
        );
    }

    /// F0/P0-4 启动语义：`is_transient` 分类——**连接超时/IO 断/池关**（暂态依赖故障、可自愈）为真，
    /// 认证错/库不存在/行缺失（确定性失败、配置坏）为假。启动期据此区分「依赖抖动降级起」vs「fail-fast」。
    #[test]
    fn is_transient_classifies_connection_vs_deterministic() {
        use crate::TenancyError;
        assert!(TenancyError::Db(sqlx::Error::PoolTimedOut).is_transient());
        assert!(TenancyError::Db(sqlx::Error::PoolClosed).is_transient());
        // 确定性失败：不是暂态 → 启动期 fail-fast（配置坏），不静默降级。
        assert!(!TenancyError::Db(sqlx::Error::RowNotFound).is_transient());
        assert!(!TenancyError::CrossTenant("x".into()).is_transient());
        assert!(!TenancyError::BudgetConstraint("x".into()).is_transient());
    }

    /// F0/P0-4 启动语义：`ping` 撞死端口（连接被拒）→ **暂态错**（`is_transient`=真）——启动期据此
    /// 跳过迁移、降级启动而非 fail-fast panic（PG 恢复后重启自愈）。死端口注入无需真 DB，跑标准 cargo test。
    #[tokio::test]
    async fn ping_dead_port_is_transient_not_fatal() {
        let store = TenantStore::connect_lazy("postgres://x:x@127.0.0.1:1/x")
            .expect("connect_lazy 仅构造、不触库");
        let err = store.ping().await.expect_err("死端口 ping 必失败");
        assert!(
            err.is_transient(),
            "连接被拒=暂态依赖故障，启动期应降级不 fail-fast，得到: {err:?}"
        );
    }

    /// 触库（env-gated）：`record_usage` 幂等（同 `inference_id` 不重复计）+ 四维聚合只见本租户行。
    #[tokio::test]
    #[ignore = "env-gated：需 DATABASE_URL + docker compose up"]
    async fn record_usage_isolates_and_dedups() {
        let url = std::env::var("DATABASE_URL").unwrap();
        let store = TenantStore::connect_lazy(&url).unwrap();
        store.migrate().await.unwrap();
        let acme = OrgId("acme-mtr".into());
        store.create_org(&acme, "acme").await.ok();
        let scope = store.scope(acme.clone());

        let rec = crate::model::InferenceUsage {
            inference_id: "inf-1".into(),
            org_id: "acme-mtr".into(),
            team_id: "t".into(),
            project_id: "p1".into(),
            virtual_key_id: "vk".into(),
            model: "qwen-max".into(),
            provider: Some("qwen".into()),
            upstream_model: None,
            input_tokens: 100,
            output_tokens: 50,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            billed_seconds: None,
            billed_characters: None,
            cost: Some(0.0012),
            currency: Some("cny".into()),
            price_provenance: Some("native_official".into()),
            created_at: chrono::Utc::now(),
        };
        scope.record_usage(&rec).await.unwrap();
        scope.record_usage(&rec).await.unwrap(); // 同 id 幂等

        let by_model = scope
            .aggregate_cost(crate::model::CostDimension::Model)
            .await
            .unwrap();
        assert_eq!(by_model.len(), 1, "幂等：同 inference_id 只一行");
        assert_eq!(by_model[0].key, "qwen-max");
        assert_eq!(by_model[0].requests, 1);

        // 他租户看不到
        let ghost = store.scope(OrgId("ghost-mtr".into()));
        assert!(
            ghost
                .aggregate_cost(crate::model::CostDimension::Model)
                .await
                .unwrap()
                .is_empty()
        );
        store.delete_org(&acme).await.ok();
    }

    /// 触库（env-gated）：`record_usage` 写入 `cache_write_tokens` 并能读回（P2b.1-ext 第 5 维落库）。
    #[tokio::test]
    #[ignore = "env-gated：需 DATABASE_URL + docker compose up"]
    async fn record_usage_persists_cache_write_tokens() {
        let url = std::env::var("DATABASE_URL").unwrap();
        let store = TenantStore::connect_lazy(&url).unwrap();
        store.migrate().await.unwrap();
        let org = OrgId("acme-cw".into());
        // 清掉上轮残留（含 RED 轮按默认 0 写入的行，经 org ON DELETE CASCADE），保证可重复。
        store.delete_org(&org).await.ok();
        store.create_org(&org, "acme").await.ok();
        let scope = store.scope(org.clone());

        let rec = crate::model::InferenceUsage {
            inference_id: "inf-cw-1".into(),
            org_id: "acme-cw".into(),
            team_id: "t".into(),
            project_id: "p1".into(),
            virtual_key_id: "vk".into(),
            model: "deepseek-chat".into(),
            provider: Some("deepseek".into()),
            upstream_model: None,
            input_tokens: 100,
            output_tokens: 50,
            reasoning_tokens: 0,
            cached_tokens: 80,
            cache_write_tokens: 20,
            billed_seconds: None,
            billed_characters: None,
            cost: Some(0.0012),
            currency: Some("cny".into()),
            price_provenance: Some("native_official".into()),
            created_at: chrono::Utc::now(),
        };
        scope.record_usage(&rec).await.unwrap();

        let verify_pool = PgPoolOptions::new().connect(&url).await.unwrap();
        let cw: i64 = sqlx::query_scalar(
            "SELECT cache_write_tokens FROM inference_usage WHERE inference_id = $1",
        )
        .bind("inf-cw-1")
        .fetch_one(&verify_pool)
        .await
        .unwrap();
        assert_eq!(cw, 20, "cache_write_tokens 应落库并读回");

        store.delete_org(&org).await.ok();
    }

    /// 触库（env-gated）：ADR 0017 TTS 按字符量纲（`billed_characters`）落库并经 `list_inferences` 读回。
    /// 钉死 INSERT/SELECT 的列对齐（新增列易错位）+ 读模型 `InferenceRecord.billed_characters` 解码。
    #[tokio::test]
    #[ignore = "env-gated：需 DATABASE_URL + docker compose up"]
    async fn record_usage_persists_billed_characters() {
        let url = std::env::var("DATABASE_URL").unwrap();
        let store = TenantStore::connect_lazy(&url).unwrap();
        store.migrate().await.unwrap();
        let org = OrgId("acme-chars".into());
        store.delete_org(&org).await.ok();
        store.create_org(&org, "acme").await.ok();
        let scope = store.scope(org.clone());

        let rec = crate::model::InferenceUsage {
            inference_id: "inf-chars-1".into(),
            org_id: "acme-chars".into(),
            team_id: "t".into(),
            project_id: "p1".into(),
            virtual_key_id: "vk".into(),
            model: "mimo-v2.5-tts".into(),
            provider: None,       // genmedia 旁路 TZ
            upstream_model: None, // genmedia concrete 模型名，无别名回落
            input_tokens: 136,
            output_tokens: 25,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            billed_seconds: None,
            billed_characters: Some(12_000), // 朗读 12000 字
            cost: None,                      // 历史无价存量行 → cost NULL（对账时可据新价重算）
            currency: None,
            price_provenance: None,
            created_at: chrono::Utc::now(),
        };
        scope.record_usage(&rec).await.unwrap();

        // 别名计费可追溯（migration 0017）：一条「影射 Claude」别名 chat 行，upstream_model=Some，验其
        // 经 INSERT/SELECT 新列落库并读回（钉死列对齐 + `InferenceRecord.upstream_model` 解码）。
        let alias_rec = crate::model::InferenceUsage {
            inference_id: "inf-alias-1".into(),
            org_id: "acme-chars".into(),
            team_id: "t".into(),
            project_id: "p1".into(),
            virtual_key_id: "vk".into(),
            model: "claude-sonnet-5".into(), // 入口别名（归因不变）
            provider: None,
            upstream_model: Some("deepseek-v4-flash".into()), // 落账当时实际后端
            input_tokens: 100,
            output_tokens: 50,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            billed_seconds: None,
            billed_characters: None,
            cost: Some(0.0012),
            currency: Some("cny".into()),
            price_provenance: Some("native_official".into()),
            created_at: chrono::Utc::now(),
        };
        scope.record_usage(&alias_rec).await.unwrap();

        // 经读模型读回（覆盖 list_inferences SELECT 的新列）。
        let rows = scope
            .list_inferences(&crate::model::UsageFilter::default(), 10)
            .await
            .unwrap();
        let got = rows
            .iter()
            .find(|r| r.inference_id == "inf-chars-1")
            .expect("应能读回该行");
        assert_eq!(
            got.billed_characters,
            Some(12_000),
            "billed_characters 应落库并经读模型读回"
        );
        assert_eq!(got.billed_seconds, None);
        assert_eq!(got.cost, None, "免费期 cost 仍 NULL");
        assert_eq!(
            got.upstream_model, None,
            "genmedia concrete 行 upstream_model 落 NULL"
        );
        let alias = rows
            .iter()
            .find(|r| r.inference_id == "inf-alias-1")
            .expect("应能读回别名行");
        assert_eq!(alias.model, "claude-sonnet-5", "归因仍记入口别名");
        assert_eq!(
            alias.upstream_model.as_deref(),
            Some("deepseek-v4-flash"),
            "别名行 upstream_model 落库并读回真实后端"
        );

        store.delete_org(&org).await.ok();
    }

    /// 触库（env-gated）：生成 job 生命周期——insert→get→mark_running→finalize_succeeded（**并发幂等**：
    /// 二次 finalize 返 false）+ org 隔离 + 失败终态。
    #[tokio::test]
    #[ignore = "env-gated：需 DATABASE_URL + docker compose up"]
    async fn generation_job_lifecycle_and_idempotency() {
        let url = std::env::var("DATABASE_URL").unwrap();
        let store = TenantStore::connect_lazy(&url).unwrap();
        store.migrate().await.unwrap();
        let org = OrgId("acme-gj".into());
        store.delete_org(&org).await.ok();
        store.create_org(&org, "acme").await.ok();
        let scope = store.scope(org.clone());

        let job = crate::model::NewGenerationJob {
            job_id: "gen_job1".into(),
            team_id: "t".into(),
            project_id: "p1".into(),
            virtual_key_id: "vk".into(),
            model: "doubao-seedance-2-0-260128".into(),
            upstream_ref: "cgt-upstream-xyz".into(),
            duration_seconds: Some(8), // ADR 0017 D4 按秒计费量纲：落 submit、success 读回
            billing_family: Some("seedance".into()), // L2b review P1：submit-time family 持久，poll 据此计费
            expires_at: Utc::now() + chrono::Duration::days(7),
        };
        scope.insert_generation_job(&job).await.unwrap();
        scope.insert_generation_job(&job).await.unwrap(); // 同 job_id 幂等

        let got = scope.get_generation_job("gen_job1").await.unwrap().unwrap();
        assert_eq!(got.status, "pending");
        assert_eq!(got.upstream_ref, "cgt-upstream-xyz");
        assert!(got.artifact_s3_key.is_none());
        assert_eq!(got.duration_seconds, Some(8), "时长量纲应落库并读回");
        assert_eq!(
            got.billing_family.as_deref(),
            Some("seedance"),
            "submit-time family 应落库并读回（poll 据此计费）"
        );

        // pending → running（条件式，二次不再迁移）
        assert!(scope.mark_generation_job_running("gen_job1").await.unwrap());
        assert!(
            !scope.mark_generation_job_running("gen_job1").await.unwrap(),
            "已 running 再 mark 不应迁移"
        );

        // running → succeeded：仅一次赢得迁移（并发轮询幂等防重复计费/转存）
        assert!(
            scope
                .finalize_generation_job_succeeded(
                    "gen_job1",
                    "acme-gj/genmedia/gen_job1/0",
                    246840
                )
                .await
                .unwrap(),
            "首次 finalize 应赢得迁移"
        );
        assert!(
            !scope
                .finalize_generation_job_succeeded(
                    "gen_job1",
                    "acme-gj/genmedia/gen_job1/0",
                    246840
                )
                .await
                .unwrap(),
            "二次 finalize 不应再迁移（幂等）"
        );
        let done = scope.get_generation_job("gen_job1").await.unwrap().unwrap();
        assert_eq!(done.status, "succeeded");
        assert_eq!(done.output_tokens, 246840);
        assert_eq!(
            done.artifact_s3_key.as_deref(),
            Some("acme-gj/genmedia/gen_job1/0")
        );

        // 已 succeeded 不可被失败终态覆盖（终态不回退）
        assert!(
            !scope
                .finalize_generation_job_terminal("gen_job1", "failed", Some("late"))
                .await
                .unwrap(),
            "终态 succeeded 不应被 failed 覆盖"
        );

        // 另一 job：直接落失败终态
        let job2 = crate::model::NewGenerationJob {
            job_id: "gen_job2".into(),
            upstream_ref: "cgt-2".into(),
            ..job.clone()
        };
        scope.insert_generation_job(&job2).await.unwrap();
        assert!(
            scope
                .finalize_generation_job_terminal("gen_job2", "failed", Some("moderation"))
                .await
                .unwrap()
        );
        let f = scope.get_generation_job("gen_job2").await.unwrap().unwrap();
        assert_eq!(f.status, "failed");
        assert_eq!(f.error_detail.as_deref(), Some("moderation"));
        assert_eq!(f.output_tokens, 0, "失败 job 不计 token");

        // 他租户看不到本 org 的 job（F5.4 隔离）
        let ghost = store.scope(OrgId("ghost-gj".into()));
        assert!(
            ghost
                .get_generation_job("gen_job1")
                .await
                .unwrap()
                .is_none()
        );

        store.delete_org(&org).await.ok();
    }

    /// 构造一条 `InferenceUsage`（读侧触库测试夹具，减样板）。
    fn usage_row(
        id: &str,
        org: &str,
        model: &str,
        provider: Option<&str>,
        cost: Option<f64>,
        currency: Option<&str>,
    ) -> crate::model::InferenceUsage {
        crate::model::InferenceUsage {
            inference_id: id.into(),
            org_id: org.into(),
            team_id: "t".into(),
            project_id: "p1".into(),
            virtual_key_id: "vk".into(),
            model: model.into(),
            provider: provider.map(Into::into),
            upstream_model: None,
            input_tokens: 100,
            output_tokens: 50,
            reasoning_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            billed_seconds: None,
            billed_characters: None,
            cost,
            currency: currency.map(Into::into),
            price_provenance: currency.map(|_| "native_official".into()),
            created_at: chrono::Utc::now(),
        }
    }

    /// 触库（env-gated）：P1 读侧四查询——概览按币种聚合 + 缺价计数、明细倒序+过滤、归因按维度×币种、
    /// 时序归桶；且全部经 `OrgScope` 行级隔离（他租户读空）。
    #[tokio::test]
    #[ignore = "env-gated：需 DATABASE_URL + docker compose up"]
    async fn usage_read_queries_aggregate_and_isolate() {
        use crate::model::{CostDimension, TimeBucket, UsageFilter};

        let url = std::env::var("DATABASE_URL").unwrap();
        let store = TenantStore::connect_lazy(&url).unwrap();
        store.migrate().await.unwrap();
        let org = OrgId("acme-read".into());
        store.delete_org(&org).await.ok();
        store.create_org(&org, "acme").await.ok();
        let scope = store.scope(org.clone());

        // 两条已计价（cny,provider=qwen）+ 一条缺价（cost/currency NULL,**provider 也 NULL**——
        // 既验缺价归桶,又验 codex P2:NULL provider 归一为 'unknown' 桶且可按 provider=unknown 下钻）。
        scope
            .record_usage(&usage_row(
                "r-1",
                "acme-read",
                "qwen-max",
                Some("qwen"),
                Some(0.30),
                Some("cny"),
            ))
            .await
            .unwrap();
        scope
            .record_usage(&usage_row(
                "r-2",
                "acme-read",
                "qwen-plus",
                Some("qwen"),
                Some(0.20),
                Some("cny"),
            ))
            .await
            .unwrap();
        scope
            .record_usage(&usage_row("r-3", "acme-read", "qwen-max", None, None, None))
            .await
            .unwrap();

        // 概览：3 请求、token 合计、缺价 1、cny 成本 0.5（绝不混入缺价行）。
        let summary = scope.usage_summary(&UsageFilter::default()).await.unwrap();
        assert_eq!(summary.totals.requests, 3);
        assert_eq!(summary.totals.input_tokens, 300);
        assert_eq!(summary.totals.unpriced_requests, 1, "缺价行单独计");
        assert_eq!(summary.cost_by_currency.len(), 1, "仅一种币种桶");
        assert_eq!(summary.cost_by_currency[0].currency, "cny");
        assert!(
            (summary.cost_by_currency[0].total_cost - 0.5).abs() < 1e-9,
            "cny 成本 = 0.30 + 0.20"
        );
        assert_eq!(summary.cost_by_currency[0].requests, 2);

        // 明细：倒序 3 行；按 model 过滤只剩 qwen-max 两行。
        let all = scope
            .list_inferences(&UsageFilter::default(), 100)
            .await
            .unwrap();
        assert_eq!(all.len(), 3);
        let filtered = scope
            .list_inferences(
                &UsageFilter {
                    model: Some("qwen-max".into()),
                    ..Default::default()
                },
                100,
            )
            .await
            .unwrap();
        assert_eq!(filtered.len(), 2, "model 过滤命中 qwen-max 两行");
        assert!(filtered.iter().all(|r| r.model == "qwen-max"));

        // 归因（按 model × 币种）：qwen-max 出两桶（cny 已计价 + NULL 缺价）、qwen-plus 一桶。
        let by_model = scope
            .cost_breakdown(CostDimension::Model, &UsageFilter::default())
            .await
            .unwrap();
        let qmax_cny = by_model
            .iter()
            .find(|b| b.key == "qwen-max" && b.currency.as_deref() == Some("cny"))
            .expect("qwen-max/cny 桶");
        assert_eq!(qmax_cny.requests, 1);
        assert!(
            by_model
                .iter()
                .any(|b| b.key == "qwen-max" && b.currency.is_none()),
            "qwen-max 缺价行进 currency=NULL 桶"
        );

        // 归因（按 provider × 币种）+ codex P2 下钻闭环：NULL provider 显示为 `unknown` 桶,
        // 且按 `provider=unknown` 过滤明细能命中那条 NULL-provider 行（桶键 ↔ 过滤值往返一致）。
        let by_provider = scope
            .cost_breakdown(CostDimension::Provider, &UsageFilter::default())
            .await
            .unwrap();
        assert!(
            by_provider.iter().any(|b| b.key == "unknown"),
            "NULL provider 应归一为 unknown 桶"
        );
        assert!(
            by_provider.iter().any(|b| b.key == "qwen"),
            "qwen provider 桶应在"
        );
        let unknown_rows = scope
            .list_inferences(
                &UsageFilter {
                    provider: Some("unknown".into()),
                    ..Default::default()
                },
                100,
            )
            .await
            .unwrap();
        assert_eq!(
            unknown_rows.len(),
            1,
            "provider=unknown 应下钻命中那条 NULL-provider 行（codex P2）"
        );
        assert_eq!(unknown_rows[0].inference_id, "r-3");
        assert!(
            unknown_rows[0].provider.is_none(),
            "命中的就是 NULL provider 行"
        );
        let qwen_rows = scope
            .list_inferences(
                &UsageFilter {
                    provider: Some("qwen".into()),
                    ..Default::default()
                },
                100,
            )
            .await
            .unwrap();
        assert_eq!(qwen_rows.len(), 2, "provider=qwen 命中两条真 provider 行");

        // 时序：当日至少一桶、请求合计为 3。
        let series = scope
            .usage_series(&UsageFilter::default(), TimeBucket::Day)
            .await
            .unwrap();
        assert!(!series.is_empty(), "应至少一桶");
        assert_eq!(
            series.iter().map(|p| p.requests).sum::<i64>(),
            3,
            "时序请求合计 = 3"
        );

        // 行级隔离：他租户读全空。
        let ghost = store.scope(OrgId("ghost-read".into()));
        assert_eq!(
            ghost
                .usage_summary(&UsageFilter::default())
                .await
                .unwrap()
                .totals
                .requests,
            0
        );
        assert!(
            ghost
                .list_inferences(&UsageFilter::default(), 100)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            ghost
                .cost_breakdown(CostDimension::Model, &UsageFilter::default())
                .await
                .unwrap()
                .is_empty()
        );

        store.delete_org(&org).await.ok();
    }
}

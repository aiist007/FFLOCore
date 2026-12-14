//! L0 控制面鉴权 —— `/admin/*` 角色感知 bearer 门（RBAC，ADR 0009 → **0014**；承 P2b.5 单 token 门）。
//!
//! **fail-closed 默认关**（用户拍板）：未配**任何** admin token → 拒绝全部 `/admin/*`（403）。
//! 配了则按**能力表**放行：presented `Authorization: Bearer <token>` 解析出角色（与各角色配置值**常量时
//! 比较**、取匹配中**任一**命中），再按本请求路由（`MatchedPath` 模式 + 方法）查所需「能力」——角色授予该
//! 能力则放行；token 无/错 → 401；角色无此能力 → 403。常量时比较手写（零依赖）。
//!
//! ## ADR 0014：从单调阶梯升为「能力表 + 公共只读基线」
//!
//! 0009 的三级**单调** `Auditor < Operator < Superadmin` 只刻画了一条轴，且把「财务（看钱）」与「审计
//!（看日志）」混在 auditor 一档、把「内容读取」裹进常驻角色。0014 拆开：
//!
//! - **功能角色（[`AdminRole`]，非单调、平行）**：审计 `Auditor`（看审计日志 + 用量/成本，只读监督）/
//!   运维 `Operator`（管基础设施 + 单租户结构）/ 超管 `Superadmin`（含 GDPR/BYOK 强权）。原独立的「财务
//!   （Finance）」档已并入：看钱能力（[`Capability::ReadFinance`]）现归 `Operator`/`Owner`/`Superadmin`，
//!   并下放给 `Auditor` 作只读监督方。共享一条**低敏只读基线**（[`Capability::ReadCatalog`]：
//!   模型/组织/留存配置/汇总——所有角色可读，使控制台导航对各角色都成立）。
//! - **内容读取走 break-glass（D-PRIV，正交于角色阶梯）**：留存语料检索/读记录/回放**不再是任何常驻角色
//!   （含 superadmin）的默认能力**，须持每次审批动态颁发的短命 break-glass key（`bgk_…`；静态
//!   `FFLOCORE_ADMIN_TOKEN_CONTENT_READ` 已废弃，见 ADR 0014 #243）方可放行、且 handler **强制落审计**。
//!   授权判定 = [`required_access`]（单一真源、纯函数、可单测）。

use axum::{
    extract::{FromRequestParts, MatchedPath, RawPathParams, Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::Response,
};
use fflocore_config::GatewayConfig;
use fflocore_types::OrgId;

use crate::state::AppState;

/// 控制面功能角色（ADR 0014 D4）。**非单调**——派生 `PartialEq`/`Eq` 仅供相等判定，**不**派生 `Ord`：
/// 授权由 [`AdminRole::grants`] 的能力表判定（不再 `role >= 阈值`）。`Operator`/`Superadmin` 仍是
/// 审计+财务+只读的超集（原独立「财务」档已并入运维看钱 + 审计只读看钱）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminRole {
    /// 只读监督员：看审计日志（谁在何时干了什么）+ 用量/成本（只读）+ 低敏目录基线。
    /// **不看内容、不改任何东西**。
    Auditor,
    /// 运维：发现向导 / 热重载 / 凭证 / 路由 / 单租户结构（审计+财务+只读的超集，不含 GDPR/BYOK 强权）。
    Operator,
    /// Tenant-Owner（ADR 0015 Step 2b，**仅租户侧**）：客户公司本 org **最高权**——运维超集（结构写 / 留存
    /// 档位 / 读财务+审计）+ 自助签发/吊销本 org **下级**凭证（[`Capability::ManageOrgCredentials`]）。
    /// **无平台强权**（GDPR/BYOK/providers/routing/reload/跨租户恒属平台 env token）；owner 名额由平台超管
    /// bootstrap（不可自签 owner，执法在签发白名单 + 能力表）。**绝非** [`Superadmin`](AdminRole::Superadmin)。
    Owner,
    /// 超管（**平台**，跨租户）：全部功能能力，含 GDPR 被遗忘权删除、BYOK/挖掘 opt-in 数据驻留强权。
    Superadmin,
}

/// 控制面**能力**（ADR 0014：角色 → 能力集，路由 → 所需能力）。授权 = 「presented 角色是否授予本路由
/// 所需能力」。内容读取是正交的 break-glass（[`Access::ContentRead`]），**不在**本能力集内——任何角色都
/// 不授予它。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    /// 低敏只读基线：模型目录 / 组织清单 / live-models / 留存配置 / 留存汇总+导出（**所有**角色可读）。
    ReadCatalog,
    /// 读审计日志（`GET /admin/audit/{org}`）。
    ReadAudit,
    /// 读钱：预算 / 用量 / 成本 / 对账 / 调用明细（审计只读监督 + 运维 + Owner + 超管）。
    ReadFinance,
    /// 运维：基础设施（provider/凭证/重载/路由）+ 单租户结构（org/team/vkey/budget 写、改名）。
    Operate,
    /// 管理本 org 的**租户管理凭证**（签发/列出/吊销 admin-credentials；ADR 0015 Step 2b）。授予方=**平台
    /// 超管**（跨租户 bootstrap，含可签 owner）+ **租户 Owner**（自助管本 org 下级，org 谓词限本 org）。
    /// 刻意**独立于** [`Admin`](Capability::Admin)：Owner 拿此能力但**不**拿 GDPR/BYOK 强权。
    ManageOrgCredentials,
    /// 审批 break-glass 内容读取请求（ADR 0015 Step 2c / D6）：同意平台**限时读本 org 留存内容**。
    /// **仅租户 Owner 授予**——consent 必须来自租户；平台（**含超管**）刻意**不**授予（否则可自我审批、破坏
    /// 同意语义）。这是能力表里唯一**超管非超集**的能力，故意为之（见 [`grants`](AdminRole::grants) 注 + 测试）。
    ApproveBreakGlass,
    /// 读本组织留存**内容**（检索 / 读记录 / 回放 / recalibrate；ADR 0015 Step 2c→Owner 直读）。**仅租户
    /// Owner 授予**——Owner 是本组织数据主，读自有内容无需 break-glass，故不必「向自己申请」。平台（**含
    /// 超管**）刻意**不**授予：平台读租户内容仍须持 content-read token 经 break-glass + Owner 审批（D-PRIV
    /// 不变）。与 [`Capability::ApproveBreakGlass`] 同为**超管非超集**项。判定见 [`Access::ContentRead`] 的租户分支。
    ReadContent,
    /// 超管强权：GDPR 级联删除 / BYOK 覆盖 / 挖掘 opt-in（数据驻留与不可逆动作）。
    Admin,
}

impl Capability {
    /// 机器名（有界 `&'static str`）。供 [`crate::admin::get_me`] 身份内省回显，前端按此门控 UI（与
    /// [`required_access`] 的能力判定同源，单一真源）。**不含** break-glass 内容读（那是正交 [`Access::ContentRead`]）。
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::ReadCatalog => "read_catalog",
            Capability::ReadAudit => "read_audit",
            Capability::ReadFinance => "read_finance",
            Capability::Operate => "operate",
            Capability::ManageOrgCredentials => "manage_org_credentials",
            Capability::ApproveBreakGlass => "approve_break_glass",
            Capability::ReadContent => "read_content",
            Capability::Admin => "admin",
        }
    }

    /// 全部能力（稳定顺序，供 [`AdminRole::capabilities`] 过滤）。
    pub const ALL: [Capability; 8] = [
        Capability::ReadCatalog,
        Capability::ReadAudit,
        Capability::ReadFinance,
        Capability::Operate,
        Capability::ManageOrgCredentials,
        Capability::ApproveBreakGlass,
        Capability::ReadContent,
        Capability::Admin,
    ];
}

/// 本请求所需的访问门（[`required_access`] 的输出）：要么需某项角色**能力**，要么需 break-glass **内容读取**。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// 需某角色授予 [`Capability`]（按 [`AdminRole::grants`] 判）。
    Capability(Capability),
    /// 需某角色授予**任一** [`Capability`]（OR 语义：角色持其一即放行）。
    /// 用于同一端点对多种角色开放不同能力路径（如 per-org 上游凭证：Operator=`Operate` ⊕ Owner=`ManageOrgCredentials`）。
    AnyCapability(Capability, Capability),
    /// 内容读取 break-glass（D-PRIV）：仅 content-read token 通过；**任何角色（含 superadmin）都不通过**。
    ContentRead,
}

/// break-glass 内容读取**已授权**标记（由 [`admin_authz`] 在 break-glass 颁发 key 校验通过后插入 req
/// extensions）。留存内容 handler 取 `Extension<ContentReadGrant>` 证明 break-glass 门已放行（而非角色门），
/// 并据其携带的**请求者**把审计 actor 标为 `break-glass:<requested_by>`（migration 0015；见
/// `admin::content_read_actor`）。`None` = 理论上不达的回退（无请求者归因）。
#[derive(Clone, Debug)]
pub struct ContentReadGrant(pub Option<String>);

/// 已授权请求的**审计 actor 前缀**（由 [`admin_authz`] 计算后插入 req extensions；ADR 0015 D5）。handler
/// 取 `Extension<AdminActor>` 落审计，无需再据角色拼串——平台/租户两种来源在中间件统一归一：
/// - **平台主体**：`<admin_actor>:<role>`（如 `ops-admin:superadmin`，沿用 0014 F2 格式，行为不变）。
/// - **租户主体**：`tenant:<org>:<role>:<label>`（归因到「哪个客户公司、哪个凭证」——补 0014 记不到租户的硬伤）。
#[derive(Clone, Debug)]
pub struct AdminActor(pub String);

impl AdminActor {
    /// 借出 actor 串（落审计 / 传 OrgScope CRUD）。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// 已授权请求的**结构化主体**（ADR 0015 Step 2b；由 [`admin_authz`] 在放行时连同 [`AdminActor`] 一并插入
/// req extensions）。绝大多数 handler 只读 [`AdminActor`] 串落审计、无需本结构；唯**租户管理凭证签发/吊销**
/// handler 取 `Extension<AdminPrincipal>` 判**签发者权限**（平台超管可签 owner+下级；租户 Owner 仅可签/吊
/// **下级**，不可碰 owner——防自我增生）。`Tenant` 携 `org` 仅作冗余记录，跨 org 约束已由中间件 F45 谓词强制。
#[derive(Clone, Debug)]
pub enum AdminPrincipal {
    /// 平台凭证（env token，跨租户、我方运维）。
    Platform { role: AdminRole },
    /// 租户凭证（DB 凭证，绑 org）。`label` 仅供 [`crate::admin::get_me`] 身份内省回显（与审计 actor 同源）；
    /// 签发/吊销 handler 只读 `role`/`org` 判权（跨 org 约束已由中间件 F45 谓词强制）。
    Tenant {
        role: AdminRole,
        org: OrgId,
        label: String,
    },
}

/// 路由的**归属作用域**（ADR 0015 D2.4：平台↔租户能力细分，单一真源、纯函数、可单测）。决定**租户凭证**
/// 能否触达本路由（平台凭证不受此约束——跨租户是我方运维语义）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteScope {
    /// **仅平台凭证可达**：基础设施（providers / 全局+单租户 routing / credentials / reload）、跨租户
    /// （orgs 列表 / 建租户根 / 留存全局配置）、强权（GDPR 删除 / BYOK / mining-optin）、break-glass 内容读、
    /// 签发/吊销租户凭证。**租户凭证一律 403**。
    PlatformOnly,
    /// **租户作用域**（路由含 `{org}`）：租户凭证须 `principal.org == path.org`（修 **F45**）+ 能力满足；
    /// 平台凭证跨租户放行。
    TenantScoped,
    /// **共享低敏目录**（无 `{org}`，如 models / live-models）：平台 + 任意租户均可读（无 org 谓词），
    /// 使控制台目录导航对租户凭证也成立。
    Shared,
}

impl AdminRole {
    /// 审计 actor 后缀标签（pilot 前复审 F2：admin 动作问责到角色级）。有界 `&'static str`。
    pub fn as_str(self) -> &'static str {
        match self {
            AdminRole::Auditor => "auditor",
            AdminRole::Operator => "operator",
            AdminRole::Owner => "owner",
            AdminRole::Superadmin => "superadmin",
        }
    }

    /// 角色是否授予某能力（ADR 0014 能力表，0015 Step 2b 增 Owner + ManageOrgCredentials）。`ReadCatalog`
    /// 为公共只读基线——**所有**角色授予；审计（只读监督）再叠看审计日志 + 看钱（`ReadFinance`，纯只读）；
    /// 运维/**Owner** 为审计+财务+只读+运维的超集；Owner 再叠 `ManageOrgCredentials`（自管本 org 凭证）；
    /// 超管再叠强权 `Admin`。
    /// **内容读取不在此表**（break-glass 正交，[`Access::ContentRead`] 单独判，含 superadmin 都不自动继承）。
    pub fn grants(self, cap: Capability) -> bool {
        use AdminRole::*;
        use Capability::*;
        match cap {
            // 公共低敏只读基线：所有角色可读（审计也要列 org 才能导航用量页）。
            ReadCatalog => true,
            // 读审计日志（治理）：审计（只读监督）+ Owner（本组织最高权）+ 超管。**运维不含**——运维是基础设施
            // 执行角色，审计日志属组织治理、不归运维（用户拍板；原含 Operator 已移除）。运维仍保留看钱（用量/成本）。
            ReadAudit => matches!(self, Auditor | Owner | Superadmin),
            // 看钱（用量/成本/对账/预算，只读）：运维/Owner/超管 + 审计（只读监督方，纯只读）。
            ReadFinance => matches!(self, Auditor | Operator | Owner | Superadmin),
            Operate => matches!(self, Operator | Owner | Superadmin),
            // 管本 org 凭证：平台超管（跨租户 bootstrap）+ 租户 Owner（自助管本 org 下级）。运维**不**含
            // （签发=授予访问权，属强动作，平台侧仍收紧到超管，与 2a 行为一致）。
            ManageOrgCredentials => matches!(self, Owner | Superadmin),
            // 审批 break-glass 内容读取（Step 2c / D6）：**仅 Owner**——consent 必须来自租户。平台（含超管）
            // 刻意不授予（否则平台可自我审批读内容、破坏「平台读租户内容须租户同意」语义）。超管非超集项。
            ApproveBreakGlass => matches!(self, Owner),
            // 读本组织留存内容（Step 2c→Owner 直读）：**仅 Owner**——数据主读自有内容免 break-glass。平台（含
            // 超管）不授予，仍须 content-read token 经 break-glass（D-PRIV 不变）。超管非超集项（同 ApproveBreakGlass）。
            ReadContent => matches!(self, Owner),
            Admin => matches!(self, Superadmin),
        }
    }

    /// 本角色授予的能力**机器名**集（按 [`Capability::ALL`] 稳定顺序）。供 [`crate::admin::get_me`] 回显，
    /// 前端据此门控导航/动作（与服务端 [`grants`](AdminRole::grants) 单一真源，免前端重复维护角色→能力表）。
    pub fn capabilities(self) -> Vec<&'static str> {
        Capability::ALL
            .iter()
            .filter(|c| self.grants(**c))
            .map(|c| c.as_str())
            .collect()
    }
}

/// 各角色的 bearer token（ADR 0009 D2 / 0014）。**内容读不再有静态 token**（migration 0015：废弃静态
/// `FFLOCORE_ADMIN_TOKEN_CONTENT_READ`，平台读租户内容改走每次审批动态颁发的 break-glass key）。
/// 解析来源见 [`AdminTokens::from_config`]；fail-closed：全 `None` → `/admin/*` 全拒（见 [`any_configured`]）。
///
/// [`any_configured`]: AdminTokens::any_configured
#[derive(Clone, Default)]
pub struct AdminTokens {
    auditor: Option<String>,
    operator: Option<String>,
    superadmin: Option<String>,
}

impl AdminTokens {
    /// 从 config 解析（ADR 0009 D2/D3 / 0014）：per-role env + 旧 `FFLOCORE_ADMIN_TOKEN`→superadmin 向后兼容。
    /// 显式 `FFLOCORE_ADMIN_TOKEN_SUPERADMIN` 优先；旧单 token 仅在无显式 superadmin 时回退为 superadmin
    ///（现有单 token 部署升级后**功能能力**不变：原 token 仍能做全部角色动作。**内容读取**改走 break-glass
    /// 动态 key（migration 0015）——平台须经请求 → Owner 审批 → 拿 key 方可读，不再有静态内容读 token）。
    pub fn from_config(config: &GatewayConfig) -> Self {
        let superadmin = config
            .admin_token_superadmin
            .clone()
            .or_else(|| config.admin_token.clone());
        Self {
            auditor: config.admin_token_auditor.clone(),
            operator: config.admin_token_operator.clone(),
            superadmin,
        }
    }

    /// 单 token = 超管（测试支撑装配 / 旧路径向后兼容）。
    pub fn single_superadmin(token: impl Into<String>) -> Self {
        Self {
            superadmin: Some(token.into()),
            ..Self::default()
        }
    }

    /// 是否配了**任何**角色 token。`false` → admin 面默认关、全拒 403（零信任）。
    pub fn any_configured(&self) -> bool {
        self.auditor.is_some() || self.operator.is_some() || self.superadmin.is_some()
    }

    /// 解析 presented token → 它匹配的角色（无匹配 → `None`）。遍历各已配**角色** token 做手写**常量时
    /// 比较**，命中即**返回第一个匹配**（AUTHZ-ROLE-MULTIMATCH-5：从「取最后一个匹配」改为 break 首匹配）。
    /// 部署应给三角色配互异 token（[`strength_violations`](AdminTokens::strength_violations) 在启动期强制
    /// 两两不等）；万一误配同值 token，遍历序 `auditor → operator → superadmin` 使 break 返回**最低权**
    /// （Auditor）而非最高权（Superadmin）——撞值走**降权 fail-safe**，非静默提权。命中「第几个候选」的
    /// timing 仅泄露角色（非机密，且只对持有该 token 者可测），可接受。
    pub fn role_for(&self, presented: &str) -> Option<AdminRole> {
        let p = presented.as_bytes();
        for (candidate, r) in [
            (&self.auditor, AdminRole::Auditor),
            (&self.operator, AdminRole::Operator),
            (&self.superadmin, AdminRole::Superadmin),
        ] {
            if let Some(tok) = candidate
                && constant_time_eq(p, tok.as_bytes())
            {
                return Some(r);
            }
        }
        None
    }

    /// 弱凭证卫检违规清单（SEC-SECRET-1 + AUTHZ-ROLE-MULTIMATCH-5）：逐个**已配（`Some`）**角色 token 查
    /// 占位/示例串、最小长度、最低熵，并查三角色 token **两两不等**。返回违规描述（空 = 通过）。纯函数、
    /// 不读 env、不 panic——执法（fail-fast/warn）在 [`enforce_admin_token_strength`]。未配的角色不触发
    /// （全空 → `/admin/*` 全拒仍由 [`any_configured`](AdminTokens::any_configured) 管）。
    pub fn strength_violations(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (label, tok) in [
            ("auditor", &self.auditor),
            ("operator", &self.operator),
            ("superadmin", &self.superadmin),
        ] {
            if let Some(t) = tok
                && let Some(why) = weak_secret_reason(t)
            {
                v.push(format!("{label} token {why}"));
            }
        }
        // 三角色 token 两两相等 → role_for 判定歧义（撞值即误配提权面，见 role_for 注）。
        for (a, ta, b, tb) in [
            ("auditor", &self.auditor, "operator", &self.operator),
            ("auditor", &self.auditor, "superadmin", &self.superadmin),
            ("operator", &self.operator, "superadmin", &self.superadmin),
        ] {
            if let (Some(x), Some(y)) = (ta, tb)
                && x == y
            {
                v.push(format!(
                    "{a} 与 {b} 的 token 相同（角色撞值 → 判定歧义/提权）"
                ));
            }
        }
        v
    }
}

/// 单个 secret 的弱点原因（`None` = 够强）：命中占位/示例串（复制 `.env.prod.example` / docker-compose 未
/// 替换即中招，如 `change-me*` / `fflocore_dev`）、过短、或过低熵（相异字符太少）→ `Some(原因)`。占位匹配
/// 大小写不敏感。SEC-SECRET-1 的强度判据单一真源，可单测。
fn weak_secret_reason(s: &str) -> Option<&'static str> {
    const MIN_LEN: usize = 16;
    let lower = s.to_ascii_lowercase();
    // 已知占位/示例串（仓库示例文件里的未替换值）。
    // ★`pantheon_dev` 必须保留★：2026-08 改名 sweep 曾把这条机械改成 `fflocore_dev`，但仓库里真实的
    // dev 口令字面值是**刻意保留**旧名的（docker-compose.yml 的 POSTGRES/CLICKHOUSE/MINIO_PASSWORD、
    // .env.example 的 DATABASE_URL 等 9 处至今仍是 `pantheon_dev`）——于是这道闸拦的串仓里不存在、
    // 仓里存在的串不拦了。裸 `pantheon_dev`（12 字符）还有下面的长度闸兜住，但 ≥16 字符的派生
    //（如 `pantheon_dev_admin_2026`）改名前拒启动、改名后三道闸全过。两个串都留，随占位值的实际
    // 取值走，不随项目名走。
    const PLACEHOLDERS: &[&str] = &[
        "change-me",
        "changeme",
        "pantheon_dev",
        "fflocore_dev",
        "replace",
        "placeholder",
        "example",
        "your-token",
    ];
    if PLACEHOLDERS.iter().any(|p| lower.contains(p)) {
        return Some("是占位/示例串（未替换）");
    }
    if s.len() < MIN_LEN {
        return Some("过短（< 16 字符）");
    }
    // 低熵：相异字节 < 6（挡 `aaaaaaaaaaaaaaaa` / `1234123412341234` 类）。
    let distinct = {
        let mut b: Vec<u8> = s.bytes().collect();
        b.sort_unstable();
        b.dedup();
        b.len()
    };
    if distinct < 6 {
        return Some("熵过低（相异字符 < 6）");
    }
    None
}

/// 启动期弱凭证卫检**执法**（SEC-SECRET-1 + AUTHZ-ROLE-MULTIMATCH-5）。**仅生产入口 `main` 调用**——
/// 不在 `AppState::with_kernel*` 测试装配路径触发（那里用短测试 token，若在测试路径跑本卫检会误伤）。
/// 有违规且 `allow_weak == false` → **panic（fail-fast，同 DATABASE_URL 闸）**；`allow_weak == true`
/// （dev/离线经 `FFLOCORE_ALLOW_WEAK_SECRETS=true` 显式放行）→ 降级 `warn`。判据见
/// [`AdminTokens::strength_violations`]。
pub fn enforce_admin_token_strength(tokens: &AdminTokens, allow_weak: bool) {
    let violations = tokens.strength_violations();
    if violations.is_empty() {
        return;
    }
    let joined = violations.join("\n  - ");
    if allow_weak {
        tracing::warn!(
            "⚠️ 弱/占位/撞值 admin 凭证经 FFLOCORE_ALLOW_WEAK_SECRETS=true 放行（仅限 dev/离线，勿生产暴露）：\n  - {joined}"
        );
    } else {
        panic!(
            "拒绝启动：admin 凭证过弱/占位/角色 token 撞值（SEC-SECRET-1）：\n  - {joined}\n\
             生产必须给各角色设强随机、互异的 admin token；确需弱凭证 dev/离线请显式 FFLOCORE_ALLOW_WEAK_SECRETS=true"
        );
    }
}

/// 路由 → 所需访问门（ADR 0014 单一 RBAC 策略真源；纯函数、可单测、SOC2 可审）。
///
/// 入参 = HTTP 方法 + `MatchedPath` **路由模式**（如 `/admin/retention/{org}/{trace}/replay`，非填充后路径）。
/// **fail-closed**：无 `MatchedPath` 或未识别的 `/admin/*` 路由 → 默认 [`Capability::Admin`]（超管，最严），
/// 逼新增敏感路由必须显式登记（否则只有超管可达，不会静默放宽）。匹配顺序：内容/强权/财务/审计/只读基线
/// 先于运维家族前缀，确保 retention 下混档路由（GET=内容 break-glass、DELETE=超管、tier=运维…）各归其位。
pub fn required_access(method: &Method, pattern: Option<&str>) -> Access {
    use Capability::*;
    // 无 MatchedPath（理论上 route_layer 后必有；缺失则 fail-closed）。
    let Some(p) = pattern else {
        return Access::Capability(Admin);
    };
    // axum 的 `get(handler)` **同时服务 HEAD**（跑同一 handler、丢弃 body）→ HEAD 请求会带 `HEAD` 方法到本
    // route_layer。若不归一，HEAD 落到下方 fail-closed 默认（Admin），既令对 GET 端点的 HEAD 探针误需超管，
    // 又会让内容路由的 HEAD 走角色门（插 `AdminRole` 而非 `ContentReadGrant`）→ handler 抽取失败 500。
    // 故按 axum 语义把 HEAD 视同 GET 做授权（codex review P2）。
    let m = if method == Method::HEAD {
        "GET"
    } else {
        method.as_str()
    };
    match (m, p) {
        // ── 留存**内容**读取：break-glass（D-PRIV，正交于角色阶梯，含 superadmin 都不自动穿过）──
        // recalibrate（P5.2b·F9.3.1）虽出口是路由提案，但提案**内联脱敏 query 文本**（utterances）= 留存内容，
        // 故与 replay 同档 break-glass（绝非 export 的 ReadCatalog 指针档——那只给指针、内容走 replay）。
        ("GET", "/admin/retention/{org}")
        | ("GET", "/admin/retention/{org}/{trace}")
        | ("GET", "/admin/retention/{org}/{trace}/replay")
        | ("GET", "/admin/retention/{org}/recalibrate") => Access::ContentRead,
        // ── 超管强权：GDPR 级联删除 / 挖掘 opt-in / BYOK 覆盖 / **删整组织**（数据驻留与不可逆动作）──
        // 删 org 是销毁整租户（连同子层级+留存内容），最强权；**须在下方 `starts_with("/admin/tenants")`
        // 运维兜底前先截获**，否则会被误判成 Operate（运维即可删租户=严重越权）。
        ("DELETE", "/admin/retention/{org}")
        | ("DELETE", "/admin/retention/{org}/{trace}")
        | ("PUT", "/admin/retention/{org}/mining-optin")
        | ("DELETE", "/admin/tenants/{org}")
        | (_, "/admin/byok")
        | (_, "/admin/byok/{org}") => Access::Capability(Admin),
        // ── 留存**元数据/聚合**（非内容）：低敏只读基线（导出有内部 opt-in 门，仍仅指针无内容体）──
        // dedup（P5.2b·F9.3.2）= 指纹哈希 + 聚合计数 + 代表指针，**无内容内联** → 同 export 的 ReadCatalog
        // 指针档（绝非 recalibrate 内联脱敏内容的 break-glass，见上方 break-glass 组的显式区分）。
        ("GET", "/admin/retention-config")
        | ("GET", "/admin/retention/{org}/export")
        | ("GET", "/admin/retention/{org}/dedup")
        | ("GET", "/admin/retention/{org}/summary") => Access::Capability(ReadCatalog),
        // ── genmedia 接入状态（只读配置元数据：哪些生成 provider 启用 + 支持模型，非内容）──
        ("GET", "/admin/genmedia/status") => Access::Capability(ReadCatalog),
        // ── 自适应限速学习态（ADR 0018 Layer C'）：只读运维内省（每模型学习到的许可速率/退避，非内容/非租户）──
        ("GET", "/admin/adaptive-rate") => Access::Capability(ReadCatalog),
        // ── L0 精确指纹缓存子系统状态（ADR 0019 D2）：只读运维内省（启用态 + TTL + opt-in org，非内容/非租户）──
        ("GET", "/admin/cache/exact") => Access::Capability(ReadCatalog),
        // ── L1 provider 前缀缓存编排状态（ADR 0019 D3）：只读运维内省（启用态 + opt-in org，非内容/非租户）──
        ("GET", "/admin/cache/prefix") => Access::Capability(ReadCatalog),
        // ── genmedia 平台级上游凭证热改（强权：改平台默认 key/base_url 影响所有 org，对齐 BYOK fleet 写）──
        ("PUT", "/admin/genmedia/config") => Access::Capability(Admin),
        // ── Codex 全局配置（读取 ~/.codex/config.toml + 一键写入）：Admin 级（写用户文件系统）──
        (_, "/admin/codex-config") => Access::Capability(Admin),
        // ── 模型库 overlay（运行期价表/上下文覆盖）：导出 operator+ 只读（计费基准数据，比裸目录敏感、
        //    不给纯 auditor）；上传 superadmin（改计费基准是强权，对标 BYOK / genmedia 平台凭证写 = Admin，
        //    上传后免重建即对计费 + 预算闸 + 展示同步生效）。──
        ("GET", "/admin/model-library/overlay") => Access::Capability(Operate),
        ("PUT", "/admin/model-library/overlay") => Access::Capability(Admin),
        // ── G4 overlay 版本历史/回滚：列历史 operator+ 只读(同导出口径)；回滚 superadmin(同上传,改计费基准强权)──
        ("GET", "/admin/model-library/overlay/history") => Access::Capability(Operate),
        ("POST", "/admin/model-library/overlay/rollback") => Access::Capability(Admin),
        // ── 可用模型能力补全扫描：只读发现(扫缺口 + OpenRouter 窗口建议,不写盘不热换),operator+(同导出口径);
        //    应用建议/补价仍走 overlay PUT(superadmin)。固定 OpenRouter URL,无 SSRF 面──
        ("POST", "/admin/model-library/capability-scan") => Access::Capability(Operate),
        // ── 局域网 HTTPS 域名一键同步：列本机网卡 IP 只读探测(operator+，无副作用)；写 Cloudflare DNS
        //    是强权(能把域名指向任意 IP，误用/滥用影响面等同 genmedia 平台凭证写)，收到 Admin ──
        ("GET", "/admin/network/local-ips") => Access::Capability(Operate),
        ("POST", "/admin/network/cloudflare-dns-sync") => Access::Capability(Admin),
        // ── 留存档位热切：运维（写活配置 + 热换策略）──
        ("PUT", "/admin/retention/{org}/tier") => Access::Capability(Operate),
        // ── 财务：钱（预算 / 用量 / 成本 / 对账 / 调用明细）──
        ("GET", "/admin/usage/{org}")
        | ("GET", "/admin/logs/{org}")
        | ("GET", "/admin/cost/{org}")
        | ("GET", "/admin/reconcile/{org}")
        | ("GET", "/admin/budgets/{org}") => Access::Capability(ReadFinance),
        // ── 审计：日志（谁在何时干了什么）──
        ("GET", "/admin/audit/{org}") => Access::Capability(ReadAudit),
        // ── 身份内省（ADR 0015 Step 2b）：whoami——任一已认证角色（平台/租户）可读自己的 scope/role/org/
        //    能力。归只读基线（所有角色含 Owner 都授予 ReadCatalog），使控制台粘 token 即可自识身份。
        ("GET", "/admin/me") => Access::Capability(ReadCatalog),
        // ── 低敏只读基线：模型目录 / live-models / 组织清单（所有角色，含财务导航用量页）──
        ("GET", "/admin/models") | ("GET", "/admin/live-models") | ("GET", "/admin/orgs") => {
            Access::Capability(ReadCatalog)
        }
        // ── 签发/列出/吊销**租户管理凭证**（ADR 0015 Step 2a→**2b**）：能力 = `ManageOrgCredentials`
        // （平台超管 bootstrap 跨租户 ⊕ 租户 Owner 自助管本 org；route_scope 改 TenantScoped 让 Owner 经 org
        // 谓词够本 org，平台凭证仍跨租户）。签发/列出/吊销同档（列出含本 org 凭证清单亦敏感）。**须在
        // `starts_with("/admin/tenants")` 运维催收前先截获**，否则会被误判成 Operate。
        ("POST", "/admin/tenants/{org}/admin-credentials")
        | ("GET", "/admin/tenants/{org}/admin-credentials")
        | ("DELETE", "/admin/tenants/{org}/admin-credentials/{cred}") => {
            Access::Capability(ManageOrgCredentials)
        }
        // ── per-org BYOK **上游凭证**（ADR 0017 D5 写侧）：双能力门——平台运维（Operate）⊕ 租户 Owner
        // （ManageOrgCredentials）均可管理本 org 上游凭证。TenantScoped 限 org 谓词（Owner 只能操作本
        // org；平台超管跨租户）。注意与上方**租户管理凭证** admin-credentials（RBAC token，`ManageOrgCredentials`
        // 单门）截然不同——本者是某租户自备的上游 provider key。
        // **须先于** `starts_with("/admin/tenants")` 运维兜底显式登记（虽同为 Operate,显式更利 SOC2 审计）。
        ("GET", "/admin/tenants/{org}/credentials")
        | ("PUT", "/admin/tenants/{org}/credentials")
        | ("DELETE", "/admin/tenants/{org}/credentials/{slot}") => {
            Access::AnyCapability(Operate, ManageOrgCredentials)
        }
        // ── break-glass 内容读取审批（ADR 0015 Step 2c / D6）：**审批/拒绝** = `ApproveBreakGlass`（**仅 Owner**，
        // consent 来自租户、平台含超管都够不着）；**请求/列出/吊销** = `Operate`（请求另由 route_scope=PlatformOnly
        // 限平台发起；列出/吊销 TenantScoped）。须在 `starts_with("/admin/tenants")` 运维催收前先截获。
        ("POST", "/admin/tenants/{org}/break-glass/{id}/approve")
        | ("POST", "/admin/tenants/{org}/break-glass/{id}/deny") => {
            Access::Capability(ApproveBreakGlass)
        }
        ("POST", "/admin/tenants/{org}/break-glass")
        | ("GET", "/admin/tenants/{org}/break-glass")
        | ("DELETE", "/admin/tenants/{org}/break-glass/{id}") => Access::Capability(Operate),
        // ── 运维家族（Operate）：provider 发现/应用/删除、路由 CRUD、单租户结构 CRUD、全局凭证、重载、限流写 ──
        // **F12 fail-closed 收紧**：原为模糊 `starts_with("/admin/providers"|"/admin/routing/"|"/admin/tenants"|
        // "/admin/credentials") => Operate` 兜底——会把这些前缀下**未来新增的任意路由**静默授运维（fail-open：
        // 一条新的敏感 `/admin/tenants/{org}/...` 路由未经登记即拿运维权）。改为**逐条精确登记**，未登记路由
        // 落下方 `_ => Admin` fail-closed，逼开发者显式分类。回归护栏＝`required_access_exhaustive_and_fail_closed_default`
        // （断言 app.rs 每条 admin 路由均在此显式登记 + 未登记路由 fail-closed 到超管）。
        // retention/byok/admin-credentials/break-glass/org-credentials 等混档/强权已在上方先行截获。
        ("POST", "/admin/reload")
        | ("GET", "/admin/ratelimits/{org}")
        | ("PUT", "/admin/ratelimits/{org}")
        // providers：发现向导 / 应用草稿 / 批量删 / 移除 provider / 删模型 / 重排 failover
        | ("POST", "/admin/providers")
        | ("POST", "/admin/providers/apply")
        | ("POST", "/admin/providers/delete-batch")
        | ("POST", "/admin/providers/remove-provider")
        | ("DELETE", "/admin/providers/{alias}")
        | ("PUT", "/admin/providers/{alias}/routing")
        // routing：模式开关 / 策略行 / 语义档 / 条件规则 CRUD
        | ("GET", "/admin/routing/{org}")
        | ("PUT", "/admin/routing/{org}")
        | ("POST", "/admin/routing/{org}")
        | ("PUT", "/admin/routing/{org}/semantic/threshold")
        | ("PUT", "/admin/routing/{org}/semantic/categories/{name}")
        | ("DELETE", "/admin/routing/{org}/semantic/categories/{name}")
        | ("POST", "/admin/routing/{org}/conditional")
        | ("PUT", "/admin/routing/{org}/conditional/{idx}")
        | ("DELETE", "/admin/routing/{org}/conditional/{idx}")
        // 单租户结构 CRUD：树只读 / 建改 org·team·project / vkey 签发·改·停启 / 分层预算设删
        | ("GET", "/admin/tenants/{org}")
        | ("PUT", "/admin/tenants/{org}")
        | ("POST", "/admin/tenants")
        | ("POST", "/admin/tenants/{org}/teams")
        | ("PUT", "/admin/tenants/{org}/teams/{team}")
        | ("POST", "/admin/tenants/{org}/teams/{team}/projects")
        | ("PUT", "/admin/tenants/{org}/projects/{project}")
        | ("POST", "/admin/tenants/{org}/vkeys")
        | ("PUT", "/admin/tenants/{org}/vkeys/{vkey}")
        | ("POST", "/admin/tenants/{org}/vkeys/{vkey}/disable")
        | ("POST", "/admin/tenants/{org}/vkeys/{vkey}/enable")
        | ("POST", "/admin/tenants/{org}/budgets")
        | ("DELETE", "/admin/tenants/{org}/budgets/{id}")
        // 全局共享上游凭证（[__global__]）：列 / 设 / 删 / 改轮换池（多账号负载均衡，同档运维）
        | ("GET", "/admin/credentials")
        | ("PUT", "/admin/credentials")
        | ("PUT", "/admin/credentials/rotation")
        | ("DELETE", "/admin/credentials/{slot}")
        // 企业 P1（plan W4/W5，契约 D3/D5）：join code 管理 + 组织策略档案——按 Operate 能力
        // **显式登记**（TenantScoped 范围由 route_scope 的 tenants/{org} 兜底覆盖，显式更利审计）；
        // Owner/Operator/Superadmin 可执行允许操作、Auditor 拒写（plan 三、表细节验收项）。
        | ("POST", "/admin/tenants/{org}/join-codes")
        | ("GET", "/admin/tenants/{org}/join-codes")
        | ("DELETE", "/admin/tenants/{org}/join-codes/{code}")
        | ("GET", "/admin/tenants/{org}/profile")
        | ("PUT", "/admin/tenants/{org}/profile") => Access::Capability(Operate),
        // ── 未识别的 /admin/* 或非 admin 路径：fail-closed → 超管（route_layer 仅挂 admin 子 Router）。
        // F12：含上述四前缀下**未登记**的新路由——不再模糊授运维，改由此显式 fail-closed。 ──
        _ => Access::Capability(Admin),
    }
}

/// 路由 → 归属作用域（ADR 0015 D2.4 单一真源，纯函数、可单测）。决定**租户凭证**能否触达本路由
/// （平台凭证不受此约束）。HEAD 同 GET（同 [`required_access`]）。**fail-closed**：无 `MatchedPath` 或
/// 未识别 → [`RouteScope::PlatformOnly`]（最严，逼新增路由显式归类，租户默认够不着）。
///
/// 匹配顺序要点：共享目录 / break-glass 内容 / 强权 / 签发租户凭证 / 跨租户根 **先于** `tenants/{org}` 的
/// 租户结构催收；`providers`/`routing`/`credentials` 基础设施前缀殿后（routing/{org} 按拍板归平台专属）。
pub fn route_scope(method: &Method, pattern: Option<&str>) -> RouteScope {
    use RouteScope::*;
    let Some(p) = pattern else {
        return PlatformOnly;
    };
    let m = if method == Method::HEAD {
        "GET"
    } else {
        method.as_str()
    };
    match (m, p) {
        // ── 共享低敏目录（无 {org}，租户控制台导航需要）+ 身份内省 whoami（无 {org}，任一主体读自己）──
        ("GET", "/admin/models") | ("GET", "/admin/live-models") | ("GET", "/admin/me") => Shared,
        // ── 内容读取（ADR 0015 Step 2c→**Owner 直读**）：改 TenantScoped，让租户 Owner 经 org 谓词直读**本**
        //    组织留存内容（required_access 的 ContentRead 分支只放行 Owner 的 ReadContent 能力；租户运维/审计仍
        //    403）。平台读**租户**内容仍走 content-read token（break-glass）——token 路径在 authz_decision 里先于
        //    scope 判定、不受 TenantScoped 约束。recalibrate 内联脱敏内容、同档。
        ("GET", "/admin/retention/{org}")
        | ("GET", "/admin/retention/{org}/{trace}")
        | ("GET", "/admin/retention/{org}/{trace}/replay")
        | ("GET", "/admin/retention/{org}/recalibrate") => TenantScoped,
        // ── 平台专属：强权（含 {org} 但属平台超管，租户够不着）──
        // 删整组织含 {org}，但属平台超管销毁租户（纵深防御：能力门已限 Admin，作用域再限平台专属，
        // 双闸租户凭证均够不着）。**须先于下方 `starts_with("/admin/tenants/{org}")` TenantScoped 截获。**
        ("DELETE", "/admin/retention/{org}")
        | ("DELETE", "/admin/retention/{org}/{trace}")
        | ("PUT", "/admin/retention/{org}/mining-optin")
        | ("DELETE", "/admin/tenants/{org}") => PlatformOnly,
        // ── 租户作用域：签发/列出/吊销租户管理凭证（Step 2b 给 Owner 自助；须先于下方 tenants/{org} 截获，
        //    此处显式归 TenantScoped 使 Owner 经 org 谓词够本 org，平台超管仍跨租户 bootstrap，能力门另由
        //    `ManageOrgCredentials` 把守=只 Owner/平台超管够得着）──
        _ if p.starts_with("/admin/tenants/{org}/admin-credentials") => TenantScoped,
        // ── 租户作用域：per-org BYOK **上游凭证**（ADR 0017 D5 写侧；双能力门 Operate⊕ManageOrgCredentials，
        //    见上方 required_access）。TenantScoped 使租户 Owner 经 org 谓词限本 org，平台超管仍跨租户。
        //    **须先于**下方 `starts_with("/admin/tenants/{org}")` 的 TenantScoped 兜底截获。
        //    注：`/admin/tenants/{org}/admin-credentials` 不前缀匹配此 `…/credentials`（"admin-" ≠ "credentials"）。
        _ if p.starts_with("/admin/tenants/{org}/credentials") => TenantScoped,
        // ── break-glass 审批（Step 2c）：**请求平台发起**（PlatformOnly，租户不发起读自己内容的请求）；
        //    **列出/审批/拒绝/吊销** TenantScoped（Owner 经 org 谓词够本 org；审批能力门另由 ApproveBreakGlass 把守）。
        //    须先于下方 `starts_with("/admin/tenants/{org}")` 截获。POST 请求行先于通配 break-glass 行匹配。
        ("POST", "/admin/tenants/{org}/break-glass") => PlatformOnly,
        _ if p.starts_with("/admin/tenants/{org}/break-glass") => TenantScoped,
        // ── 平台专属：跨租户列表 / 建租户根 / 留存全局配置 / 模型库 overlay（无单租户归属，租户够不着——
        //    模型库 overlay 改全局计费基准，纯平台运维/超管，租户凭证均够不着）──
        ("GET", "/admin/orgs")
        | ("POST", "/admin/tenants")
        | ("GET", "/admin/retention-config")
        | ("GET", "/admin/model-library/overlay")
        | ("PUT", "/admin/model-library/overlay")
        | ("GET", "/admin/model-library/overlay/history")
        | ("POST", "/admin/model-library/overlay/rollback")
        | ("POST", "/admin/model-library/capability-scan")
        | ("GET", "/admin/network/local-ips")
        | ("POST", "/admin/network/cloudflare-dns-sync") => PlatformOnly,
        // ── 租户作用域：财务 / 审计 / 限流 / 留存档位+元数据（均含 {org}，租户凭证须 org 匹配）──
        ("GET", "/admin/usage/{org}")
        | ("GET", "/admin/logs/{org}")
        | ("GET", "/admin/cost/{org}")
        | ("GET", "/admin/reconcile/{org}")
        | ("GET", "/admin/budgets/{org}")
        | ("GET", "/admin/audit/{org}")
        | ("GET", "/admin/ratelimits/{org}")
        | ("PUT", "/admin/ratelimits/{org}")
        | ("PUT", "/admin/retention/{org}/tier")
        | ("GET", "/admin/retention/{org}/export")
        | ("GET", "/admin/retention/{org}/dedup")
        | ("GET", "/admin/retention/{org}/summary") => TenantScoped,
        // ── 租户作用域：单租户结构树（teams/projects/vkeys/budgets 读写 + 改名）。admin-credentials 已先截获 ──
        _ if p.starts_with("/admin/tenants/{org}") => TenantScoped,
        // ── 平台专属：基础设施前缀（providers / routing 全局+单租户 / credentials / byok / reload）──
        _ if p.starts_with("/admin/providers")
            || p.starts_with("/admin/routing/")
            || p.starts_with("/admin/credentials")
            || p.starts_with("/admin/byok")
            || p == "/admin/reload" =>
        {
            PlatformOnly
        }
        // ── 未识别 → fail-closed 平台专属（配合 required_access 的 Admin 兜底）──
        _ => PlatformOnly,
    }
}

/// [`authz_decision`] 的判定结果（中间件据此挂扩展或返状态码）。
pub(crate) enum AuthzDecision {
    /// 放行 + 挂 [`AdminActor`]（预算好的审计 actor 串）。
    GrantActor(String),
    /// 放行 + 挂 [`ContentReadGrant`]（break-glass 内容读）。
    GrantContent,
    /// 401（无/未识别 token）。
    Unauthorized,
    /// 403（有效凭证但无权：能力不足 / 跨 org / 租户够不着平台路由 / 角色读内容）。
    Forbidden,
}

/// **授权判定纯函数**（ADR 0015 两层凭证 + org 谓词 + 能力细分的单一真源；零 I/O、可穷尽单测）。中间件
/// [`admin_authz`] 负责取齐入参（解析 token → 平台角色/内容 token/租户主体、抽 `{org}` 实参），本函数只做判定：
///
/// - **平台主体**（`platform_role` 命中）：跨租户放行（无 org 谓词，我方运维语义），能力满足挂
///   `<admin_actor>:<role>`，不足 → 403。
/// - **租户主体**（平台未命中、`tenant_principal` 命中）：按 [`RouteScope`] 分流——`PlatformOnly` → 403；
///   `TenantScoped` → 强制 `org_in_path == principal.org`（**F45**），不符 → 403，再判能力挂
///   `tenant:<org>:<role>:<label>`；`Shared` → 无 org 谓词，能力满足即放行。
/// - **内容读**（break-glass）：仅 content-read token 放行；有效角色（平台/租户）非 break-glass → 403；其余 401。
pub(crate) fn authz_decision(
    access: Access,
    scope: RouteScope,
    platform_role: Option<AdminRole>,
    is_content_token: bool,
    tenant_principal: Option<&crate::admin_cred::TenantPrincipal>,
    org_in_path: Option<&str>,
    admin_actor: &str,
) -> AuthzDecision {
    match access {
        Access::Capability(cap) => {
            if let Some(role) = platform_role {
                // 平台主体：跨租户放行（无 org 谓词）。
                if role.grants(cap) {
                    AuthzDecision::GrantActor(format!("{}:{}", admin_actor, role.as_str()))
                } else {
                    AuthzDecision::Forbidden // 平台有效角色但无此能力（最小权限）
                }
            } else if let Some(tp) = tenant_principal {
                let tenant_actor =
                    || format!("tenant:{}:{}:{}", tp.org_id.0, tp.role.as_str(), tp.label);
                match scope {
                    // 租户够不着平台基础设施/强权/跨租户/内容。
                    RouteScope::PlatformOnly => AuthzDecision::Forbidden,
                    RouteScope::TenantScoped => {
                        // org 谓词（修 F45）：租户凭证只能操作自己的 org。
                        if org_in_path != Some(tp.org_id.0.as_str()) {
                            AuthzDecision::Forbidden
                        } else if tp.role.grants(cap) {
                            AuthzDecision::GrantActor(tenant_actor())
                        } else {
                            AuthzDecision::Forbidden // 租户角色无此能力
                        }
                    }
                    // 共享低敏目录：无 org 谓词，能力满足即放行。
                    RouteScope::Shared => {
                        if tp.role.grants(cap) {
                            AuthzDecision::GrantActor(tenant_actor())
                        } else {
                            AuthzDecision::Forbidden
                        }
                    }
                }
            } else {
                AuthzDecision::Unauthorized // 无/错 token（平台与租户层皆未命中）
            }
        }
        Access::AnyCapability(cap_a, cap_b) => {
            // OR 语义：角色持 cap_a 或 cap_b 其一即放行，其余逻辑同 Capability。
            if let Some(role) = platform_role {
                if role.grants(cap_a) || role.grants(cap_b) {
                    AuthzDecision::GrantActor(format!("{}:{}", admin_actor, role.as_str()))
                } else {
                    AuthzDecision::Forbidden
                }
            } else if let Some(tp) = tenant_principal {
                let tenant_actor =
                    || format!("tenant:{}:{}:{}", tp.org_id.0, tp.role.as_str(), tp.label);
                match scope {
                    RouteScope::PlatformOnly => AuthzDecision::Forbidden,
                    RouteScope::TenantScoped => {
                        if org_in_path != Some(tp.org_id.0.as_str()) {
                            AuthzDecision::Forbidden
                        } else if tp.role.grants(cap_a) || tp.role.grants(cap_b) {
                            AuthzDecision::GrantActor(tenant_actor())
                        } else {
                            AuthzDecision::Forbidden
                        }
                    }
                    RouteScope::Shared => {
                        if tp.role.grants(cap_a) || tp.role.grants(cap_b) {
                            AuthzDecision::GrantActor(tenant_actor())
                        } else {
                            AuthzDecision::Forbidden
                        }
                    }
                }
            } else {
                AuthzDecision::Unauthorized
            }
        }
        Access::ContentRead => {
            if is_content_token {
                // break-glass token 命中 → 放行（平台读租户内容，挂 ContentReadGrant；与持有者角色无关）。
                AuthzDecision::GrantContent
            } else if platform_role.is_some() {
                // 平台角色但非 content-read token → 403（D-PRIV：平台读内容须 break-glass，含超管）。
                AuthzDecision::Forbidden
            } else if let Some(tp) = tenant_principal {
                // 租户 Owner **直读本组织**内容（ADR 0015 Step 2c→Owner 直读）：scope=TenantScoped → 强制 org
                // 谓词（F45）+ ReadContent 能力（仅 Owner）。租户运维/审计无 ReadContent → 403。放行挂
                // AdminActor（`tenant:…:owner:…`）而非 ContentReadGrant——Owner 读自有数据非破窗，审计如实记 owner。
                match scope {
                    RouteScope::TenantScoped if org_in_path == Some(tp.org_id.0.as_str()) => {
                        if tp.role.grants(Capability::ReadContent) {
                            AuthzDecision::GrantActor(format!(
                                "tenant:{}:{}:{}",
                                tp.org_id.0,
                                tp.role.as_str(),
                                tp.label
                            ))
                        } else {
                            AuthzDecision::Forbidden // 租户非 Owner（运维/审计）：无内容读
                        }
                    }
                    // 跨 org（F45）/ 非 TenantScoped 内容路由 → fail-closed 拒。
                    _ => AuthzDecision::Forbidden,
                }
            } else {
                AuthzDecision::Unauthorized // 无 / 未识别 token
            }
        }
    }
}

/// 角色感知授权核心（ADR 0014 → **0015 两层凭证 + org 谓词**）——按 [`required_access`]（所需能力）+
/// [`route_scope`]（归属作用域）判定，凭证分**平台 / 租户**两层（ADR 0015 D1/D2）：
/// - admin 面未配任何**平台** token → **403**（默认关、零信任；平台 token 是 admin 面总闸，租户凭证在其上叠加）。
/// - **平台层先判**（内存常量时比较，零 DB）：presented 命中某平台角色 token → 跨租户放行（无 org 谓词，
///   我方运维语义），能力满足挂 [`AdminActor`]`= <admin_actor>:<role>`，不足 → 403。
/// - **平台未命中再判租户层**（一次缓存/DB 解析）：presented 命中某租户凭证，按 [`RouteScope`] 分流——
///   `PlatformOnly` → **403**（租户够不着平台基础设施/强权/跨租户/内容）；`TenantScoped` → 强制
///   `principal.org == path {org}`（修 **F45**），不符 → 403，再判能力满足挂 [`AdminActor`]`=
///   tenant:<org>:<role>:<label>`（D5）；`Shared` → 无 org 谓词，能力满足即放行（共享低敏目录导航）。
/// - [`Access::ContentRead`]（break-glass，2a 仅平台）：持 content-read token → 放行 + 挂 [`ContentReadGrant`]；
///   持**有效角色**（平台或租户）但非 content-read token → **403**（D-PRIV）；未识别 → **401**；无头 → **401**。
///
/// 挂 `route_layer(from_fn_with_state(state, admin_authz))`，仅守 admin 子 Router（不误伤 /v1 入口与探针）。
pub async fn admin_authz(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let tokens = state.admin_tokens();
    // 未配任何平台 admin token = admin 面默认关：拒绝全部 /admin/*（403，零信任，用户拍板）。
    // 租户凭证在平台 token 之上叠加，不单独开闸（平台须先配 token 以 bootstrap 租户凭证）。
    if !tokens.any_configured() {
        return Err(StatusCode::FORBIDDEN);
    }

    // 拆 parts 一次性取齐 MatchedPath / Authorization / 路径 {org} 参数，避免借用跨 await + &mut 冲突。
    let method = req.method().clone();
    let (mut parts, body) = req.into_parts();
    let pattern = parts
        .extensions
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string());
    let presented: Option<String> = parts
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(|s| s.to_string());
    // 路径里的 {org} 实参（租户作用域 org 谓词用）；非 org 路由取不到 → None。
    let org_in_path = RawPathParams::from_request_parts(&mut parts, &state)
        .await
        .ok()
        .and_then(|raw| {
            raw.iter()
                .find(|(k, _)| *k == "org")
                .map(|(_, v)| v.to_string())
        });
    let req = Request::from_parts(parts, body);

    let access = required_access(&method, pattern.as_deref());
    let scope = route_scope(&method, pattern.as_deref());

    // 平台层（同步、内存常量时比较）。
    let platform_role = presented.as_deref().and_then(|p| tokens.role_for(p));
    // 内容读凭证（migration 0015，**取代静态 content-read token**）：仅 ContentRead 路由、非平台角色、且开了
    // break-glass 内容读开关时，按 presented 校验是否为本 org 的 **active** break-glass 颁发 key（approved 且未
    // 过期、绑该 org）。命中 → `Some(requested_by)`（供审计「谁破窗」）。开关关 = 平台不可经 break-glass 读租户
    // 内容（默认关，纵深安全；不影响 Owner 直读本组织——那走租户主体 GrantActor）。查库仅此 ContentRead 路由发生。
    let bg_requester: Option<String> = match (
        matches!(access, Access::ContentRead)
            && platform_role.is_none()
            && state.break_glass_content_approval(),
        presented.as_deref(),
        org_in_path.as_deref(),
        state.tenant_admin(),
    ) {
        (true, Some(p), Some(org), Some(admin)) => admin
            .validate_break_glass_key(&OrgId::from(org.to_string()), p)
            .await
            .unwrap_or(None), // 查库失败 → fail-closed（绝不因后端抖动放行裸看）
        _ => None,
    };
    let is_content_grant = bg_requester.is_some();
    // 仅当平台层 + 内容 key 全不命中、有 presented、配了租户解析器时，才查租户层（省去平台 token 的一次 DB 往返）。
    let tenant_principal = match (
        platform_role.is_none() && !is_content_grant,
        presented.as_deref(),
        state.admin_cred_resolver(),
    ) {
        (true, Some(p), Some(resolver)) => resolver.resolve(p).await,
        _ => None,
    };

    let decision = authz_decision(
        access,
        scope,
        platform_role,
        is_content_grant,
        tenant_principal.as_ref(),
        org_in_path.as_deref(),
        state.admin_actor(),
    );

    let mut req = req;
    match decision {
        AuthzDecision::GrantActor(actor) => {
            // 挂预算好的 actor 供 handler 落审计（平台 `<admin_actor>:<role>` / 租户 `tenant:…`，D5）。
            req.extensions_mut().insert(AdminActor(actor));
            // 连同挂**结构化主体**（ADR 0015 Step 2b）：供凭证签发/吊销 handler 判签发者权限；其余 handler 不读。
            // GrantActor 必由平台角色或租户主体之一产生（见 authz_decision），二选一插入。
            if let Some(role) = platform_role {
                req.extensions_mut()
                    .insert(AdminPrincipal::Platform { role });
            } else if let Some(tp) = tenant_principal.as_ref() {
                req.extensions_mut().insert(AdminPrincipal::Tenant {
                    role: tp.role,
                    org: tp.org_id.clone(),
                    label: tp.label.clone(),
                });
            }
            Ok(next.run(req).await)
        }
        AuthzDecision::GrantContent => {
            // 内容读 break-glass key 已校验通过（绑本 org、status='approved'、未过期；migration 0015）——key 本身
            // 即「active 窗口」凭证，无需再查 has_active。挂带请求者的 [`ContentReadGrant`] 供 content handler 把
            // 审计 actor 标到「谁破窗」（`break-glass:<requested_by>`，0009 注释预留的「按请求者」落地）。
            req.extensions_mut()
                .insert(ContentReadGrant(bg_requester.clone()));
            Ok(next.run(req).await)
        }
        AuthzDecision::Unauthorized => Err(StatusCode::UNAUTHORIZED),
        AuthzDecision::Forbidden => Err(StatusCode::FORBIDDEN),
    }
}

/// 常量时字节比较（手写、零依赖）：长度不等先短路（长度本非机密），等长则全程异或累积、
/// 比较位不随匹配进度提前返回 —— 不泄露「前缀匹配到第几位」的 timing 信号。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::{
        Access, AdminRole, AdminTokens, Capability, RouteScope, constant_time_eq, required_access,
        route_scope,
    };
    use axum::http::Method;
    use fflocore_config::GatewayConfig;

    #[test]
    fn constant_time_eq_matches_only_on_exact_equal() {
        assert!(constant_time_eq(b"secret", b"secret"), "相等应 true");
        assert!(!constant_time_eq(b"secret", b"secreT"), "末位不同应 false");
        assert!(!constant_time_eq(b"secret", b"secre"), "长度不同应 false");
        assert!(!constant_time_eq(b"", b"x"), "空 vs 非空应 false");
        assert!(constant_time_eq(b"", b""), "双空应 true");
    }

    // ───── ADR 0014 能力表：角色 → 能力（审计只读监督含看钱，运维/超管超集，只读基线人人有）─────

    #[test]
    fn capability_grants_matrix() {
        use AdminRole::*;
        use Capability::*;
        // 公共低敏只读基线：所有角色都授予（审计也要列 org 才能用量页导航）。
        for r in [Auditor, Operator, Superadmin] {
            assert!(r.grants(ReadCatalog), "{r:?} 应授予 ReadCatalog 基线");
        }
        // 审计：只读监督——看日志 + 看钱（只读），但不改任何东西、不读内容。
        assert!(Auditor.grants(ReadAudit));
        assert!(Auditor.grants(ReadFinance), "审计只读看钱(监督)");
        assert!(!Auditor.grants(Operate));
        assert!(!Auditor.grants(Admin));
        // 运维：财务+只读+运维超集，无强权、不管凭证。**不读审计**（用户拍板：运维退出组织治理，read_audit 已移除）。
        assert!(
            !Operator.grants(ReadAudit),
            "运维退出组织治理：不读审计日志（read_audit 已移除）"
        );
        assert!(Operator.grants(ReadFinance), "运维仍看钱（用量/成本）");
        assert!(Operator.grants(Operate));
        assert!(
            !Operator.grants(ManageOrgCredentials),
            "运维不签发凭证（强动作收紧到超管/Owner）"
        );
        assert!(!Operator.grants(Admin), "运维无 GDPR/BYOK 强权");
        // Owner（Step 2b/2c）：运维超集 + 自管本 org 凭证 + 读本 org 审计/内容；**无**平台强权（routing 仍平台专属由 route_scope 挡）。
        assert!(Owner.grants(ReadCatalog) && Owner.grants(ReadAudit) && Owner.grants(ReadFinance));
        assert!(Owner.grants(Operate), "Owner 是运维超集");
        assert!(Owner.grants(ManageOrgCredentials), "Owner 自管本 org 凭证");
        assert!(!Owner.grants(Admin), "Owner 无 GDPR/BYOK 平台强权");
        // 超管：全功能能力（含管凭证 + 强权）——**但不含 ApproveBreakGlass**（唯一非超集项，见下）。
        for c in [
            ReadCatalog,
            ReadAudit,
            ReadFinance,
            Operate,
            ManageOrgCredentials,
            Admin,
        ] {
            assert!(Superadmin.grants(c), "超管应授予 {c:?}");
        }
        // 审计**不**管凭证。
        assert!(!Auditor.grants(ManageOrgCredentials));
        // Step 2c：审批 break-glass = **仅 Owner**（consent 来自租户）；平台超管刻意**不**授予（防自我审批）。
        assert!(
            Owner.grants(ApproveBreakGlass),
            "Owner 可审批本 org break-glass"
        );
        assert!(
            !Superadmin.grants(ApproveBreakGlass),
            "平台超管不可审批 break-glass（consent 须来自租户，防自我审批）"
        );
        for r in [Operator, Auditor] {
            assert!(!r.grants(ApproveBreakGlass), "{r:?} 不可审批 break-glass");
        }
        // Step 2c→Owner 直读：读本 org 内容 = **仅 Owner**（数据主免 break-glass，不必「向自己申请」）；
        // 平台（含超管）刻意不授予——读**租户**内容仍须 content-read token 经 break-glass（D-PRIV 不变）。超管非超集项。
        assert!(Owner.grants(ReadContent), "Owner 直读本 org 内容");
        assert!(
            !Superadmin.grants(ReadContent),
            "平台超管不授予 ReadContent（读租户内容仍须 break-glass token）"
        );
        for r in [Operator, Auditor] {
            assert!(!r.grants(ReadContent), "{r:?} 无内容读取");
        }
    }

    #[test]
    fn role_capabilities_machine_names() {
        use AdminRole::*;
        // 审计（只读监督）：只读基线 + 审计日志 + 看钱（只读）。
        assert_eq!(
            Auditor.capabilities(),
            vec!["read_catalog", "read_audit", "read_finance"]
        );
        // 运维：财务+只读+运维超集，无凭证管理、无强权。**不含 read_audit**（运维退出组织治理）。
        assert_eq!(
            Operator.capabilities(),
            vec!["read_catalog", "read_finance", "operate"]
        );
        // Owner（Step 2b/2c）：运维超集 + 自管本 org 凭证 + 审批本 org break-glass + 直读本 org 内容；无平台强权 admin。
        assert_eq!(
            Owner.capabilities(),
            vec![
                "read_catalog",
                "read_audit",
                "read_finance",
                "operate",
                "manage_org_credentials",
                "approve_break_glass",
                "read_content"
            ]
        );
        // 超管：全能力（含强权 admin）——但**不含** approve_break_glass / read_content（consent 与内容读须来自租户）。
        assert!(
            !Superadmin.capabilities().contains(&"approve_break_glass"),
            "超管能力集不含 approve_break_glass"
        );
        assert!(
            !Superadmin.capabilities().contains(&"read_content"),
            "超管能力集不含 read_content（读租户内容仍须 break-glass token）"
        );
        // 超管：全能力（含强权 admin）。
        assert_eq!(
            Superadmin.capabilities(),
            vec![
                "read_catalog",
                "read_audit",
                "read_finance",
                "operate",
                "manage_org_credentials",
                "admin"
            ]
        );
    }

    // ───── ADR 0014 策略表：路由 → 所需访问门（单一 RBAC 真源全覆盖）─────

    fn access(method: &str, pattern: &str) -> Access {
        required_access(
            &Method::from_bytes(method.as_bytes()).unwrap(),
            Some(pattern),
        )
    }

    #[test]
    fn required_access_content_read_is_break_glass() {
        // 留存内容三读（检索/读记录/回放）= break-glass，不挂任何角色。
        assert_eq!(access("GET", "/admin/retention/{org}"), Access::ContentRead);
        assert_eq!(
            access("GET", "/admin/retention/{org}/{trace}"),
            Access::ContentRead
        );
        assert_eq!(
            access("GET", "/admin/retention/{org}/{trace}/replay"),
            Access::ContentRead
        );
        // P5.2b 再校准内联脱敏 query 内容 → 同档 break-glass（绝非 export 的 ReadCatalog）。
        assert_eq!(
            access("GET", "/admin/retention/{org}/recalibrate"),
            Access::ContentRead,
            "recalibrate 内联脱敏内容须 break-glass，不得退化成指针档 ReadCatalog"
        );
        // HEAD 归一同 GET（content 路由 HEAD 须仍走 break-glass，不落 fail-closed Admin）。
        assert_eq!(
            access("HEAD", "/admin/retention/{org}/recalibrate"),
            Access::ContentRead
        );
    }

    #[test]
    fn required_access_superadmin_strong_powers() {
        use Capability::Admin;
        for (m, p) in [
            ("DELETE", "/admin/retention/{org}"),
            ("DELETE", "/admin/retention/{org}/{trace}"),
            ("PUT", "/admin/retention/{org}/mining-optin"),
            ("DELETE", "/admin/tenants/{org}"),
            ("GET", "/admin/byok"),
            ("PUT", "/admin/byok/{org}"),
        ] {
            assert_eq!(
                access(m, p),
                Access::Capability(Admin),
                "{m} {p} 应需超管强权"
            );
        }
    }

    /// 删整组织（DELETE /admin/tenants/{org}）须落超管强权 + 平台专属，**绝不**被 `/admin/tenants` 运维兜底
    /// （required_access）或 TenantScoped 兜底（route_scope）捕获——否则运维即可删租户=严重越权（回归护栏）。
    #[test]
    fn delete_org_is_superadmin_and_platform_only() {
        let m = Method::DELETE;
        let p = Some("/admin/tenants/{org}");
        assert_eq!(
            required_access(&m, p),
            Access::Capability(Capability::Admin),
            "删组织须超管，不得落运维兜底"
        );
        assert_eq!(
            route_scope(&m, p),
            RouteScope::PlatformOnly,
            "删组织须平台专属，不得落 TenantScoped 兜底"
        );
        // 对照：PUT/GET 同路径仍属运维 / 租户作用域（改名/读树未被误升）。
        assert_eq!(
            required_access(&Method::PUT, p),
            Access::Capability(Capability::Operate),
            "改组织名仍运维档"
        );
    }

    #[test]
    fn required_access_finance_money_routes() {
        use Capability::ReadFinance;
        for p in [
            "/admin/usage/{org}",
            "/admin/logs/{org}",
            "/admin/cost/{org}",
            "/admin/reconcile/{org}",
            "/admin/budgets/{org}",
        ] {
            assert_eq!(
                access("GET", p),
                Access::Capability(ReadFinance),
                "{p} 应归财务"
            );
        }
    }

    #[test]
    fn required_access_audit_and_catalog() {
        assert_eq!(
            access("GET", "/admin/audit/{org}"),
            Access::Capability(Capability::ReadAudit)
        );
        for p in [
            "/admin/models",
            "/admin/live-models",
            "/admin/orgs",
            "/admin/me",
            "/admin/retention-config",
            "/admin/retention/{org}/export",
            "/admin/retention/{org}/dedup",
            "/admin/retention/{org}/summary",
        ] {
            assert_eq!(
                access("GET", p),
                Access::Capability(Capability::ReadCatalog),
                "{p} 应归低敏只读基线"
            );
        }
        // P5.2b·F9.3.2：dedup 只给指纹哈希+计数+指针（无内容内联）→ ReadCatalog，绝不退化成 recalibrate
        // 的 break-glass content-read（那是因内联脱敏内容才升档）。
        assert_eq!(
            access("GET", "/admin/retention/{org}/dedup"),
            Access::Capability(Capability::ReadCatalog),
            "dedup 无内容内联，须 ReadCatalog 指针档（非 break-glass）"
        );
    }

    #[test]
    fn required_access_model_library_overlay() {
        // 模型库 overlay：导出 operator+ 只读（计费基准数据，比裸目录敏感）；上传 superadmin（改计费基准强权）。
        assert_eq!(
            access("GET", "/admin/model-library/overlay"),
            Access::Capability(Capability::Operate),
            "overlay 导出应 operator+"
        );
        assert_eq!(
            access("PUT", "/admin/model-library/overlay"),
            Access::Capability(Capability::Admin),
            "overlay 上传应 superadmin"
        );
        // G4：列历史与导出同口径(operator+ 只读)；回滚与上传同口径(superadmin 改计费基准强权)。
        assert_eq!(
            access("GET", "/admin/model-library/overlay/history"),
            Access::Capability(Capability::Operate),
            "overlay 历史列表应 operator+"
        );
        assert_eq!(
            access("POST", "/admin/model-library/overlay/rollback"),
            Access::Capability(Capability::Admin),
            "overlay 回滚应 superadmin"
        );
    }

    #[test]
    fn required_access_operator_family() {
        use Capability::Operate;
        for (m, p) in [
            ("POST", "/admin/reload"),
            ("POST", "/admin/providers"),
            ("POST", "/admin/providers/apply"),
            ("DELETE", "/admin/providers/{alias}"),
            ("PUT", "/admin/providers/{alias}/routing"),
            ("GET", "/admin/routing/{org}"),
            ("PUT", "/admin/routing/{org}"),
            ("POST", "/admin/routing/{org}/conditional"),
            ("PUT", "/admin/retention/{org}/tier"),
            ("GET", "/admin/tenants/{org}"),
            ("PUT", "/admin/tenants/{org}"),
            ("POST", "/admin/tenants/{org}/vkeys"),
            ("POST", "/admin/tenants/{org}/budgets"),
            ("DELETE", "/admin/tenants/{org}/budgets/{id}"),
            ("GET", "/admin/ratelimits/{org}"),
            ("PUT", "/admin/ratelimits/{org}"),
            ("GET", "/admin/credentials"),
            ("PUT", "/admin/credentials"),
            ("PUT", "/admin/credentials/rotation"),
            ("DELETE", "/admin/credentials/{slot}"),
        ] {
            assert_eq!(
                access(m, p),
                Access::Capability(Operate),
                "{m} {p} 应归运维"
            );
        }
    }

    /// **T1（F12 守护，纯 `#[test]` 零 I/O）**：admin 授权表**全路由 exhaustiveness + 兜底 fail-closed**。
    ///
    /// 三重断言：
    /// 1. **分类正确**：逐条断言 [`required_access`] 对每条 admin 路由返回期望访问门（catch 误分类/漂移）。
    /// 2. **源码覆盖**：从 `app.rs` 抽 admin 子 Router 注册的**每条**路径，断言均在本表显式登记——
    ///    新增路由忘登记 → 本断言红（逼开发者显式分类，而非静默落 fail-closed 兜底或误授运维）。
    /// 3. **兜底 fail-closed（F12 核心）**：假想的**未登记**敏感路由必须落 `_ => Admin`（超管）。
    ///    收紧前的模糊 `starts_with("/admin/{providers,routing/,tenants,credentials}")=>Operate` 兜底会把
    ///    这些静默授运维（fail-open）；本断言钉死收紧后的方向。
    #[test]
    fn required_access_exhaustive_and_fail_closed_default() {
        use Capability::*;
        let cap = Access::Capability;
        let any = Access::AnyCapability;
        let content = Access::ContentRead;

        // 单一真源：app.rs admin 子 Router 的每条 (method, path) → 期望访问门。
        let table: &[(&str, &str, Access)] = &[
            // ── 审计只读 ──
            ("GET", "/admin/audit/{org}", cap(ReadAudit)),
            // ── 财务只读（钱：预算/用量/成本/对账/明细）──
            ("GET", "/admin/usage/{org}", cap(ReadFinance)),
            ("GET", "/admin/logs/{org}", cap(ReadFinance)),
            ("GET", "/admin/cost/{org}", cap(ReadFinance)),
            ("GET", "/admin/reconcile/{org}", cap(ReadFinance)),
            ("GET", "/admin/budgets/{org}", cap(ReadFinance)),
            // ── 低敏只读基线（所有角色）──
            ("GET", "/admin/models", cap(ReadCatalog)),
            ("GET", "/admin/live-models", cap(ReadCatalog)),
            ("GET", "/admin/orgs", cap(ReadCatalog)),
            ("GET", "/admin/me", cap(ReadCatalog)),
            ("GET", "/admin/retention-config", cap(ReadCatalog)),
            ("GET", "/admin/genmedia/status", cap(ReadCatalog)),
            ("GET", "/admin/adaptive-rate", cap(ReadCatalog)),
            ("GET", "/admin/cache/exact", cap(ReadCatalog)),
            ("GET", "/admin/cache/prefix", cap(ReadCatalog)),
            ("GET", "/admin/retention/{org}/export", cap(ReadCatalog)),
            ("GET", "/admin/retention/{org}/summary", cap(ReadCatalog)),
            ("GET", "/admin/retention/{org}/dedup", cap(ReadCatalog)),
            // ── 留存内容读取 = break-glass（含超管都不自动穿过）──
            ("GET", "/admin/retention/{org}", content),
            ("GET", "/admin/retention/{org}/{trace}", content),
            ("GET", "/admin/retention/{org}/{trace}/replay", content),
            ("GET", "/admin/retention/{org}/recalibrate", content),
            // ── 运维（Operate）：providers 发现/应用/删除/路由重排 ──
            ("POST", "/admin/providers", cap(Operate)),
            ("POST", "/admin/providers/apply", cap(Operate)),
            ("POST", "/admin/providers/delete-batch", cap(Operate)),
            ("POST", "/admin/providers/remove-provider", cap(Operate)),
            ("DELETE", "/admin/providers/{alias}", cap(Operate)),
            ("PUT", "/admin/providers/{alias}/routing", cap(Operate)),
            // ── 运维：routing 模式/策略/语义/条件 CRUD ──
            ("GET", "/admin/routing/{org}", cap(Operate)),
            ("PUT", "/admin/routing/{org}", cap(Operate)),
            ("POST", "/admin/routing/{org}", cap(Operate)),
            (
                "PUT",
                "/admin/routing/{org}/semantic/threshold",
                cap(Operate),
            ),
            (
                "PUT",
                "/admin/routing/{org}/semantic/categories/{name}",
                cap(Operate),
            ),
            (
                "DELETE",
                "/admin/routing/{org}/semantic/categories/{name}",
                cap(Operate),
            ),
            ("POST", "/admin/routing/{org}/conditional", cap(Operate)),
            (
                "PUT",
                "/admin/routing/{org}/conditional/{idx}",
                cap(Operate),
            ),
            (
                "DELETE",
                "/admin/routing/{org}/conditional/{idx}",
                cap(Operate),
            ),
            // ── 运维：单租户结构 CRUD（树读 / org·team·project / vkey / 分层预算）──
            ("GET", "/admin/tenants/{org}", cap(Operate)),
            ("PUT", "/admin/tenants/{org}", cap(Operate)),
            ("POST", "/admin/tenants", cap(Operate)),
            ("POST", "/admin/tenants/{org}/teams", cap(Operate)),
            ("PUT", "/admin/tenants/{org}/teams/{team}", cap(Operate)),
            (
                "POST",
                "/admin/tenants/{org}/teams/{team}/projects",
                cap(Operate),
            ),
            (
                "PUT",
                "/admin/tenants/{org}/projects/{project}",
                cap(Operate),
            ),
            ("POST", "/admin/tenants/{org}/vkeys", cap(Operate)),
            ("PUT", "/admin/tenants/{org}/vkeys/{vkey}", cap(Operate)),
            (
                "POST",
                "/admin/tenants/{org}/vkeys/{vkey}/disable",
                cap(Operate),
            ),
            (
                "POST",
                "/admin/tenants/{org}/vkeys/{vkey}/enable",
                cap(Operate),
            ),
            ("POST", "/admin/tenants/{org}/budgets", cap(Operate)),
            ("DELETE", "/admin/tenants/{org}/budgets/{id}", cap(Operate)),
            // ── 企业 P1（plan W4/W5）：join code 管理 + 组织策略档案 = Operate + TenantScoped ──
            ("POST", "/admin/tenants/{org}/join-codes", cap(Operate)),
            ("GET", "/admin/tenants/{org}/join-codes", cap(Operate)),
            (
                "DELETE",
                "/admin/tenants/{org}/join-codes/{code}",
                cap(Operate),
            ),
            ("GET", "/admin/tenants/{org}/profile", cap(Operate)),
            ("PUT", "/admin/tenants/{org}/profile", cap(Operate)),
            // ── 运维：全局共享上游凭证 + 重载 + 限流写 ──
            ("GET", "/admin/credentials", cap(Operate)),
            ("PUT", "/admin/credentials", cap(Operate)),
            ("PUT", "/admin/credentials/rotation", cap(Operate)),
            ("DELETE", "/admin/credentials/{slot}", cap(Operate)),
            ("POST", "/admin/reload", cap(Operate)),
            ("GET", "/admin/ratelimits/{org}", cap(Operate)),
            ("PUT", "/admin/ratelimits/{org}", cap(Operate)),
            ("PUT", "/admin/retention/{org}/tier", cap(Operate)),
            ("GET", "/admin/model-library/overlay", cap(Operate)),
            ("GET", "/admin/model-library/overlay/history", cap(Operate)),
            ("POST", "/admin/model-library/capability-scan", cap(Operate)),
            ("GET", "/admin/network/local-ips", cap(Operate)),
            // ── break-glass 请求/列出/吊销 = Operate（审批另计，见下）──
            ("POST", "/admin/tenants/{org}/break-glass", cap(Operate)),
            ("GET", "/admin/tenants/{org}/break-glass", cap(Operate)),
            (
                "DELETE",
                "/admin/tenants/{org}/break-glass/{id}",
                cap(Operate),
            ),
            // ── break-glass 审批/拒绝 = ApproveBreakGlass（仅 Owner）──
            (
                "POST",
                "/admin/tenants/{org}/break-glass/{id}/approve",
                cap(ApproveBreakGlass),
            ),
            (
                "POST",
                "/admin/tenants/{org}/break-glass/{id}/deny",
                cap(ApproveBreakGlass),
            ),
            // ── 租户管理凭证（admin-credentials，RBAC token）= ManageOrgCredentials ──
            (
                "POST",
                "/admin/tenants/{org}/admin-credentials",
                cap(ManageOrgCredentials),
            ),
            (
                "GET",
                "/admin/tenants/{org}/admin-credentials",
                cap(ManageOrgCredentials),
            ),
            (
                "DELETE",
                "/admin/tenants/{org}/admin-credentials/{cred}",
                cap(ManageOrgCredentials),
            ),
            // ── per-org BYOK 上游凭证 = Operate ⊕ ManageOrgCredentials（双能力门）──
            (
                "GET",
                "/admin/tenants/{org}/credentials",
                any(Operate, ManageOrgCredentials),
            ),
            (
                "PUT",
                "/admin/tenants/{org}/credentials",
                any(Operate, ManageOrgCredentials),
            ),
            (
                "DELETE",
                "/admin/tenants/{org}/credentials/{slot}",
                any(Operate, ManageOrgCredentials),
            ),
            // ── 超管强权（Admin）：改计费基准 / 写外部 DNS / 平台 genmedia 凭证 / 写用户文件系统配置 ──
            ("PUT", "/admin/model-library/overlay", cap(Admin)),
            ("POST", "/admin/model-library/overlay/rollback", cap(Admin)),
            ("POST", "/admin/network/cloudflare-dns-sync", cap(Admin)),
            ("PUT", "/admin/genmedia/config", cap(Admin)),
            ("GET", "/admin/codex-config", cap(Admin)),
            ("PUT", "/admin/codex-config", cap(Admin)),
            ("PUT", "/admin/claude-code-config", cap(Admin)),
            ("GET", "/admin/claude-desktop/models", cap(Admin)),
            ("POST", "/admin/claude-desktop/models", cap(Admin)),
            ("PUT", "/admin/claude-desktop/models", cap(Admin)),
            (
                "DELETE",
                "/admin/claude-desktop/models/{target_alias}",
                cap(Admin),
            ),
            // ── 超管强权：删整组织 / GDPR 级联删 / 挖掘 opt-in / BYOK 覆盖 ──
            ("DELETE", "/admin/tenants/{org}", cap(Admin)),
            ("DELETE", "/admin/retention/{org}", cap(Admin)),
            ("DELETE", "/admin/retention/{org}/{trace}", cap(Admin)),
            ("PUT", "/admin/retention/{org}/mining-optin", cap(Admin)),
            ("GET", "/admin/byok", cap(Admin)),
            ("PUT", "/admin/byok/{org}", cap(Admin)),
        ];

        // (1) 逐条分类正确。
        for (m, p, want) in table {
            assert_eq!(access(m, p), *want, "分类漂移：{m} {p}");
        }

        // (2) app.rs 源码覆盖：admin 子 Router 注册的每条**路径**都必须在本表显式登记。
        //     app.rs 与本文件同目录；路由路径均为 `"/admin..."` 字符串字面量（注释里引用的路径不带引号）。
        //     注：本断言按**路径集**比对（丢方法维），**方法级**覆盖靠上方 (1) 的 `table` 逐条穷举
        //     每个 (method, path) 维持——二者当前 1:1 精确同步。若将来给某已存在路径新增一个方法却漏加
        //     表条目，本断言仍绿、(1) 也测不到，但 runtime 该 (method,path) 仍落 `_ => Admin` fail-closed
        //     兜底（安全方向），不致 fail-open。
        let app_src = include_str!("app.rs");
        let registered: std::collections::BTreeSet<&str> = app_src
            .split('"')
            .filter(|tok| tok.starts_with("/admin"))
            .collect();
        let classified: std::collections::BTreeSet<&str> =
            table.iter().map(|(_, p, _)| *p).collect();
        let missing: Vec<&&str> = registered.difference(&classified).collect();
        assert!(
            missing.is_empty(),
            "app.rs 注册但 required_access 未显式分类的 admin 路由（会 fail-closed 到超管，须显式登记 + 分类）：{missing:?}"
        );
        let stale: Vec<&&str> = classified.difference(&registered).collect();
        assert!(
            stale.is_empty(),
            "分类表含 app.rs 已不存在的陈旧 admin 路由（删除或订正）：{stale:?}"
        );

        // (3) 兜底 fail-closed（F12 核心）：**未登记**的敏感路由（不在 app.rs）必须 fail-closed 到超管，
        //     而非被模糊前缀静默授运维。这几条是假想的「未来新增但忘登记」路由。
        for (m, p) in [
            ("POST", "/admin/tenants/{org}/wipe-everything"),
            ("DELETE", "/admin/providers/{alias}/secrets"),
            ("PUT", "/admin/credentials/{slot}/rotate"),
            ("POST", "/admin/routing/{org}/exfiltrate"),
            ("GET", "/admin/brand-new-surface"),
        ] {
            assert_eq!(
                access(m, p),
                cap(Admin),
                "未登记路由 {m} {p} 必须 fail-closed 到超管（不得被模糊前缀兜底静默授运维=F12 fail-open）"
            );
        }
    }

    #[test]
    fn required_access_treats_head_as_get() {
        // axum get() 同时服务 HEAD → HEAD 必须走 GET 的能力（codex review P2）：
        // 否则 HEAD 落 fail-closed Admin，既误需超管、又令内容路由 HEAD 绕过 break-glass 标记致 handler 500。
        let head = Method::HEAD;
        assert_eq!(
            required_access(&head, Some("/admin/cost/{org}")),
            Access::Capability(Capability::ReadFinance),
            "HEAD /admin/cost 应同 GET 归财务"
        );
        assert_eq!(
            required_access(&head, Some("/admin/models")),
            Access::Capability(Capability::ReadCatalog),
            "HEAD /admin/models 应同 GET 归只读基线"
        );
        assert_eq!(
            required_access(&head, Some("/admin/retention/{org}/{trace}/replay")),
            Access::ContentRead,
            "HEAD 内容路由应同 GET 走 break-glass（而非 fail-closed Admin）"
        );
    }

    // ───── ADR 0015：授权判定纯函数（两层凭证 + org 谓词 + 能力细分）─────

    use super::{AuthzDecision, authz_decision};
    use crate::admin_cred::TenantPrincipal;
    use fflocore_types::OrgId;

    fn tp(org: &str, role: AdminRole) -> TenantPrincipal {
        TenantPrincipal {
            org_id: OrgId(org.to_string()),
            role,
            label: "lbl".to_string(),
        }
    }

    /// 断言放行且 actor 串符合预期。
    fn assert_grant(d: AuthzDecision, expect_actor: &str) {
        match d {
            AuthzDecision::GrantActor(a) => assert_eq!(a, expect_actor),
            _ => panic!("应放行并挂 actor {expect_actor}"),
        }
    }
    fn is_forbidden(d: &AuthzDecision) -> bool {
        matches!(d, AuthzDecision::Forbidden)
    }
    fn is_unauthorized(d: &AuthzDecision) -> bool {
        matches!(d, AuthzDecision::Unauthorized)
    }

    #[test]
    fn authz_platform_role_is_cross_tenant_no_org_predicate() {
        // 平台运维即便路由 {org}=acme、它「不属于」任何租户，也跨租户放行（我方运维语义）；actor 平台格式。
        let d = authz_decision(
            Access::Capability(Capability::Operate),
            RouteScope::TenantScoped,
            Some(AdminRole::Operator),
            false,
            None,
            Some("acme"),
            "ops-admin",
        );
        assert_grant(d, "ops-admin:operator");
    }

    #[test]
    fn authz_platform_role_insufficient_capability_forbidden() {
        // 平台审计够不着运维写（只读监督角色无 Operate 能力）→ 403。
        let d = authz_decision(
            Access::Capability(Capability::Operate),
            RouteScope::TenantScoped,
            Some(AdminRole::Auditor),
            false,
            None,
            Some("acme"),
            "ops-admin",
        );
        assert!(is_forbidden(&d));
    }

    #[test]
    fn authz_tenant_own_org_granted_with_tenant_actor() {
        // 租户运维操作**自己** org 的结构写 → 放行；actor = tenant:<org>:<role>:<label>（D5）。
        let p = tp("acme", AdminRole::Operator);
        let d = authz_decision(
            Access::Capability(Capability::Operate),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("acme"),
            "ops-admin",
        );
        assert_grant(d, "tenant:acme:operator:lbl");
    }

    #[test]
    fn authz_tenant_cross_org_forbidden_f45() {
        // **F45 核心**：租户运维持 acme 凭证去操作 globex 的路由 → 403（org 谓词不符），绝不跨租户。
        let p = tp("acme", AdminRole::Operator);
        let d = authz_decision(
            Access::Capability(Capability::Operate),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("globex"),
            "ops-admin",
        );
        assert!(is_forbidden(&d), "租户跨 org 必须 403（F45）");
    }

    #[test]
    fn authz_tenant_on_platform_only_forbidden() {
        // 租户运维够不着平台专属路由（providers/credentials/routing/强权…）→ 403，即便 org 匹配。
        let p = tp("acme", AdminRole::Operator);
        let d = authz_decision(
            Access::Capability(Capability::Operate),
            RouteScope::PlatformOnly,
            None,
            false,
            Some(&p),
            Some("acme"),
            "ops-admin",
        );
        assert!(is_forbidden(&d), "租户够不着平台专属路由");
    }

    #[test]
    fn authz_tenant_shared_catalog_granted_no_org_predicate() {
        // 共享低敏目录（无 {org}）：租户凭证能力满足即放行（导航 models/live-models）。
        let p = tp("acme", AdminRole::Auditor);
        let d = authz_decision(
            Access::Capability(Capability::ReadCatalog),
            RouteScope::Shared,
            None,
            false,
            Some(&p),
            None,
            "ops-admin",
        );
        assert_grant(d, "tenant:acme:auditor:lbl");
    }

    #[test]
    fn authz_tenant_insufficient_capability_forbidden() {
        // 租户审计员够不着运维写（Auditor 无 Operate）→ 403（即便 org 匹配）。
        let p = tp("acme", AdminRole::Auditor);
        let d = authz_decision(
            Access::Capability(Capability::Operate),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("acme"),
            "ops-admin",
        );
        assert!(is_forbidden(&d), "租户审计员无运维写能力");
    }

    // ───── ADR 0015 Step 2b：Tenant-Owner 自助管本 org 凭证 ─────

    #[test]
    fn authz_owner_manages_own_org_credentials() {
        // Owner 在**自己** org 管理凭证（ManageOrgCredentials + TenantScoped + org 匹配）→ 放行；租户 actor。
        let p = tp("acme", AdminRole::Owner);
        let d = authz_decision(
            Access::Capability(Capability::ManageOrgCredentials),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("acme"),
            "ops-admin",
        );
        assert_grant(d, "tenant:acme:owner:lbl");
    }

    #[test]
    fn authz_owner_cross_org_credentials_forbidden_f45() {
        // Owner 持 acme 凭证去管 globex 的凭证 → 403（org 谓词，F45）：客户公司只能管自己的 org。
        let p = tp("acme", AdminRole::Owner);
        let d = authz_decision(
            Access::Capability(Capability::ManageOrgCredentials),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("globex"),
            "ops-admin",
        );
        assert!(is_forbidden(&d), "Owner 跨 org 管凭证必须 403（F45）");
    }

    #[test]
    fn authz_tenant_non_owner_cannot_manage_credentials() {
        // 租户运维/审计**无** ManageOrgCredentials → 即便自己 org 也 403（只有 Owner 能自管凭证）。
        for r in [AdminRole::Operator, AdminRole::Auditor] {
            let p = tp("acme", r);
            let d = authz_decision(
                Access::Capability(Capability::ManageOrgCredentials),
                RouteScope::TenantScoped,
                None,
                false,
                Some(&p),
                Some("acme"),
                "ops-admin",
            );
            assert!(
                is_forbidden(&d),
                "{r:?} 无 ManageOrgCredentials，不能管凭证"
            );
        }
    }

    #[test]
    fn authz_platform_superadmin_manages_any_org_credentials() {
        // 平台超管跨租户 bootstrap：管任意 org 凭证（无 org 谓词，能力满足）→ 放行；平台 actor。
        let d = authz_decision(
            Access::Capability(Capability::ManageOrgCredentials),
            RouteScope::TenantScoped,
            Some(AdminRole::Superadmin),
            false,
            None,
            Some("globex"),
            "ops-admin",
        );
        assert_grant(d, "ops-admin:superadmin");
    }

    #[test]
    fn authz_no_credential_unauthorized() {
        // 无平台角色、无租户主体 → 401。
        let d = authz_decision(
            Access::Capability(Capability::ReadCatalog),
            RouteScope::Shared,
            None,
            false,
            None,
            None,
            "ops-admin",
        );
        assert!(is_unauthorized(&d));
    }

    #[test]
    fn authz_any_capability_or_semantics() {
        use Capability::{ManageOrgCredentials, Operate};
        // AnyCapability(Operate, ManageOrgCredentials)：Operator 持 Operate → 放行（TenantScoped + org 匹配）。
        let p = tp("acme", AdminRole::Operator);
        let d = authz_decision(
            Access::AnyCapability(Operate, ManageOrgCredentials),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("acme"),
            "ops-admin",
        );
        assert_grant(d, "tenant:acme:operator:lbl");
        // Owner 持 ManageOrgCredentials → 放行（TenantScoped + org 匹配）。
        let p = tp("acme", AdminRole::Owner);
        let d = authz_decision(
            Access::AnyCapability(Operate, ManageOrgCredentials),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("acme"),
            "ops-admin",
        );
        assert_grant(d, "tenant:acme:owner:lbl");
        // Auditor 无两者（只读监督）→ 403。
        let p = tp("acme", AdminRole::Auditor);
        let d = authz_decision(
            Access::AnyCapability(Operate, ManageOrgCredentials),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("acme"),
            "ops-admin",
        );
        assert!(
            is_forbidden(&d),
            "Auditor 无 Operate/ManageOrgCredentials → 403"
        );
        // Owner 跨 org → 403（org 谓词）。
        let p = tp("acme", AdminRole::Owner);
        let d = authz_decision(
            Access::AnyCapability(Operate, ManageOrgCredentials),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&p),
            Some("globex"),
            "ops-admin",
        );
        assert!(is_forbidden(&d), "Owner 跨 org → 403（F45）");
        // 平台超管 → 放行（无 org 谓词）。
        let d = authz_decision(
            Access::AnyCapability(Operate, ManageOrgCredentials),
            RouteScope::TenantScoped,
            Some(AdminRole::Superadmin),
            false,
            None,
            Some("globex"),
            "ops-admin",
        );
        assert_grant(d, "ops-admin:superadmin");
    }

    #[test]
    fn authz_content_read_break_glass_paths() {
        use AdminRole::{Auditor, Operator, Owner, Superadmin};
        // content-read token → 放行内容（平台 break-glass；token 路径先于 scope 判定，TenantScoped 不挡）。
        assert!(matches!(
            authz_decision(
                Access::ContentRead,
                RouteScope::TenantScoped,
                None,
                true,
                None,
                Some("acme"),
                "ops-admin"
            ),
            AuthzDecision::GrantContent
        ));
        // 平台超管（角色 token）非 break-glass → 403（D-PRIV：平台读内容须 break-glass，含超管）。
        assert!(is_forbidden(&authz_decision(
            Access::ContentRead,
            RouteScope::TenantScoped,
            Some(Superadmin),
            false,
            None,
            Some("acme"),
            "ops-admin"
        )));
        // 租户 Owner **直读本组织**内容（ReadContent 仅 Owner）→ 放行，记 owner actor（非 break-glass，Step 2c→Owner 直读）。
        let owner = tp("acme", Owner);
        assert_grant(
            authz_decision(
                Access::ContentRead,
                RouteScope::TenantScoped,
                None,
                false,
                Some(&owner),
                Some("acme"),
                "ops-admin",
            ),
            "tenant:acme:owner:lbl",
        );
        // 租户 Owner 读**他** org（globex）内容 → 403（org 谓词 F45）。
        assert!(is_forbidden(&authz_decision(
            Access::ContentRead,
            RouteScope::TenantScoped,
            None,
            false,
            Some(&owner),
            Some("globex"),
            "ops-admin"
        )));
        // 租户运维/审计（非 Owner，无 ReadContent）读本组织内容 → 403（D-PRIV：内容读仅 Owner）。
        for r in [Operator, Auditor] {
            let p = tp("acme", r);
            assert!(
                is_forbidden(&authz_decision(
                    Access::ContentRead,
                    RouteScope::TenantScoped,
                    None,
                    false,
                    Some(&p),
                    Some("acme"),
                    "ops-admin"
                )),
                "租户 {r:?} 无内容读取（仅 Owner）"
            );
        }
        // 无任何凭证 → 401。
        assert!(is_unauthorized(&authz_decision(
            Access::ContentRead,
            RouteScope::TenantScoped,
            None,
            false,
            None,
            Some("acme"),
            "ops-admin"
        )));
    }

    #[test]
    fn required_access_tenant_admin_credentials_routes() {
        use Capability::ManageOrgCredentials;
        // Step 2b：签发/列出/吊销租户管理凭证 = `ManageOrgCredentials`（平台超管 ⊕ 租户 Owner）。
        for (m, p) in [
            ("POST", "/admin/tenants/{org}/admin-credentials"),
            ("GET", "/admin/tenants/{org}/admin-credentials"),
            ("DELETE", "/admin/tenants/{org}/admin-credentials/{cred}"),
        ] {
            assert_eq!(
                access(m, p),
                Access::Capability(ManageOrgCredentials),
                "{m} {p} 应需 ManageOrgCredentials（Owner/超管）"
            );
        }
    }

    /// per-org BYOK **上游凭证**（ADR 0017 D5 写侧）：双能力门（Operate⊕ManageOrgCredentials）+ 租户作用域。
    /// 平台运维（Operator）与租户 Owner 均可管理本 org 上游凭证；不与上方租户管理凭证 admin-credentials 混档。
    #[test]
    fn per_org_byok_credentials_routes_dual_capability_tenant_scoped() {
        use Capability::{ManageOrgCredentials, Operate};
        for (m, p) in [
            ("GET", "/admin/tenants/{org}/credentials"),
            ("PUT", "/admin/tenants/{org}/credentials"),
            ("DELETE", "/admin/tenants/{org}/credentials/{slot}"),
        ] {
            assert_eq!(
                access(m, p),
                Access::AnyCapability(Operate, ManageOrgCredentials),
                "{m} {p} per-org BYOK 凭证应需 Operate⊕ManageOrgCredentials"
            );
            assert_eq!(
                route_scope(&Method::from_bytes(m.as_bytes()).unwrap(), Some(p)),
                RouteScope::TenantScoped,
                "{m} {p} per-org BYOK 凭证应租户作用域（Owner 经 org 谓词限本 org）"
            );
        }
        // 不与租户管理凭证（admin-credentials）混淆：后者仍 ManageOrgCredentials + TenantScoped。
        assert_eq!(
            access("GET", "/admin/tenants/{org}/admin-credentials"),
            Access::Capability(Capability::ManageOrgCredentials),
            "admin-credentials 不得被 …/credentials 前缀臂误捕获"
        );
        assert_eq!(
            route_scope(&Method::GET, Some("/admin/tenants/{org}/admin-credentials")),
            RouteScope::TenantScoped,
        );
    }

    // ───── ADR 0015 Step 2c：break-glass 内容读取审批（consent flow）─────

    #[test]
    fn required_access_break_glass_routes() {
        use Capability::{ApproveBreakGlass, Operate};
        // 审批/拒绝 = ApproveBreakGlass（仅 Owner，consent 须租户）。
        for (m, p) in [
            ("POST", "/admin/tenants/{org}/break-glass/{id}/approve"),
            ("POST", "/admin/tenants/{org}/break-glass/{id}/deny"),
        ] {
            assert_eq!(
                access(m, p),
                Access::Capability(ApproveBreakGlass),
                "{m} {p} 应需 ApproveBreakGlass（仅 Owner）"
            );
        }
        // 请求/列出/吊销 = Operate（请求另由 route_scope 限平台发起）。
        for (m, p) in [
            ("POST", "/admin/tenants/{org}/break-glass"),
            ("GET", "/admin/tenants/{org}/break-glass"),
            ("DELETE", "/admin/tenants/{org}/break-glass/{id}"),
        ] {
            assert_eq!(
                access(m, p),
                Access::Capability(Operate),
                "{m} {p} 应需 Operate"
            );
        }
    }

    #[test]
    fn authz_break_glass_consent_directionality() {
        use AdminRole::{Operator, Owner, Superadmin};
        // ① 平台运营发起请求（PlatformOnly + Operate）→ 放行（跨租户，我方运维语义）。
        assert_grant(
            authz_decision(
                Access::Capability(Capability::Operate),
                RouteScope::PlatformOnly,
                Some(Operator),
                false,
                None,
                Some("acme"),
                "ops-admin",
            ),
            "ops-admin:operator",
        );
        // ② 租户 Owner 够不着 PlatformOnly 的请求端点（租户不发起读自己内容的请求）→ 403。
        let owner = tp("acme", Owner);
        assert!(is_forbidden(&authz_decision(
            Access::Capability(Capability::Operate),
            RouteScope::PlatformOnly,
            None,
            false,
            Some(&owner),
            Some("acme"),
            "ops-admin",
        )));
        // ③ 租户 Owner 审批本 org（ApproveBreakGlass + TenantScoped + org 匹配）→ 放行；租户 actor。
        assert_grant(
            authz_decision(
                Access::Capability(Capability::ApproveBreakGlass),
                RouteScope::TenantScoped,
                None,
                false,
                Some(&owner),
                Some("acme"),
                "ops-admin",
            ),
            "tenant:acme:owner:lbl",
        );
        // ④ **核心 consent 闸**：平台超管**不能**审批（无 ApproveBreakGlass 能力）→ 403，杜绝自我审批。
        assert!(
            is_forbidden(&authz_decision(
                Access::Capability(Capability::ApproveBreakGlass),
                RouteScope::TenantScoped,
                Some(Superadmin),
                false,
                None,
                Some("acme"),
                "ops-admin",
            )),
            "平台超管不可审批 break-glass（consent 须来自租户）"
        );
        // ⑤ Owner 审批他 org（globex）→ 403（org 谓词 F45）。
        assert!(is_forbidden(&authz_decision(
            Access::Capability(Capability::ApproveBreakGlass),
            RouteScope::TenantScoped,
            None,
            false,
            Some(&owner),
            Some("globex"),
            "ops-admin",
        )));
    }

    // ───── ADR 0015 D2.4：路由 → 归属作用域（平台↔租户能力细分）─────

    fn scope(method: &str, pattern: &str) -> RouteScope {
        route_scope(
            &Method::from_bytes(method.as_bytes()).unwrap(),
            Some(pattern),
        )
    }

    #[test]
    fn route_scope_platform_only_infra_and_strong_powers() {
        for (m, p) in [
            // 基础设施
            ("POST", "/admin/reload"),
            ("POST", "/admin/providers"),
            ("DELETE", "/admin/providers/{alias}"),
            ("GET", "/admin/credentials"),
            ("PUT", "/admin/credentials"),
            ("PUT", "/admin/credentials/rotation"),
            // per-org BYOK 上游凭证已改 TenantScoped（Owner 自助），见 route_scope_tenant_scoped_own_org。
            ("GET", "/admin/routing/{org}"),
            ("PUT", "/admin/routing/{org}"),
            // 强权
            ("DELETE", "/admin/retention/{org}"),
            ("PUT", "/admin/retention/{org}/mining-optin"),
            ("GET", "/admin/byok"),
            ("PUT", "/admin/byok/{org}"),
            // 内容读取已改 TenantScoped（Step 2c→Owner 直读），见 route_scope_tenant_scoped_own_org。
            // 跨租户 / 建租户根 / 全局配置
            ("GET", "/admin/orgs"),
            ("POST", "/admin/tenants"),
            ("GET", "/admin/retention-config"),
            // 模型库 overlay 改全局计费基准，含 G4 历史/回滚——租户够不着。
            ("GET", "/admin/model-library/overlay"),
            ("PUT", "/admin/model-library/overlay"),
            ("GET", "/admin/model-library/overlay/history"),
            ("POST", "/admin/model-library/overlay/rollback"),
        ] {
            assert_eq!(
                scope(m, p),
                RouteScope::PlatformOnly,
                "{m} {p} 应为平台专属"
            );
        }
    }

    #[test]
    fn route_scope_tenant_scoped_own_org() {
        for (m, p) in [
            // 财务 / 审计 / 限流
            ("GET", "/admin/usage/{org}"),
            ("GET", "/admin/cost/{org}"),
            ("GET", "/admin/budgets/{org}"),
            ("GET", "/admin/audit/{org}"),
            ("GET", "/admin/ratelimits/{org}"),
            ("PUT", "/admin/ratelimits/{org}"),
            // per-org BYOK 上游凭证（Owner 自助 + 平台运维，TenantScoped + 双能力门）
            ("GET", "/admin/tenants/{org}/credentials"),
            ("PUT", "/admin/tenants/{org}/credentials"),
            ("DELETE", "/admin/tenants/{org}/credentials/{slot}"),
            // 留存档位 + 元数据
            ("PUT", "/admin/retention/{org}/tier"),
            ("GET", "/admin/retention/{org}/summary"),
            ("GET", "/admin/retention/{org}/export"),
            ("GET", "/admin/retention/{org}/dedup"),
            // 内容读取（Step 2c→Owner 直读，TenantScoped；平台经 content-read token 仍可 break-glass 读）
            ("GET", "/admin/retention/{org}"),
            ("GET", "/admin/retention/{org}/{trace}"),
            ("GET", "/admin/retention/{org}/{trace}/replay"),
            ("GET", "/admin/retention/{org}/recalibrate"),
            // 单租户结构树
            ("GET", "/admin/tenants/{org}"),
            ("PUT", "/admin/tenants/{org}"),
            ("POST", "/admin/tenants/{org}/teams"),
            ("POST", "/admin/tenants/{org}/vkeys"),
            ("PUT", "/admin/tenants/{org}/vkeys/{vkey}"),
            ("POST", "/admin/tenants/{org}/vkeys/{vkey}/disable"),
            ("POST", "/admin/tenants/{org}/budgets"),
            ("DELETE", "/admin/tenants/{org}/budgets/{id}"),
            // 租户管理凭证（Step 2b：Owner 自助管本 org；route_scope 改 TenantScoped 走 org 谓词）
            ("POST", "/admin/tenants/{org}/admin-credentials"),
            ("GET", "/admin/tenants/{org}/admin-credentials"),
            ("DELETE", "/admin/tenants/{org}/admin-credentials/{cred}"),
            // break-glass（Step 2c）：列出/审批/拒绝/吊销 TenantScoped（Owner 经 org 谓词；请求另归 PlatformOnly）
            ("GET", "/admin/tenants/{org}/break-glass"),
            ("POST", "/admin/tenants/{org}/break-glass/{id}/approve"),
            ("POST", "/admin/tenants/{org}/break-glass/{id}/deny"),
            ("DELETE", "/admin/tenants/{org}/break-glass/{id}"),
        ] {
            assert_eq!(
                scope(m, p),
                RouteScope::TenantScoped,
                "{m} {p} 应为租户作用域"
            );
        }
        // break-glass **请求**平台发起 → PlatformOnly（租户不发起读自己内容的请求；先于通配 break-glass 截获）。
        assert_eq!(
            scope("POST", "/admin/tenants/{org}/break-glass"),
            RouteScope::PlatformOnly,
            "break-glass 请求应平台专属"
        );
    }

    #[test]
    fn route_scope_shared_catalog_and_failclosed() {
        // 共享低敏目录（无 org，租户导航需要）+ 身份内省 whoami。
        assert_eq!(scope("GET", "/admin/models"), RouteScope::Shared);
        assert_eq!(scope("GET", "/admin/live-models"), RouteScope::Shared);
        assert_eq!(scope("GET", "/admin/me"), RouteScope::Shared);
        // HEAD 同 GET。
        assert_eq!(
            route_scope(&Method::HEAD, Some("/admin/models")),
            RouteScope::Shared
        );
        assert_eq!(
            route_scope(&Method::HEAD, Some("/admin/usage/{org}")),
            RouteScope::TenantScoped,
            "HEAD 应同 GET 归租户作用域"
        );
        // 未识别 / 无 MatchedPath → fail-closed 平台专属。
        assert_eq!(
            scope("GET", "/admin/some-future-route"),
            RouteScope::PlatformOnly
        );
        assert_eq!(
            route_scope(&Method::GET, None),
            RouteScope::PlatformOnly,
            "无 MatchedPath 应 fail-closed 平台专属"
        );
    }

    #[test]
    fn required_access_unmapped_is_fail_closed_admin() {
        // 未识别的 /admin/* → 超管（fail-closed，逼新增敏感路由显式登记）。
        assert_eq!(
            access("GET", "/admin/some-future-route"),
            Access::Capability(Capability::Admin)
        );
        // 无 MatchedPath → 同样 fail-closed。
        assert_eq!(
            required_access(&Method::GET, None),
            Access::Capability(Capability::Admin)
        );
    }

    // ───── token 解析（含财务 + break-glass）─────

    #[test]
    fn from_config_legacy_token_maps_to_superadmin() {
        // 旧单 token 部署：仅 FFLOCORE_ADMIN_TOKEN → 映射为 superadmin（向后兼容）。
        let cfg = GatewayConfig {
            admin_token: Some("legacy".into()),
            ..GatewayConfig::default()
        };
        let t = AdminTokens::from_config(&cfg);
        assert_eq!(t.role_for("legacy"), Some(AdminRole::Superadmin));
        assert_eq!(t.role_for("nope"), None);
    }

    #[test]
    fn from_config_explicit_superadmin_wins_over_legacy() {
        let cfg = GatewayConfig {
            admin_token: Some("legacy".into()),
            admin_token_superadmin: Some("super".into()),
            ..GatewayConfig::default()
        };
        let t = AdminTokens::from_config(&cfg);
        assert_eq!(t.role_for("super"), Some(AdminRole::Superadmin));
        assert_eq!(t.role_for("legacy"), None);
    }

    #[test]
    fn role_for_resolves_each_tier() {
        let cfg = GatewayConfig {
            admin_token_auditor: Some("aud".into()),
            admin_token_operator: Some("op".into()),
            admin_token_superadmin: Some("su".into()),
            ..GatewayConfig::default()
        };
        let t = AdminTokens::from_config(&cfg);
        assert_eq!(t.role_for("aud"), Some(AdminRole::Auditor));
        assert_eq!(t.role_for("op"), Some(AdminRole::Operator));
        assert_eq!(t.role_for("su"), Some(AdminRole::Superadmin));
        assert_eq!(t.role_for("x"), None);
    }

    #[test]
    fn any_configured_includes_role_tokens() {
        // migration 0015：静态 content-read token 已废弃，admin 面开关只看角色 token。
        assert!(!AdminTokens::from_config(&GatewayConfig::default()).any_configured());
        let only_aud = AdminTokens::from_config(&GatewayConfig {
            admin_token_auditor: Some("aud".into()),
            ..GatewayConfig::default()
        });
        assert!(only_aud.any_configured(), "仅配审计 → admin 面已开");
        assert!(AdminTokens::single_superadmin("s").any_configured());
    }

    // ───── SEC-SECRET-1 弱凭证卫检 + AUTHZ-ROLE-MULTIMATCH-5（T9 启动失败语义族）─────

    #[test]
    fn weak_secret_reason_flags_placeholder_short_and_lowentropy() {
        use super::weak_secret_reason;
        // 占位/示例串（`.env.prod.example` 的 `change-me-strong-random` 长但弱；docker dev 口令）。
        assert!(weak_secret_reason("change-me-strong-random").is_some());
        assert!(
            weak_secret_reason("CHANGE-ME-abc").is_some(),
            "占位匹配须大小写不敏感"
        );
        assert!(weak_secret_reason("pantheon_dev").is_some());
        assert!(weak_secret_reason("fflocore_dev").is_some());
        // ★回归闸★：上面两条都短于 16，**光靠长度闸也会过**——即占位名单被改错时它们照样绿。
        // 故必须再钉一条「够长、够熵、只有占位闸能拦」的派生串：仓库 dev 口令加后缀正是最可能被
        // 运营方拿来当 admin token 的形态。改名 sweep 把 `pantheon_dev` 换成 `fflocore_dev` 时，
        // 恰恰是这一条从拒启动变成了静默放行。
        for derived in ["pantheon_dev_admin_2026", "fflocore_dev_admin_2026"] {
            assert!(
                weak_secret_reason(derived).is_some(),
                "{derived}：≥16 字符且高熵，只有占位闸能拦——占位名单与仓库实际占位值脱钩即在此暴露"
            );
        }
        // 过短（< 16）。
        assert!(weak_secret_reason("admin").is_some());
        assert!(weak_secret_reason("shorttoken12").is_some());
        // 低熵（16 长但相异字符 < 6）。
        assert!(weak_secret_reason("aaaaaaaaaaaaaaaa").is_some());
        // 够强（长、多样、非占位）→ 放行。
        assert!(weak_secret_reason("7f3a9c1e5b2d8046kZqW").is_none());
    }

    #[test]
    fn strength_violations_empty_for_strong_distinct_tokens() {
        let t = AdminTokens::from_config(&GatewayConfig {
            admin_token_auditor: Some("aud_7f3a9c1e5b2d8046kZ".into()),
            admin_token_operator: Some("op_2e9d4b7a1c6f5308Qw".into()),
            admin_token_superadmin: Some("su_5a1c8e3f9b2d7046Lm".into()),
            ..GatewayConfig::default()
        });
        assert!(t.strength_violations().is_empty(), "强互异 token 应无违规");
    }

    #[test]
    fn strength_violations_flag_role_token_collision() {
        // auditor 与 superadmin 配同一（本身够强的）token → 角色撞值违规（ROLE-MULTIMATCH-5）。
        let t = AdminTokens::from_config(&GatewayConfig {
            admin_token_auditor: Some("shared_7f3a9c1e5b2d8046".into()),
            admin_token_superadmin: Some("shared_7f3a9c1e5b2d8046".into()),
            ..GatewayConfig::default()
        });
        let v = t.strength_violations();
        assert!(
            v.iter().any(|s| s.contains("相同")),
            "角色 token 撞值应被标为违规：{v:?}"
        );
    }

    #[test]
    fn role_for_collision_deescalates_to_lowest_privilege() {
        // 万一误配同值 token（启动卫检本应先拦），role_for break 首匹配 → 返回**最低权** Auditor
        // （遍历序 auditor→operator→superadmin），而非最高权 Superadmin：撞值走降权 fail-safe。
        let t = AdminTokens::from_config(&GatewayConfig {
            admin_token_auditor: Some("collide".into()),
            admin_token_superadmin: Some("collide".into()),
            ..GatewayConfig::default()
        });
        assert_eq!(
            t.role_for("collide"),
            Some(AdminRole::Auditor),
            "撞值须降权到最低权（Auditor），绝不静默提权到 Superadmin"
        );
    }

    #[test]
    #[should_panic(expected = "SEC-SECRET-1")]
    fn enforce_admin_token_strength_panics_on_weak_by_default() {
        // T9 弱凭证守护：占位 admin token + 未放行 → 启动 fail-fast panic。
        super::enforce_admin_token_strength(
            &AdminTokens::single_superadmin("change-me-strong-random"),
            false,
        );
    }

    #[test]
    fn enforce_admin_token_strength_warns_when_allow_weak() {
        // dev/离线逃生舱：allow_weak=true → 降级 warn、不 panic。
        super::enforce_admin_token_strength(
            &AdminTokens::single_superadmin("change-me-strong-random"),
            true,
        );
    }

    #[test]
    fn enforce_admin_token_strength_noop_on_strong() {
        // 强 token + 未放行 → 不 panic（正常生产启动路径）。
        super::enforce_admin_token_strength(
            &AdminTokens::single_superadmin("7f3a9c1e5b2d8046kZqW"),
            false,
        );
    }
}

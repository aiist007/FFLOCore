-- P2a.1 租户身份脊柱首迁移：Organization→Team→Project→VirtualKey + 治理对象表桩。
-- 设计要点（architecture §5.1 / §5.2 / §5.5）：
--   · id 用 TEXT：对齐既有 OrgId(String)；config TenantCredentials 已按 OrgId slug 键控，DB 同值零桥接。
--   · org_id 冗余下沉到**每张**治理表 → 行级隔离单一收口（OrgScope）永远可直接 `WHERE org_id` 免 join（F5.4 防越权）。
--   · 真实 provider key 绝不入库：VirtualKey 仅存 key_hash；真实凭证在 KMS、运行时 L4 dynamic 按租户注入（§5.2/§5.3）。
--   · 凭证红线：本迁移不含任何真实 key；docker-compose 的弱口令仅 dev 用，绝不用于真实环境。

CREATE TABLE organization (
    id         TEXT PRIMARY KEY,
    name       TEXT        NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE team (
    id         TEXT PRIMARY KEY,
    org_id     TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    name       TEXT        NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_team_org ON team (org_id);

CREATE TABLE project (
    id         TEXT PRIMARY KEY,
    team_id    TEXT        NOT NULL REFERENCES team(id)         ON DELETE CASCADE,
    org_id     TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    name       TEXT        NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_project_team ON project (team_id);
CREATE INDEX idx_project_org ON project (org_id);

-- VirtualKey（治理枢纽 §5.2）：鉴权 + 成本归因 + 限流三合一。绝不持有真实 provider key（仅 key_hash）。
CREATE TABLE virtual_key (
    id             TEXT PRIMARY KEY,
    org_id         TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    team_id        TEXT        NOT NULL REFERENCES team(id)         ON DELETE CASCADE,
    project_id     TEXT        NOT NULL REFERENCES project(id)      ON DELETE CASCADE,
    key_hash       TEXT        NOT NULL,
    allowed_models TEXT[]      NOT NULL DEFAULT '{}',
    disabled       BOOLEAN     NOT NULL DEFAULT false,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX idx_vkey_hash ON virtual_key (key_hash);
CREATE INDEX idx_vkey_org ON virtual_key (org_id);

-- ===== 治理对象表桩（architecture §5.5）：P2b 填充行为；此处仅建表 + 守 org_id 下沉不变量 =====

-- Budget（分层预算 F4.3）：amount/used 用 NUMERIC（精确货币，禁 float）。
CREATE TABLE budget (
    id             TEXT PRIMARY KEY,
    org_id         TEXT          NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    scope_level    TEXT          NOT NULL,          -- 'org' | 'team' | 'project' | 'virtual_key'
    scope_id       TEXT          NOT NULL,          -- 指向对应层级行的 id
    amount         NUMERIC(20, 6) NOT NULL,
    used           NUMERIC(20, 6) NOT NULL DEFAULT 0,
    reset_window   TEXT,                            -- 'daily' | 'monthly' | NULL=不重置
    soft_threshold NUMERIC(5, 4),                   -- 0..1 软阈占比
    hard_threshold NUMERIC(5, 4),
    created_at     TIMESTAMPTZ   NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ   NOT NULL DEFAULT now()
);
CREATE INDEX idx_budget_org ON budget (org_id);

-- AuditLog（actor 审计 F6.1）：append-only —— P2b.5 收口为仅追加（无 update/delete 路径）。
CREATE TABLE audit_log (
    id     BIGSERIAL PRIMARY KEY,
    org_id TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    actor  TEXT        NOT NULL,
    action TEXT        NOT NULL,
    target TEXT,
    result TEXT        NOT NULL,
    at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_audit_org ON audit_log (org_id);
CREATE INDEX idx_audit_actor ON audit_log (actor);

-- RoutePolicy（L3 路由策略）：条件 → 目标模型/梯度；condition/targets 用 JSONB。
CREATE TABLE route_policy (
    id         TEXT PRIMARY KEY,
    org_id     TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    name       TEXT        NOT NULL,
    condition  JSONB       NOT NULL DEFAULT '{}',
    targets    JSONB       NOT NULL DEFAULT '[]',
    semantic   BOOLEAN     NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_route_org ON route_policy (org_id);

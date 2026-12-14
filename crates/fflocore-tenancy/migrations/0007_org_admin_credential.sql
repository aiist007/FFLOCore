-- RBAC Step 2a（ADR 0015 归属轴）：**租户级管理凭证**——把「客户公司管理账户」落到 DB。
-- 设计要点（ADR 0015 D1/D3，对齐 architecture §5.2 凭证红线）：
--   · 与数据面 virtual_key **同构**但**独立成表**：管理凭证绑 (org_id, 功能角色)，不掺推理 vkey 的
--     team/project/allowed_models 语义——干净隔离，避免撑大 vkey。
--   · **绝不持有明文**：仅存 SHA-256 `key_hash`（与 vkey 同一 `hash_key` 约定）；明文只签发时返一次。
--   · org_id 冗余下沉 + ON DELETE CASCADE：删租户连带回收其管理凭证；行级隔离仍单一收口 OrgScope。
--   · `role` 仅租户侧功能角色（auditor/finance/operator）——**租户无 superadmin、无平台强权**（GDPR/BYOK
--     /providers/reload 恒属平台 env token）；CHECK 在库层兜底，杜绝写入越权角色（防御纵深）。
--   · 凭证红线：本迁移不含任何真实 key。

CREATE TABLE org_admin_credential (
    id         TEXT PRIMARY KEY,
    org_id     TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    role       TEXT        NOT NULL CHECK (role IN ('auditor', 'finance', 'operator')),
    label      TEXT        NOT NULL,   -- 人类可读标签（审计 actor 用，如 'finance-team'）
    key_hash   TEXT        NOT NULL,
    disabled   BOOLEAN     NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- 鉴权按 key_hash 精确命中（与 vkey 同款唯一索引；跨 org 唯一，因 hash 全局唯一）。
CREATE UNIQUE INDEX idx_org_admin_cred_hash ON org_admin_credential (key_hash);
-- 列某 org 的全部管理凭证（OrgScope `WHERE org_id`）。
CREATE INDEX idx_org_admin_cred_org ON org_admin_credential (org_id);

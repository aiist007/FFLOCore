-- RBAC Step 2c（ADR 0015 归属轴）：break-glass 内容读取审批——**平台读租户内容需该租户 Owner 同意**。
-- 设计要点（ADR 0015 D6，consent flow，定向由用户拍板）：
--   · 定向：平台运营要读某租户留存内容（排障/支持）→ 发 break-glass 请求 → 该租户 Owner 审批 → 平台获一个
--     TTL 限时、绑该 org 的内容读 grant（全程落审计，到期自动回收）。直接治「平台裸看」硬伤（ADR §1.1 / D-PRIV）。
--   · 同意 = 「为本 org 开一个 N 秒 break-glass 窗口」：窗口内平台持 content-read token 方可读该 org 内容；
--     窗口外 / 未审批 → 403（即便持 content-read token）。本表是窗口的**事实源**。
--   · **无 token/hash**：grant 不另发凭证（content-read token 仍是平台 env token、不分发）——授权 = 「该 org 有
--     active（approved 且未过期）请求」。Step 3 引自然人后可细化到「按请求者」。
--   · org_id 冗余 + ON DELETE CASCADE：删租户连带回收其 break-glass 历史；行级隔离仍单一收口 OrgScope。
--   · 凭证红线：本迁移不含任何真实 key。

CREATE TABLE break_glass_request (
    id           TEXT PRIMARY KEY,
    org_id       TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    reason       TEXT        NOT NULL,   -- 平台为何要读（排障工单号/事由）：进审计、供 Owner 审批时判断
    requested_by TEXT        NOT NULL,   -- 平台请求者 actor（如 ops-admin:operator）
    status       TEXT        NOT NULL DEFAULT 'pending'
                 CHECK (status IN ('pending', 'approved', 'denied', 'revoked', 'expired')),
    approved_by  TEXT,                   -- 审批/拒绝/吊销的租户 Owner actor（tenant:<org>:owner:<label>）
    ttl_seconds  INTEGER     NOT NULL,   -- 审批后窗口时长（秒）：请求时给、approve 时据此算 expires_at
    requested_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    decided_at   TIMESTAMPTZ,            -- approve/deny/revoke 时刻
    expires_at   TIMESTAMPTZ             -- = decided_at + ttl_seconds（仅 approved 行有值）
);
-- 列某 org 的请求（OrgScope `WHERE org_id`）。
CREATE INDEX idx_break_glass_org ON break_glass_request (org_id);
-- active 窗口判定（status='approved' AND expires_at > now()）+ reaper 扫过期（status + expires_at）加速。
CREATE INDEX idx_break_glass_active ON break_glass_request (org_id, status, expires_at);

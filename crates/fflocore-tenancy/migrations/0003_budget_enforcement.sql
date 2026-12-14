-- P2b.2 分层预算：告警幂等源 + 分层窗口聚合索引。budget 表本身在 0001 已建桩、本迁移不改其结构。

-- 软阈告警幂等源（append-only）：UNIQUE(budget_id, window_start, level) = “一窗口一级一次”天然幂等键。
CREATE TABLE budget_alert (
    id           TEXT PRIMARY KEY,
    org_id       TEXT NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    budget_id    TEXT NOT NULL REFERENCES budget(id) ON DELETE CASCADE,
    window_start TIMESTAMPTZ NOT NULL,
    level        TEXT NOT NULL,            -- 'soft'（本卡仅软阈告警）
    at           TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (budget_id, window_start, level)
);
CREATE INDEX idx_budget_alert_org ON budget_alert (org_id);

-- 分层窗口聚合走索引（0002 仅 (org_id, created_at) / (org_id, project_id)）。
CREATE INDEX idx_usage_org_team_created    ON inference_usage (org_id, team_id, created_at);
CREATE INDEX idx_usage_org_project_created ON inference_usage (org_id, project_id, created_at);
CREATE INDEX idx_usage_org_vkey_created    ON inference_usage (org_id, virtual_key_id, created_at);

-- 预算查找（按 org + 层级 + scope）。
CREATE INDEX idx_budget_scope ON budget (org_id, scope_level, scope_id);

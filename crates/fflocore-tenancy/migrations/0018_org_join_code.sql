-- 企业 P1（plan W4 / 契约 D3/D4）：org_join_code —— 管理员签发的一次性席位接入码。
--
-- 纪律：
--   · 库内只存 hash_key(code)（SHA-256，无盐）；明文仅签发响应回一次，列表接口永不外返
--     明文/hash（同 vkey `sk_` 纪律）。明文形状 = `jc_` + 64 lowerhex（256-bit）。
--   · org/team/project 三 FK CASCADE（code 随 org 生命周期删除——它不是审计史）。
--   · used_by_vkey_id 是**历史关联**：不加 FK、不因 vkey 停用清空（丢响应恢复流程靠它定位
--     孤儿席位）；vkey 行被删后本列仍保留原 id 文本。
--   · 一次性消费与校验同事务：UPDATE ... WHERE used_at IS NULL AND revoked_at IS NULL
--     AND expires_at > now()（服务端时钟判过期；条件消费防并发双兑/吊销竞争）。

CREATE TABLE org_join_code (
    id              TEXT        PRIMARY KEY,         -- 不透明 id（`jcode_` + 22×base62），展示/吊销用
    org_id          TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    team_id         TEXT        NOT NULL REFERENCES team(id)         ON DELETE CASCADE,
    project_id      TEXT        NOT NULL REFERENCES project(id)      ON DELETE CASCADE,
    code_hash       TEXT        NOT NULL UNIQUE,     -- hash_key(明文)；绝不外返
    allowed_models  TEXT[]      NOT NULL DEFAULT '{}', -- 空 = 不限模型（同 vkey 语义；签发 UI 须明示）
    label           TEXT        NOT NULL DEFAULT '',
    created_by      TEXT        NOT NULL,            -- 签发者（admin actor）
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ NOT NULL,            -- 有效期 [3600, 7776000] 秒，签发时校验
    used_at         TIMESTAMPTZ,                     -- 条件消费置位（一次性）
    revoked_at      TIMESTAMPTZ,                     -- 吊销置位（不删行：审计/归属保留）
    used_by_vkey_id TEXT
);
CREATE INDEX idx_join_code_org ON org_join_code (org_id);

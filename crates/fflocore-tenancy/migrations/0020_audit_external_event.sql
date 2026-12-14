-- 企业 P1（plan W6 / 契约 D6）：audit_external_event —— 桌面上报的外部审计事件（P1 仅 sandbox-denied 族）。
--
-- 纪律（同 0005/0006 audit_log）：
--   · 身份四列（org/vkey/team/project）为**认证态快照 TEXT，不加 FK、不级联**——org 删除后
--     审计史仍在（append-only + 长于 org 生命周期）；入口要求 org/vkey 非空（不因 audit_log
--     可存全局事件就允许匿名写本表）。
--   · append-only 三闸：行级 UPDATE/DELETE 触发器 + 语句级 TRUNCATE 触发器（连 owner 也挡）。
--   · 链三列（seq/hash/prev）保存客户端原形（`sha256:` 前缀保留），**不验链**——P1 只保存外部
--     锚点供日后比对，不宣称认证事件真实性/连续性。CHECK 守「三列同有同无」（none 全空 /
--     seq-hash@1 三者必填）。
--   · 去重：唯一索引 (org_id, virtual_key_id, family, chain_seq, chain_hash)——PG 唯一索引对
--     NULL 视作互异 ⇒ none 模式（三列全 NULL）不受影响；seq-hash@1 同席位同记录重推走
--     ON CONFLICT DO NOTHING（回 duplicates 计数）。这是重推兜底，不是「一序号一 hash」的验链约束。

CREATE TABLE audit_external_event (
    id                 BIGSERIAL   PRIMARY KEY,
    org_id             TEXT        NOT NULL,
    virtual_key_id     TEXT        NOT NULL,
    team_id            TEXT        NOT NULL,
    project_id         TEXT        NOT NULL,
    family             TEXT        NOT NULL,
    payload_version    TEXT        NOT NULL,
    chain_seq          BIGINT,     -- [1, 2^53-1] 安全整数（应用层校验）
    chain_hash         TEXT,       -- `sha256:` + 64 lowerhex（原形保留）
    chain_prev         TEXT,
    client_position_id TEXT,       -- 有界客户端诊断标签（≤256 char），不充当认证身份
    client_session_id  TEXT,
    payload            JSONB       NOT NULL,   -- canonical camelCase（schemaVersion=1）
    received_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT chain_cols_all_or_none CHECK (
        (chain_seq IS NULL AND chain_hash IS NULL AND chain_prev IS NULL)
        OR (chain_seq IS NOT NULL AND chain_hash IS NOT NULL AND chain_prev IS NOT NULL)
    )
);
CREATE INDEX idx_ext_event_org ON audit_external_event (org_id);
CREATE INDEX idx_ext_event_received ON audit_external_event (received_at);
CREATE UNIQUE INDEX uq_ext_event_chain
    ON audit_external_event (org_id, virtual_key_id, family, chain_seq, chain_hash);

CREATE OR REPLACE FUNCTION audit_external_event_no_mutate() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'audit_external_event is append-only';
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS audit_external_event_immutable ON audit_external_event;
CREATE TRIGGER audit_external_event_immutable
    BEFORE UPDATE OR DELETE ON audit_external_event
    FOR EACH ROW EXECUTE FUNCTION audit_external_event_no_mutate();

DROP TRIGGER IF EXISTS audit_external_event_no_truncate ON audit_external_event;
CREATE TRIGGER audit_external_event_no_truncate
    BEFORE TRUNCATE ON audit_external_event
    FOR EACH STATEMENT EXECUTE FUNCTION audit_external_event_no_mutate();

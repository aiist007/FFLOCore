-- 企业 P1（plan W5 / 契约 D5）：org_profile —— 组织策略文档（每 org 一行，revision 单调递增）。
--
-- 纪律：
--   · document 是**组织策略文档**（schemaVersion + 可选 memory/positions/audit），不含身份/秘密/
--     本机 ref。JSONB 正则化存储 ⇒ 同 revision 的 `document::text` 逐字节相同（可复现序列化）。
--   · revision 单调：无行时 GET 回逻辑默认档案 revision=1（**不入库**）；首个自定义 PUT 落
--     revision=2，此后每次 PUT 事务内 +1。绝不复用旧 revision、不用 0。
--   · 随 org 删除（CASCADE）——它是活配置不是审计史；审计动作另落 audit_log。

CREATE TABLE org_profile (
    org_id     TEXT        PRIMARY KEY REFERENCES organization(id) ON DELETE CASCADE,
    revision   BIGINT      NOT NULL CHECK (revision >= 1),
    document   JSONB       NOT NULL,
    updated_by TEXT        NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

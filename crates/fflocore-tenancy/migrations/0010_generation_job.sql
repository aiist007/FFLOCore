-- ADR 0017 切片 2：生成类**异步** job（视频）状态表。job 行 = 规格真源；上游 ref（Seedance task id）内部映射、绝不外泄。
-- 设计要点：
--   · 状态机 pending → running → succeeded | failed | expired（ADR §3）。同步标的（图像，切片 1b）**不写此表**
--     （靠 inference_id + S3 key + 账本 + 审计对齐即可）；本表专为异步视频的持久 job 态而建。
--   · 客户端只见网关签发的 job_id（PK，不透明随机 gen_…）；upstream_ref 仅供网关惰性回源轮询——上游 ref 过期后
--     job 仍可查（落终态或 expired）。承重正确性见 ADR §3：网关 job 行与上游 ref 解耦。
--   · 计费走既有 inference_usage 账本（**仅成功**，复用 metering sink，同切片 1b）；本表 output_tokens 仅留痕供审计/对账。
--   · org_id 冗余 + ON DELETE CASCADE：删租户连带回收 job 历史；行级隔离单一收口 OrgScope（同 inference_usage）。
--     产物 S3 对象走 {org}/genmedia/ 前缀（artifact_s3_key），GDPR 删除按 {org}/ 前缀清扫一并清（同切片 1b）。
--   · 凭证红线：本迁移不含任何真实 key/凭证。

CREATE TABLE generation_job (
    job_id          TEXT PRIMARY KEY,                     -- 网关签发的不透明随机 id（gen_…）；客户端唯一可见句柄
    org_id          TEXT        NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    team_id         TEXT        NOT NULL,
    project_id      TEXT        NOT NULL,                 -- 四维「应用」口径
    virtual_key_id  TEXT        NOT NULL,
    model           TEXT        NOT NULL,                 -- 基名（归因/计费键）
    upstream_ref    TEXT        NOT NULL,                 -- 上游 task id（内部映射，绝不外泄客户端）
    status          TEXT        NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending','running','succeeded','failed','expired')),
    artifact_s3_key TEXT,                                 -- 仅 succeeded 有值：产物转存后的 S3 key（{org}/genmedia/{job_id}/0）
    output_tokens   BIGINT      NOT NULL DEFAULT 0,       -- 成功时记 completion_tokens（留痕；计费仍在 inference_usage）
    error_detail    TEXT,                                 -- 失败/过期的脱敏摘要（可空，不回显敏感原文）
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at      TIMESTAMPTZ NOT NULL                  -- job 有效窗口（≈ 上游 task 窗口）；超期未达终态 → 惰性回源时落 expired
);
-- 列某 org 的 job（OrgScope `WHERE org_id`）。
CREATE INDEX idx_generation_job_org_created ON generation_job (org_id, created_at);

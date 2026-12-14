-- P2b.1 四维成本归因账本：append-only 推理用量/成本记录。
CREATE TABLE inference_usage (
    inference_id     TEXT PRIMARY KEY,                 -- 幂等键（取 IrResponse.id）
    org_id           TEXT NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
    team_id          TEXT NOT NULL,
    project_id       TEXT NOT NULL,                    -- 四维「应用」口径
    virtual_key_id   TEXT NOT NULL,
    model            TEXT NOT NULL,
    provider         TEXT,                             -- NULL = 未知（D1 fallback）
    input_tokens     BIGINT NOT NULL,
    output_tokens    BIGINT NOT NULL,
    reasoning_tokens BIGINT NOT NULL,
    cached_tokens    BIGINT NOT NULL,
    cost             DOUBLE PRECISION,                 -- NULL = 未配价（D4，不超收）
    currency         TEXT,
    price_provenance TEXT,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX idx_inference_usage_org_created  ON inference_usage (org_id, created_at);
CREATE INDEX idx_inference_usage_org_project  ON inference_usage (org_id, project_id);
CREATE INDEX idx_inference_usage_org_model    ON inference_usage (org_id, model);
CREATE INDEX idx_inference_usage_org_provider ON inference_usage (org_id, provider);

-- RBAC Step 2c→Step 3（ADR 0015 D6 续，0009 注释预留的「按请求者」落地）：break-glass 由
-- 「静态 env content-read 令牌 + active 窗口标志」演进为「每次审批动态颁发一把短命 key」。
--   · Owner 审批一个 pending 请求时，后端当场铸一把 `bgk_` key：存其 sha256 hex（key_hash，供中间件 O(1)
--     命中校验）+ 明文（key_plaintext，仅供**原请求者**窗口期内取回）。
--   · 平台用该 key 作内容读凭证（`Authorization: Bearer bgk_…`）：中间件按 key_hash 命中 + status='approved'
--     + `expires_at > now()` + 绑该路径 org 校验 → 放行读该 org 内容；否则 403。
--   · 窗口过期（reaper）/ 拒绝 / 吊销 → 置 key_plaintext=NULL（清掉静态明文，降泄露面；过期行本就 status≠approved
--     不再通过校验）。
--   · 静态 `PANTHEON_ADMIN_TOKEN_CONTENT_READ` 同步废弃——内容读取只认本动态 key（治「静态主密钥裸看」）。
-- 凭证红线：本迁移**不含任何真实 key**（仅加列 + 索引）。

ALTER TABLE break_glass_request
    ADD COLUMN key_hash      TEXT,   -- 颁发 key 的 sha256 hex（仅 approved 行有值；供 O(1) 命中校验）
    ADD COLUMN key_plaintext TEXT;   -- 颁发 key 明文（仅原请求者窗口期内取回；过期/拒绝/吊销置 NULL）

-- 内容读热路径：按 key_hash 命中 active 窗口（status='approved' 且 expires_at>now()）。
CREATE INDEX idx_break_glass_key_hash ON break_glass_request (key_hash);

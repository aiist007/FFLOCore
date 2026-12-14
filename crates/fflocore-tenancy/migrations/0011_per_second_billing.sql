-- ADR 0017 切片 3b-ii：生成类**按秒**计费维度（视频 Veo `durationSeconds` × 每秒价）。
-- D4「扩 metering 支持非 token 维度」的最小内聚一刀——定价（discovery `Pricing.output_per_second`）+ 账本一起落，
-- 不拆「纯定价原语」单独并（否则视频行会出现「有币种无成本」的尴尬中间态）。两列均 additive、nullable、向后兼容：
--   · 既有 token 行 billed_seconds 留 NULL（走 token cost 口径，行为不变）；
--   · 既有视频行 duration_seconds 留 NULL（历史 job 无时长记录，成功时无从按秒计 → cost 仍 NULL，不臆测）。
--
-- 设计要点：
--   · inference_usage.billed_seconds = 账本量纲。计量/对账据它二选一：有秒走 generation_cost（秒×每秒价）、
--     无秒走 token cost。存量纲（非只存算好的 cost）是承重的：对账端点（/admin/reconcile）须据量纲 × 当前价
--     重算比对账面 cost，只存 cost 会让视频行 token 重算恒 NULL 被误报漂移（reconcile_record 单测钉死）。
--   · generation_job.duration_seconds = 请求时长，submit 时落入、success 计量时读出传给账本（poll 不回实际时长，
--     故时长只能取请求值；客户端未传 → NULL → cost NULL）。job 行是规格真源，时长随它持久，跨 submit→poll 两次
--     独立 HTTP 调用传递（success 时原请求体已不在手）。
--   · 凭证红线：本迁移不含任何真实 key/凭证。

ALTER TABLE inference_usage ADD COLUMN billed_seconds BIGINT;

ALTER TABLE generation_job ADD COLUMN duration_seconds INTEGER;

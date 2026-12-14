-- ADR 0017 / L2b review 唯一 P1 的**彻底解**：视频 job 持久化 **submit 时**的计费/路由 family（seedance|veo）。
-- 背景：L2b 把 family 成员白名单出编译期、运行时可热改。在此之前，poll（惰性回源）据 **poll 时实时**白名单判
--   model 属哪个 family → 决定 routing（video_provider_for）/ 凭证 slot / 计费口径（Veo 按秒 vs Seedance 按 token）。
--   超管在 submit→poll 间跨 family 热改同一模型 → 在途 job 的 family 判定漂移 → 回源用错 provider（job 卡死不终态）
--   或口径错算。job 行 = 规格真源（同 duration_seconds 0011 先例：submit 落、poll 读，跨两次独立 HTTP 调用持久
--   传递），故把 family 一并持久：poll 据持久值（而非实时白名单）路由+计费 → 在途 job 对跨 family 热改免疫。
-- 设计要点：
--   · 仅数据化 family **归属**（哪个模型当时属哪家），**绝不**数据化 family→计费口径映射（Veo 按秒 / Seedance
--     按 token 仍由 ingress 硬编码）—— 与 L2b 同一铁律。billing_family 只回答「这条 job 当时归属哪家」。
--   · additive、nullable、向后兼容：本迁移**前**已存在的在途 job 行 billing_family=NULL → poll 回退实时白名单
--     推导（与本修前现状一字不差，无从追溯其 submit-time family）；本迁移后新 job 恒带值 → 彻底修。
--   · CHECK 锚定合法 family 标识（同 0010 status CHECK 风格）；family 标识硬编码、稳定，非数据化对象。
--   · 凭证红线：本迁移不含任何真实 key/凭证。

ALTER TABLE generation_job ADD COLUMN billing_family TEXT
    CHECK (billing_family IS NULL OR billing_family IN ('seedance','veo'));

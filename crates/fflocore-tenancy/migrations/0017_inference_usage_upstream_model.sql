-- 别名计费可追溯：持久化「该次请求实际路由到的上游真实模型名」。
-- 动机：虚拟别名（claude-sonnet-5 等「影射 Claude」）的账本 model 列恒记入口别名（供统计/展示按别名归口），
-- 但别名→后端映射会随路由策略/供应商切换而变。此前 upstream_model 仅在 sink 查价那一次函数调用里用完即丢、
-- 不落库 → 财务/审计事后无从追溯「这一条历史记录当时到底是哪个真实后端在服务、按谁的价算的」；且对账端点
-- （/admin/reconcile）复算时只能用「当前活配置」的映射，一旦别名后来换绑后端，历史行复算依据即与当初计费漂移。
--
-- 本迁移补齐该缺口（additive、nullable、向后兼容）：
--   · 新列 upstream_model = 落账时刻固化的上游真实模型名（如 claude-sonnet-5 行记 deepseek-v4-flash）。
--     账本 model 列不变（仍记入口别名，展示/统计口径零回归）——本列是**并列的审计维度**，非改归因。
--   · 既有历史行 upstream_model 留 NULL（迁移前无从追溯其落账时映射）→ 对账对这些行回退「当前活配置」映射
--     （与本迁移前行为一字不差）；迁移后新行带真实历史 upstream → 对账优先用行内历史值，复算不再随后续换绑漂移。
--   · 真实模型直连（upstream==alias，非虚拟别名）行 upstream_model 亦为 NULL（无回落语义），行为不变。
--   · 凭证红线：本迁移不含任何真实 key/凭证。

ALTER TABLE inference_usage ADD COLUMN upstream_model TEXT;

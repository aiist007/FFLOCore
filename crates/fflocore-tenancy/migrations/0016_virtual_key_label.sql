-- 给 virtual_key 加一个人类可读的**名称/备注**（如使用人「张三」/用途说明）。
-- 背景：vkey 主键（vk_…）刻意不透明、无业务语义（见 tenant_admin::generate_vkey_id），运营在控制台
--   只看到一串 id，无从分辨「这把 key 是谁/做什么的」。本列补一个可选的展示标签，运营签发/编辑时填写。
-- 设计要点：
--   · 纯**展示元数据**——不参与鉴权、成本归因（仍走 team/project）、计费、路由；改它不动 key_hash/disabled。
--   · additive、NOT NULL DEFAULT ''、向后兼容：既有行自动补空串（= 未命名，UI 回退显示 vk id）。
--   · 凭证红线：本迁移不含任何真实 key/凭证。
ALTER TABLE virtual_key ADD COLUMN label TEXT NOT NULL DEFAULT '';

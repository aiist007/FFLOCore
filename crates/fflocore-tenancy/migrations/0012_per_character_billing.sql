-- ADR 0017 切片 3b：文生音 TTS **按字符**计费维度（小米 MiMo `mimo-v2.5-tts` × 每字符价）。
-- 对偶 0011 的按秒维度（视频 Veo）：D4「扩 metering 支持非 token 维度」再补一刀——TTS 业界按朗读
-- 文本字符数计费，而非 token。定价（discovery `Pricing.output_per_character`）+ 账本量纲一起落，与按秒维度同构。
-- 列 additive、nullable、向后兼容：
--   · 既有 token 行 / 视频按秒行 billed_characters 留 NULL（走原口径，行为不变）；
--   · TTS 行落 billed_characters = 朗读文本字符数（同步 handler 直接捕获，无 job 表——音频近同步、不拆 submit→poll）。
--
-- 设计要点（同 0011 承重逻辑）：
--   · inference_usage.billed_characters = 账本量纲。计量/对账据计费维度三选一：有秒走 generation_cost、
--     有字符走 character_cost（字符×每字符价）、否则 token cost。**存量纲（非只存算好的 cost）是承重的**：
--     朗读文本不入账本行（内容留存另走 retention），不存字符量纲则对账端点（/admin/reconcile）无从据当前价重算、
--     TTS 行永远「无法核对」。reconcile_record 单测钉死按字符重算。
--   · MiMo TTS 当前限时免费 → overrides.toml 未配 output_per_character → 即便 billed_characters 落值，
--     character_cost 仍返 None → cost NULL（D4：不超收、不兜底）。日后收费往 overrides.toml 空 provider 键
--     补 output_per_character 即激活，零代码改（对偶 Seedance #190/#191 / 图像补价）。
--   · 一旦行落 billed_characters，即锁定按字符维度：character_cost 缺价返 None（不回落 token 价误billing），
--     方向安全（同 0011「误记 billed_seconds 会绕过 token 价」的对偶守卫）。
--   · 凭证红线：本迁移不含任何真实 key/凭证。

ALTER TABLE inference_usage ADD COLUMN billed_characters BIGINT;

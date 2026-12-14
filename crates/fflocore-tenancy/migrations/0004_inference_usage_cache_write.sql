-- P2b.1-ext: cache-write 第 5 维计费——给账本加 cache_write_tokens 列。
-- 既有行回填 0（NOT NULL DEFAULT 0）；新写入由 record_usage 提供真实值。
ALTER TABLE inference_usage ADD COLUMN cache_write_tokens BIGINT NOT NULL DEFAULT 0;

-- 0006: 补全 append-only —— 阻断 TRUNCATE（codex 复核 P2）。
--
-- 0005 的 BEFORE UPDATE/DELETE 是**行级**触发器，不覆盖 TRUNCATE（TRUNCATE 是 DDL、不走行触发器），
-- 故表 owner/runtime 角色一条 `TRUNCATE audit_log` 仍能清空审计史、绕过 append-only 保证。
-- 加 BEFORE TRUNCATE **语句级**触发器堵死这条擦除路径；复用 0005 的 `audit_log_no_mutate()`
--（只 RAISE EXCEPTION、不引用行，对语句级触发器同样成立）。独立成 0006：0005 已应用、迁移不可变。

DROP TRIGGER IF EXISTS audit_log_no_truncate ON audit_log;
CREATE TRIGGER audit_log_no_truncate
    BEFORE TRUNCATE ON audit_log
    FOR EACH STATEMENT EXECUTE FUNCTION audit_log_no_mutate();

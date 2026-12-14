-- 0005: audit_log 产线化 —— 去 CASCADE FK(trail 须长于 org 生命周期)、
-- org_id 放宽 nullable(全局 admin 动作 org_id=NULL)、append-only 触发器(连 owner 也挡)。
--
-- 为何用触发器而非 REVOKE：dev 单角色 `pantheon` 即表 owner，owner 绕过 REVOKE 故无效；
-- BEFORE UPDATE/DELETE 触发器不看表权限、连 owner 也挡得住（codex P2③）。这是真生效的 DB 层闸。
-- 为何去 FK：0001 的 audit_log.org_id REFERENCES organization ON DELETE CASCADE，删 org 会连带删审计史、
-- 违背 append-only/合规；去 FK 后 org_id 成纯 nullable TEXT，trail 脱离 org 生命周期（codex P2②）。

ALTER TABLE audit_log DROP CONSTRAINT audit_log_org_id_fkey;
ALTER TABLE audit_log ALTER COLUMN org_id DROP NOT NULL;

CREATE OR REPLACE FUNCTION audit_log_no_mutate() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'audit_log is append-only';
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS audit_log_immutable ON audit_log;
CREATE TRIGGER audit_log_immutable
    BEFORE UPDATE OR DELETE ON audit_log
    FOR EACH ROW EXECUTE FUNCTION audit_log_no_mutate();

CREATE INDEX IF NOT EXISTS idx_audit_at ON audit_log (at);
CREATE INDEX IF NOT EXISTS idx_audit_target ON audit_log (target);

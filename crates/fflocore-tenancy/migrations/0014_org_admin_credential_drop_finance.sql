-- RBAC 平台角色收敛：移除 Finance 角色（看钱职能并入 operator——其本含 read_finance + 设预算；
-- 审计员获 read_finance 充当独立只读财务监督，恢复职责分离 SoD）。配套 admin_auth.rs / admin_cred.rs 改动。
-- 库层收尾（与 `admin_cred::role_from_str` / 签发白名单 / 能力表保持自洽）：
--   · 已有 finance 凭证迁为 auditor——保住「只读看钱」访问意图（auditor 现授 read_finance）；附带获 read_audit
--     属只读监督角色的合理外延。**必须先迁移再收紧 CHECK**，否则 role_from_str 移除 finance 后这些凭证解析为
--     None 而静默失效（codex/claude 复核 P0）。
--   · 收紧 CHECK 去 'finance'，防再插入已无对应角色的死配置（与 0008 放开 owner 的范式对称：DROP + 重 ADD）。
--   · 凭证红线：本迁移不含任何真实 key。
UPDATE org_admin_credential SET role = 'auditor' WHERE role = 'finance';
ALTER TABLE org_admin_credential DROP CONSTRAINT org_admin_credential_role_check;
ALTER TABLE org_admin_credential
    ADD CONSTRAINT org_admin_credential_role_check
    CHECK (role IN ('auditor', 'operator', 'owner'));

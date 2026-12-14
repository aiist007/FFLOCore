-- RBAC Step 2b（ADR 0015 归属轴）：放开租户管理凭证角色集，纳入 `owner`（Tenant-Owner，客户公司本 org 最高权）。
-- 设计要点（ADR 0015 D4 / Step 2b）：
--   · owner = 本 org 最高权：**运维超集**（结构树写 / 留存档位 / 读财务+审计）+ 自助签发/吊销本 org **下级**
--     凭证（operator/finance/auditor）。**routing 仍平台专属**（降本路由偏好恒属我方运维，用户拍板）。
--   · **owner 名额仍由平台超管 bootstrap**——租户 owner 不可签发/吊销 owner（防自我增生 / 水平提权）；
--     此执法在 gateway handler（签发白名单 + 吊销前角色守卫）+ 能力表（`ManageOrgCredentials`），库层仅放开取值。
--   · 仍**无 superadmin**：平台强权（GDPR / BYOK / providers / routing / reload / 跨租户）恒属平台 env token；
--     `admin_cred::role_from_str` 防御纵深仍拒 superadmin/未知值。
--   · 凭证红线：本迁移不含任何真实 key。
ALTER TABLE org_admin_credential DROP CONSTRAINT org_admin_credential_role_check;
ALTER TABLE org_admin_credential
    ADD CONSTRAINT org_admin_credential_role_check
    CHECK (role IN ('auditor', 'finance', 'operator', 'owner'));

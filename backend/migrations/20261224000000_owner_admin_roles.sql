-- 角色体系从 super_admin / user 迁移到 owner / admin / user。
-- 规则：启用 super_admin 中 id 最小者成为 owner，其余 super_admin（含停用）成为 admin；
-- 没有启用 super_admin 时不产生 owner，由启动引导按 BOOTSTRAP_OWNER_* 创建或恢复。

UPDATE users
SET role = 'owner'
WHERE role = 'super_admin'
  AND status = 'active'
  AND id = (
    SELECT chosen.id
    FROM (
      SELECT MIN(id) AS id
      FROM users
      WHERE role = 'super_admin' AND status = 'active'
    ) AS chosen
  );

UPDATE users
SET role = 'admin'
WHERE role = 'super_admin';

-- 生成列仅在角色为 owner 时为 1，其余为 NULL；唯一索引允许多个 NULL，
-- 从而在 MySQL 与 MariaDB 上同时保证最多一个 owner。
ALTER TABLE users
  ADD COLUMN owner_guard TINYINT GENERATED ALWAYS AS (IF(role = 'owner', 1, NULL)) STORED;

ALTER TABLE users
  ADD UNIQUE KEY uq_users_single_owner (owner_guard);
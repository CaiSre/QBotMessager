-- 删除 legacy 投递身份表与列。
--
-- 一次性身份迁移 adapter 已在 cleanup 边界前完成映射与核对；本迁移只执行不可逆清理。
-- 历史迁移文件保持不可变，MySQL 与 MariaDB 均支持以下语法。

ALTER TABLE push_logs
  DROP FOREIGN KEY fk_push_logs_bot_profile_id_bot_profiles;

ALTER TABLE push_logs
  DROP COLUMN bot_profile_id;

ALTER TABLE channels
  DROP FOREIGN KEY fk_channels_bot_profile_id_bot_profiles;

ALTER TABLE channels
  DROP INDEX ix_channels_bot_profile_id;

ALTER TABLE channels
  DROP COLUMN bot_profile_id;

ALTER TABLE delivery_accounts
  DROP FOREIGN KEY fk_delivery_accounts_legacy_bot_profile_id_bot_profiles;

ALTER TABLE delivery_accounts
  DROP INDEX uq_delivery_accounts_legacy_bot;

ALTER TABLE delivery_accounts
  DROP COLUMN legacy_bot_profile_id;

ALTER TABLE recipients
  DROP INDEX uq_recipients_owner_legacy_identity;

ALTER TABLE recipients
  DROP COLUMN legacy_identity_hash;

DROP TABLE IF EXISTS qq_bind_sessions;

DROP TABLE IF EXISTS bot_profiles;

DELETE FROM system_settings WHERE `key` = 'delivery_legacy_backfill_v1';

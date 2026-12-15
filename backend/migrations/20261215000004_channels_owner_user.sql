-- 通道归属从 legacy 机器人提升为显式所有者。
--
-- bot_profile_id 继续保留用于回滚窗口，但新通道只依赖 owner_user_id 与
-- channel_destinations / channel_targets。先在旧列仍可用时从机器人回填，
-- 再收紧为 NOT NULL，避免升级过程中出现匿名通道。

ALTER TABLE channels
  ADD COLUMN owner_user_id BIGINT NULL AFTER id;

UPDATE channels c
JOIN bot_profiles b ON b.id = c.bot_profile_id
SET c.owner_user_id = b.owner_user_id
WHERE c.owner_user_id IS NULL;

ALTER TABLE channels
  MODIFY COLUMN owner_user_id BIGINT NOT NULL,
  ADD KEY ix_channels_owner_user_id (owner_user_id),
  ADD CONSTRAINT fk_channels_owner_user_id_users
    FOREIGN KEY (owner_user_id) REFERENCES users (id);

-- 通道投递模式与微信待补发窗口。
--
-- bot_profile_id 仅作为回滚窗口内的 legacy 关联保留，新的目标解析只读取
-- channel_destinations / channel_targets。删除旧机器人时把该列置空，避免
-- 旧外键阻塞新账号的引用保护逻辑。

ALTER TABLE channels
  DROP FOREIGN KEY fk_channels_bot_profile_id_bot_profiles;

ALTER TABLE channels
  MODIFY COLUMN bot_profile_id BIGINT NULL,
  ADD COLUMN mode VARCHAR(16) NOT NULL DEFAULT 'single' AFTER bot_profile_id,
  ADD COLUMN primary_provider VARCHAR(32) NULL AFTER mode,
  ADD COLUMN wechat_pending_ttl_seconds INT NOT NULL DEFAULT 3600 AFTER primary_provider,
  ADD KEY ix_channels_mode (mode),
  ADD CONSTRAINT chk_channels_mode
    CHECK (mode IN ('single', 'failover', 'parallel')),
  ADD CONSTRAINT chk_channels_primary_provider
    CHECK (primary_provider IS NULL OR primary_provider IN ('qq', 'wechat_ilink')),
  ADD CONSTRAINT chk_channels_wechat_pending_ttl
    CHECK (wechat_pending_ttl_seconds >= 0);

ALTER TABLE channels
  ADD CONSTRAINT fk_channels_bot_profile_id_bot_profiles
    FOREIGN KEY (bot_profile_id) REFERENCES bot_profiles (id) ON DELETE SET NULL;

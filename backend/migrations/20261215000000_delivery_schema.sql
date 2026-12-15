-- 投递账号、接收人、通道目标与 delivery/leg/target 基础表。
--
-- 旧 bot_profiles / qq_bind_sessions / push_logs 在回滚窗口内保留；本迁移只新增
-- 结构，legacy 数据由启动时的幂等回填写入新表。平台用户 ID、微信 token 与
-- 待补发明文必须在应用层使用 Fernet 加密后落库，SQL 迁移不写这些值。

CREATE TABLE IF NOT EXISTS delivery_accounts (
  id BIGINT NOT NULL AUTO_INCREMENT,
  owner_user_id BIGINT NOT NULL,
  name VARCHAR(128) NOT NULL,
  provider VARCHAR(32) NOT NULL,
  enabled BOOLEAN NOT NULL DEFAULT TRUE,
  -- 仅用于 legacy 回填幂等映射；新账号为 NULL。
  legacy_bot_profile_id BIGINT NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_delivery_accounts_owner_name (owner_user_id, name),
  UNIQUE KEY uq_delivery_accounts_legacy_bot (legacy_bot_profile_id),
  KEY ix_delivery_accounts_owner_provider (owner_user_id, provider),
  CONSTRAINT fk_delivery_accounts_owner_user_id_users
    FOREIGN KEY (owner_user_id) REFERENCES users (id),
  CONSTRAINT fk_delivery_accounts_legacy_bot_profile_id_bot_profiles
    FOREIGN KEY (legacy_bot_profile_id) REFERENCES bot_profiles (id) ON DELETE SET NULL,
  CONSTRAINT chk_delivery_accounts_provider
    CHECK (provider IN ('qq', 'wechat_ilink'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS qq_accounts (
  delivery_account_id BIGINT NOT NULL,
  qq_appid VARCHAR(128) NOT NULL,
  -- Fernet 密文；列表接口只返回掩码或存在性标记。
  qq_app_secret TEXT NOT NULL,
  qq_host VARCHAR(255) NOT NULL DEFAULT 'https://api.bot.qq.com',
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (delivery_account_id),
  KEY ix_qq_accounts_appid (qq_appid),
  CONSTRAINT fk_qq_accounts_delivery_account_id_delivery_accounts
    FOREIGN KEY (delivery_account_id) REFERENCES delivery_accounts (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS wechat_ilink_accounts (
  delivery_account_id BIGINT NOT NULL,
  ilink_bot_id VARCHAR(128) NOT NULL,
  -- 扫码者本人与机器人 token 均只在需要时解密。
  ilink_user_id TEXT NULL,
  bot_token TEXT NOT NULL,
  base_url VARCHAR(255) NOT NULL DEFAULT 'https://ilinkai.weixin.qq.com',
  get_updates_buf MEDIUMTEXT NULL,
  poller_state VARCHAR(32) NOT NULL DEFAULT 'inactive',
  login_state VARCHAR(32) NOT NULL DEFAULT 'inactive',
  last_success_poll_at DATETIME NULL,
  last_error_code VARCHAR(64) NULL,
  last_error_message TEXT NULL,
  context_token_ttl_seconds INT NOT NULL DEFAULT 86400,
  context_token_remind_before_seconds INT NOT NULL DEFAULT 14400,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (delivery_account_id),
  UNIQUE KEY uq_wechat_ilink_accounts_bot_id (ilink_bot_id),
  KEY ix_wechat_ilink_accounts_login_poller (login_state, poller_state),
  CONSTRAINT fk_wechat_ilink_accounts_delivery_account_id_delivery_accounts
    FOREIGN KEY (delivery_account_id) REFERENCES delivery_accounts (id) ON DELETE CASCADE,
  CONSTRAINT chk_wechat_ilink_accounts_token_ttl
    CHECK (context_token_ttl_seconds >= 0
      AND context_token_remind_before_seconds >= 0
      AND context_token_remind_before_seconds <= context_token_ttl_seconds)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS recipients (
  id BIGINT NOT NULL AUTO_INCREMENT,
  owner_user_id BIGINT NOT NULL,
  name VARCHAR(128) NOT NULL,
  enabled BOOLEAN NOT NULL DEFAULT TRUE,
  -- legacy 回填时把同一 owner 下相同 openid 映射到同一逻辑接收人。
  legacy_identity_hash VARCHAR(64) NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_recipients_owner_name (owner_user_id, name),
  UNIQUE KEY uq_recipients_owner_legacy_identity (owner_user_id, legacy_identity_hash),
  CONSTRAINT fk_recipients_owner_user_id_users
    FOREIGN KEY (owner_user_id) REFERENCES users (id)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS recipient_bindings (
  id BIGINT NOT NULL AUTO_INCREMENT,
  recipient_id BIGINT NOT NULL,
  delivery_account_id BIGINT NOT NULL,
  provider VARCHAR(32) NOT NULL,
  -- Fernet 密文与 SHA-256 查找哈希；列表接口不返回明文。
  platform_user_id TEXT NOT NULL,
  platform_user_hash VARCHAR(64) NOT NULL,
  context_token TEXT NULL,
  context_token_hash VARCHAR(64) NULL,
  context_token_captured_at DATETIME NULL,
  context_token_stale_at DATETIME NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_recipient_bindings_recipient_account_provider
    (recipient_id, delivery_account_id, provider),
  UNIQUE KEY uq_recipient_bindings_account_provider_user
    (delivery_account_id, provider, platform_user_hash),
  KEY ix_recipient_bindings_account_provider (delivery_account_id, provider),
  KEY ix_recipient_bindings_token_captured (context_token_captured_at),
  CONSTRAINT fk_recipient_bindings_recipient_id_recipients
    FOREIGN KEY (recipient_id) REFERENCES recipients (id) ON DELETE CASCADE,
  CONSTRAINT fk_recipient_bindings_delivery_account_id_delivery_accounts
    FOREIGN KEY (delivery_account_id) REFERENCES delivery_accounts (id) ON DELETE CASCADE,
  CONSTRAINT chk_recipient_bindings_provider
    CHECK (provider IN ('qq', 'wechat_ilink'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS channel_destinations (
  id BIGINT NOT NULL AUTO_INCREMENT,
  channel_id BIGINT NOT NULL,
  provider VARCHAR(32) NOT NULL,
  delivery_account_id BIGINT NOT NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_channel_destinations_channel_provider (channel_id, provider),
  KEY ix_channel_destinations_delivery_account_id (delivery_account_id),
  CONSTRAINT fk_channel_destinations_channel_id_channels
    FOREIGN KEY (channel_id) REFERENCES channels (id) ON DELETE CASCADE,
  CONSTRAINT fk_channel_destinations_delivery_account_id_delivery_accounts
    FOREIGN KEY (delivery_account_id) REFERENCES delivery_accounts (id),
  CONSTRAINT chk_channel_destinations_provider
    CHECK (provider IN ('qq', 'wechat_ilink'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS channel_targets (
  id BIGINT NOT NULL AUTO_INCREMENT,
  channel_id BIGINT NOT NULL,
  provider VARCHAR(16) NOT NULL,
  target_kind VARCHAR(16) NOT NULL,
  recipient_id BIGINT NULL,
  qq_group_openid VARCHAR(128) NULL,
  created_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_channel_targets_channel_provider_recipient
    (channel_id, provider, recipient_id),
  UNIQUE KEY uq_channel_targets_channel_group (channel_id, qq_group_openid),
  KEY ix_channel_targets_recipient_id (recipient_id),
  CONSTRAINT fk_channel_targets_channel_id_channels
    FOREIGN KEY (channel_id) REFERENCES channels (id) ON DELETE CASCADE,
  CONSTRAINT fk_channel_targets_recipient_id_recipients
    FOREIGN KEY (recipient_id) REFERENCES recipients (id),
  CONSTRAINT chk_channel_targets_provider
    CHECK (provider IN ('qq', 'wechat', 'both')),
  CONSTRAINT chk_channel_targets_kind
    CHECK (
      (target_kind = 'recipient' AND recipient_id IS NOT NULL AND qq_group_openid IS NULL)
      OR
      (target_kind = 'qq_group' AND provider = 'qq' AND recipient_id IS NULL
        AND qq_group_openid IS NOT NULL)
    )
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS deliveries (
  id BIGINT NOT NULL AUTO_INCREMENT,
  owner_user_id BIGINT NOT NULL,
  channel_id BIGINT NULL,
  request_id VARCHAR(64) NOT NULL,
  -- 插件返回的平台投递 ID；原文不参与唯一索引，避免超长值截断。
  provider_delivery_id TEXT NULL,
  provider_delivery_hash VARCHAR(64) NULL,
  retry_of_delivery_id BIGINT NULL,
  mode VARCHAR(16) NOT NULL,
  primary_provider VARCHAR(32) NULL,
  hook_type VARCHAR(128) NOT NULL,
  push_source VARCHAR(64) NOT NULL,
  source_msgtype VARCHAR(32) NOT NULL,
  -- 原始消息快照；正文可在保留策略到期后单独清空。
  payload JSON NULL,
  content_text MEDIUMTEXT NULL,
  content_len INT NOT NULL DEFAULT 0,
  status VARCHAR(32) NOT NULL DEFAULT 'pending',
  total_targets INT NOT NULL DEFAULT 0,
  delivered_targets INT NOT NULL DEFAULT 0,
  unconfirmed_targets INT NOT NULL DEFAULT 0,
  failed_targets INT NOT NULL DEFAULT 0,
  pending_targets INT NOT NULL DEFAULT 0,
  cancelled_targets INT NOT NULL DEFAULT 0,
  expired_targets INT NOT NULL DEFAULT 0,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  completed_at DATETIME NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_deliveries_request_id (request_id),
  UNIQUE KEY uq_deliveries_channel_provider_delivery (channel_id, provider_delivery_hash),
  KEY ix_deliveries_owner_created (owner_user_id, created_at),
  KEY ix_deliveries_channel_created (channel_id, created_at),
  KEY ix_deliveries_status_created (status, created_at),
  KEY ix_deliveries_retry_of_delivery_id (retry_of_delivery_id),
  CONSTRAINT fk_deliveries_owner_user_id_users
    FOREIGN KEY (owner_user_id) REFERENCES users (id),
  CONSTRAINT fk_deliveries_channel_id_channels
    FOREIGN KEY (channel_id) REFERENCES channels (id) ON DELETE SET NULL,
  CONSTRAINT fk_deliveries_retry_of_delivery_id_deliveries
    FOREIGN KEY (retry_of_delivery_id) REFERENCES deliveries (id) ON DELETE SET NULL,
  CONSTRAINT chk_deliveries_mode
    CHECK (mode IN ('single', 'failover', 'parallel')),
  CONSTRAINT chk_deliveries_primary_provider
    CHECK (primary_provider IS NULL OR primary_provider IN ('qq', 'wechat_ilink'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS delivery_legs (
  id BIGINT NOT NULL AUTO_INCREMENT,
  delivery_id BIGINT NOT NULL,
  owner_user_id BIGINT NOT NULL,
  provider VARCHAR(32) NOT NULL,
  delivery_account_id BIGINT NULL,
  leg_role VARCHAR(16) NOT NULL,
  status VARCHAR(32) NOT NULL DEFAULT 'pending',
  dispatch_state VARCHAR(16) NOT NULL DEFAULT 'ready',
  dispatch_attempts INT NOT NULL DEFAULT 0,
  attempt_count INT NOT NULL DEFAULT 0,
  target_count INT NOT NULL DEFAULT 0,
  delivered_targets INT NOT NULL DEFAULT 0,
  unconfirmed_targets INT NOT NULL DEFAULT 0,
  failed_targets INT NOT NULL DEFAULT 0,
  pending_targets INT NOT NULL DEFAULT 0,
  error_code VARCHAR(64) NULL,
  error_message TEXT NULL,
  last_dispatched_at DATETIME NULL,
  started_at DATETIME NULL,
  completed_at DATETIME NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_delivery_legs_delivery_provider_role (delivery_id, provider, leg_role),
  KEY ix_delivery_legs_delivery_status (delivery_id, status),
  KEY ix_delivery_legs_dispatch (status, dispatch_state),
  KEY ix_delivery_legs_owner_status (owner_user_id, status),
  KEY ix_delivery_legs_delivery_account_id (delivery_account_id),
  CONSTRAINT fk_delivery_legs_delivery_id_deliveries
    FOREIGN KEY (delivery_id) REFERENCES deliveries (id) ON DELETE CASCADE,
  CONSTRAINT fk_delivery_legs_owner_user_id_users
    FOREIGN KEY (owner_user_id) REFERENCES users (id),
  CONSTRAINT fk_delivery_legs_delivery_account_id_delivery_accounts
    FOREIGN KEY (delivery_account_id) REFERENCES delivery_accounts (id) ON DELETE SET NULL,
  CONSTRAINT chk_delivery_legs_provider
    CHECK (provider IN ('qq', 'wechat_ilink')),
  CONSTRAINT chk_delivery_legs_role
    CHECK (leg_role IN ('primary', 'fallback', 'parallel')),
  CONSTRAINT chk_delivery_legs_dispatch_state
    CHECK (dispatch_state IN ('ready', 'queued', 'failed'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS delivery_leg_targets (
  id BIGINT NOT NULL AUTO_INCREMENT,
  delivery_id BIGINT NOT NULL,
  delivery_leg_id BIGINT NOT NULL,
  recipient_id BIGINT NULL,
  recipient_binding_id BIGINT NULL,
  target_kind VARCHAR(16) NOT NULL,
  -- Fernet 密文及 SHA-256 快照哈希；删除账号/接收人后清空密文。
  platform_target TEXT NULL,
  target_hash VARCHAR(64) NOT NULL,
  target_label VARCHAR(255) NOT NULL DEFAULT '',
  -- binding_missing / binding_changed 不扩展状态枚举，统一记 failed + error_code。
  status VARCHAR(32) NOT NULL DEFAULT 'pending',
  attempts INT NOT NULL DEFAULT 0,
  error_code VARCHAR(64) NULL,
  error_message TEXT NULL,
  duration_ms DOUBLE NOT NULL DEFAULT 0,
  provider_request_id VARCHAR(128) NULL,
  sent_at DATETIME NULL,
  completed_at DATETIME NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_delivery_leg_targets_leg_recipient (delivery_leg_id, recipient_id),
  UNIQUE KEY uq_delivery_leg_targets_leg_target_hash (delivery_leg_id, target_hash),
  KEY ix_delivery_leg_targets_delivery_status (delivery_id, status),
  KEY ix_delivery_leg_targets_recipient (recipient_id),
  CONSTRAINT fk_delivery_leg_targets_delivery_id_deliveries
    FOREIGN KEY (delivery_id) REFERENCES deliveries (id) ON DELETE CASCADE,
  CONSTRAINT fk_delivery_leg_targets_delivery_leg_id_delivery_legs
    FOREIGN KEY (delivery_leg_id) REFERENCES delivery_legs (id) ON DELETE CASCADE,
  CONSTRAINT fk_delivery_leg_targets_recipient_id_recipients
    FOREIGN KEY (recipient_id) REFERENCES recipients (id) ON DELETE SET NULL,
  CONSTRAINT fk_delivery_leg_targets_recipient_binding_id_recipient_bindings
    FOREIGN KEY (recipient_binding_id) REFERENCES recipient_bindings (id) ON DELETE SET NULL,
  CONSTRAINT chk_delivery_leg_targets_kind
    CHECK (target_kind IN ('recipient', 'qq_group'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS delivery_notices (
  id BIGINT NOT NULL AUTO_INCREMENT,
  owner_user_id BIGINT NOT NULL,
  recipient_id BIGINT NULL,
  delivery_id BIGINT NULL,
  channel_id BIGINT NULL,
  recipient_binding_id BIGINT NULL,
  notice_type VARCHAR(32) NOT NULL,
  dedupe_key VARCHAR(255) NOT NULL,
  token_hash VARCHAR(64) NULL,
  status VARCHAR(16) NOT NULL DEFAULT 'pending',
  title VARCHAR(255) NOT NULL DEFAULT '',
  body TEXT NULL,
  error_message TEXT NULL,
  sent_at DATETIME NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_delivery_notices_dedupe_key (dedupe_key),
  KEY ix_delivery_notices_owner_created (owner_user_id, created_at),
  KEY ix_delivery_notices_recipient_type_token
    (recipient_id, notice_type, token_hash),
  KEY ix_delivery_notices_status (status),
  CONSTRAINT fk_delivery_notices_owner_user_id_users
    FOREIGN KEY (owner_user_id) REFERENCES users (id),
  CONSTRAINT fk_delivery_notices_recipient_id_recipients
    FOREIGN KEY (recipient_id) REFERENCES recipients (id) ON DELETE SET NULL,
  CONSTRAINT fk_delivery_notices_delivery_id_deliveries
    FOREIGN KEY (delivery_id) REFERENCES deliveries (id) ON DELETE CASCADE,
  CONSTRAINT fk_delivery_notices_channel_id_channels
    FOREIGN KEY (channel_id) REFERENCES channels (id) ON DELETE SET NULL,
  CONSTRAINT fk_delivery_notices_recipient_binding_id_recipient_bindings
    FOREIGN KEY (recipient_binding_id) REFERENCES recipient_bindings (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS wechat_pending_outbox (
  id BIGINT NOT NULL AUTO_INCREMENT,
  delivery_id BIGINT NOT NULL,
  delivery_leg_id BIGINT NOT NULL,
  delivery_leg_target_id BIGINT NOT NULL,
  channel_id BIGINT NULL,
  recipient_id BIGINT NULL,
  recipient_binding_id BIGINT NULL,
  -- Fernet 密文；恢复补发时才解密。
  content MEDIUMTEXT NOT NULL,
  original_created_at DATETIME NOT NULL,
  expires_at DATETIME NOT NULL,
  status VARCHAR(16) NOT NULL DEFAULT 'pending',
  cancel_reason VARCHAR(64) NULL,
  completed_at DATETIME NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_wechat_pending_outbox_target (delivery_leg_target_id),
  KEY ix_wechat_pending_outbox_status_expires (status, expires_at),
  KEY ix_wechat_pending_outbox_binding_status (recipient_binding_id, status),
  CONSTRAINT fk_wechat_pending_outbox_delivery_id_deliveries
    FOREIGN KEY (delivery_id) REFERENCES deliveries (id) ON DELETE CASCADE,
  CONSTRAINT fk_wechat_pending_outbox_leg_id_delivery_legs
    FOREIGN KEY (delivery_leg_id) REFERENCES delivery_legs (id) ON DELETE CASCADE,
  CONSTRAINT fk_wechat_pending_outbox_target_id_delivery_leg_targets
    FOREIGN KEY (delivery_leg_target_id) REFERENCES delivery_leg_targets (id) ON DELETE CASCADE,
  CONSTRAINT fk_wechat_pending_outbox_channel_id_channels
    FOREIGN KEY (channel_id) REFERENCES channels (id) ON DELETE SET NULL,
  CONSTRAINT fk_wechat_pending_outbox_recipient_id_recipients
    FOREIGN KEY (recipient_id) REFERENCES recipients (id) ON DELETE SET NULL,
  CONSTRAINT fk_wechat_pending_outbox_binding_id_recipient_bindings
    FOREIGN KEY (recipient_binding_id) REFERENCES recipient_bindings (id) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS recipient_bind_sessions (
  id BIGINT NOT NULL AUTO_INCREMENT,
  code_hash VARCHAR(64) NOT NULL,
  created_by BIGINT NOT NULL,
  recipient_id BIGINT NOT NULL,
  delivery_account_id BIGINT NOT NULL,
  provider VARCHAR(32) NOT NULL,
  status VARCHAR(16) NOT NULL DEFAULT 'pending',
  attempts INT NOT NULL DEFAULT 0,
  binding_id BIGINT NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  expires_at DATETIME NOT NULL,
  completed_at DATETIME NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_recipient_bind_sessions_code_hash (code_hash),
  KEY ix_recipient_bind_sessions_account_status
    (delivery_account_id, provider, status, expires_at),
  KEY ix_recipient_bind_sessions_recipient_created (recipient_id, created_at),
  KEY ix_recipient_bind_sessions_expires (expires_at),
  CONSTRAINT fk_recipient_bind_sessions_created_by_users
    FOREIGN KEY (created_by) REFERENCES users (id),
  CONSTRAINT fk_recipient_bind_sessions_recipient_id_recipients
    FOREIGN KEY (recipient_id) REFERENCES recipients (id) ON DELETE CASCADE,
  CONSTRAINT fk_recipient_bind_sessions_account_id_delivery_accounts
    FOREIGN KEY (delivery_account_id) REFERENCES delivery_accounts (id) ON DELETE CASCADE,
  CONSTRAINT fk_recipient_bind_sessions_binding_id_recipient_bindings
    FOREIGN KEY (binding_id) REFERENCES recipient_bindings (id) ON DELETE SET NULL,
  CONSTRAINT chk_recipient_bind_sessions_provider
    CHECK (provider IN ('qq', 'wechat_ilink'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS wechat_login_sessions (
  id BIGINT NOT NULL AUTO_INCREMENT,
  owner_user_id BIGINT NOT NULL,
  delivery_account_id BIGINT NULL,
  qrcode VARCHAR(255) NOT NULL DEFAULT '',
  qrcode_url TEXT NULL,
  status VARCHAR(32) NOT NULL DEFAULT 'pending',
  base_url VARCHAR(255) NULL,
  pending_base_url VARCHAR(255) NULL,
  refresh_count INT NOT NULL DEFAULT 0,
  ilink_bot_id VARCHAR(128) NULL,
  ilink_user_id TEXT NULL,
  bot_token TEXT NULL,
  last_error_code VARCHAR(64) NULL,
  last_error_message TEXT NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  expires_at DATETIME NOT NULL,
  confirmed_at DATETIME NULL,
  PRIMARY KEY (id),
  KEY ix_wechat_login_sessions_owner_status (owner_user_id, status, created_at),
  KEY ix_wechat_login_sessions_account_status (delivery_account_id, status),
  KEY ix_wechat_login_sessions_expires (expires_at),
  CONSTRAINT fk_wechat_login_sessions_owner_user_id_users
    FOREIGN KEY (owner_user_id) REFERENCES users (id),
  CONSTRAINT fk_wechat_login_sessions_delivery_account_id_delivery_accounts
    FOREIGN KEY (delivery_account_id) REFERENCES delivery_accounts (id) ON DELETE SET NULL,
  CONSTRAINT chk_wechat_login_sessions_refresh_count CHECK (refresh_count >= 0)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS system_alerts (
  id BIGINT NOT NULL AUTO_INCREMENT,
  severity VARCHAR(16) NOT NULL,
  alert_type VARCHAR(64) NOT NULL,
  dedupe_key VARCHAR(255) NOT NULL,
  status VARCHAR(16) NOT NULL DEFAULT 'firing',
  title VARCHAR(255) NOT NULL,
  body TEXT NOT NULL,
  detail JSON NULL,
  first_seen_at DATETIME NOT NULL,
  last_seen_at DATETIME NOT NULL,
  resolved_at DATETIME NULL,
  last_notified_at DATETIME NULL,
  created_at DATETIME NOT NULL,
  updated_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_system_alerts_dedupe_key (dedupe_key),
  KEY ix_system_alerts_status_severity (status, severity, last_seen_at),
  KEY ix_system_alerts_type_updated (alert_type, updated_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

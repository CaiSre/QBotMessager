-- 用户 openid 扫码绑定会话。
--
-- 管理台为某个机器人生成一次性绑定码并换取 QQ 官方分享链接；用户扫码添加
-- 机器人后，平台回调 FRIEND_ADD 的 scene_param（或单聊消息中的绑定码）回传
-- 该 code，本表把回调与发起绑定的机器人、用户关联起来。

CREATE TABLE IF NOT EXISTS qq_bind_sessions (
  id BIGINT NOT NULL AUTO_INCREMENT,
  code VARCHAR(32) NOT NULL,
  bot_profile_id BIGINT NOT NULL,
  created_by BIGINT NOT NULL,
  status VARCHAR(16) NOT NULL DEFAULT 'pending',
  bound_openid VARCHAR(128) NULL,
  created_at DATETIME NOT NULL,
  expires_at DATETIME NOT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY uq_qq_bind_sessions_code (code),
  KEY idx_qq_bind_sessions_bot (bot_profile_id, created_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

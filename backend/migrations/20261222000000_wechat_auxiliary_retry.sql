-- 保活、提前提醒、恢复确认与待补发辅助发送的重试调度字段。
-- 失败后可重试的领取记录写入 next_retry_at 并退避，避免每个维护 tick 无限重领。
ALTER TABLE delivery_notices
  ADD COLUMN next_retry_at DATETIME NULL AFTER lease_until,
  ADD KEY ix_delivery_notices_status_next_retry (status, next_retry_at);

ALTER TABLE wechat_pending_outbox
  ADD COLUMN next_retry_at DATETIME NULL AFTER expires_at,
  ADD COLUMN replay_attempts INT NOT NULL DEFAULT 0 AFTER next_retry_at,
  ADD KEY ix_wechat_pending_outbox_status_next_retry (status, next_retry_at);
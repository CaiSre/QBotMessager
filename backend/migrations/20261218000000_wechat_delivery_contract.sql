-- 微信保活、上下文恢复、主备接管和提醒租约所需的持久化字段。

ALTER TABLE recipient_bindings
  ADD COLUMN keepalive_enabled BOOLEAN NOT NULL DEFAULT FALSE
    AFTER context_token_send_count,
  ADD COLUMN context_recovery_pending BOOLEAN NOT NULL DEFAULT FALSE
    AFTER keepalive_enabled,
  ADD KEY ix_recipient_bindings_wechat_keepalive
    (provider, keepalive_enabled, context_token_stale_at, context_token_captured_at);

ALTER TABLE delivery_leg_targets
  ADD COLUMN cancel_reason VARCHAR(64) NULL AFTER error_message;

ALTER TABLE delivery_notices
  ADD COLUMN lease_until DATETIME NULL AFTER status,
  ADD COLUMN attempts INT NOT NULL DEFAULT 0 AFTER lease_until,
  ADD KEY ix_delivery_notices_status_lease (status, lease_until);

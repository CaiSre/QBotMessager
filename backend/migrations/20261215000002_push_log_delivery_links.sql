-- push_logs 继续保持兼容日志角色，新增到 delivery 聚合与投递账号的关联。
-- 所有关联均允许为空：历史日志、去标识化与上下文删除后仍保留统计价值。

ALTER TABLE push_logs
  ADD COLUMN delivery_id BIGINT NULL AFTER channel_id,
  ADD COLUMN delivery_leg_id BIGINT NULL AFTER delivery_id,
  ADD COLUMN delivery_leg_target_id BIGINT NULL AFTER delivery_leg_id,
  ADD COLUMN delivery_account_id BIGINT NULL AFTER bot_profile_id,
  ADD KEY ix_push_logs_delivery_id (delivery_id),
  ADD KEY ix_push_logs_delivery_leg_id (delivery_leg_id),
  ADD KEY ix_push_logs_delivery_leg_target_id (delivery_leg_target_id),
  ADD KEY ix_push_logs_delivery_account_id (delivery_account_id),
  ADD CONSTRAINT fk_push_logs_delivery_id_deliveries
    FOREIGN KEY (delivery_id) REFERENCES deliveries (id) ON DELETE SET NULL,
  ADD CONSTRAINT fk_push_logs_delivery_leg_id_delivery_legs
    FOREIGN KEY (delivery_leg_id) REFERENCES delivery_legs (id) ON DELETE SET NULL,
  ADD CONSTRAINT fk_push_logs_delivery_leg_target_id_delivery_leg_targets
    FOREIGN KEY (delivery_leg_target_id) REFERENCES delivery_leg_targets (id) ON DELETE SET NULL,
  ADD CONSTRAINT fk_push_logs_delivery_account_id_delivery_accounts
    FOREIGN KEY (delivery_account_id) REFERENCES delivery_accounts (id) ON DELETE SET NULL;

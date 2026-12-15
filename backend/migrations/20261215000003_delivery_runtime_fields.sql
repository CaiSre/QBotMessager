-- delivery worker 恢复派发所需的内容格式与逻辑目标关联。
--
-- 队列任务只在首次派发时携带完整渲染结果；worker 重启或首次入队失败后，
-- 维护任务必须能从数据库重建同一条 leg 任务，因此需要区分纯文本与 Markdown，
-- 并保留渠道目标 ID 供并行/主备汇总使用。

ALTER TABLE deliveries
  ADD COLUMN content_msg_type INT NOT NULL DEFAULT 0 AFTER content_text,
  ADD COLUMN content_markdown MEDIUMTEXT NULL AFTER content_msg_type;

ALTER TABLE delivery_leg_targets
  ADD COLUMN channel_target_id BIGINT NULL AFTER delivery_leg_id,
  ADD KEY ix_delivery_leg_targets_delivery_channel_target
    (delivery_id, channel_target_id);

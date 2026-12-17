-- 明确废弃 recipients.keepalive_interval_seconds：保活开关已由
-- recipient_bindings.keepalive_enabled 与绑定级窗口控制。
-- 保留列以避免不可逆删除历史数据，应用层不再读写。

ALTER TABLE recipients
  MODIFY COLUMN keepalive_interval_seconds INT NOT NULL DEFAULT 0
  COMMENT '已废弃：保活开关改由 recipient_bindings.keepalive_enabled 控制';

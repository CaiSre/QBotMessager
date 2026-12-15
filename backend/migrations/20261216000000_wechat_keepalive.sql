-- 接收人可选的微信定时保活提醒间隔；0 表示关闭。

ALTER TABLE recipients
  ADD COLUMN keepalive_interval_seconds INT NOT NULL DEFAULT 0 AFTER enabled;

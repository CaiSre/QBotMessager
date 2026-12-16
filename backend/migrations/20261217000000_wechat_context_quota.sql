-- 微信 context_token 的出站额度与提醒阈值。

ALTER TABLE recipient_bindings
  ADD COLUMN context_token_send_count INT NOT NULL DEFAULT 0
  AFTER context_token_stale_at;

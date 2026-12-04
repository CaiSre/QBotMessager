-- 会话保留清理的条件是 `expires_at < ? OR revoked_at < ?`（services/retention.rs）。
-- expires_at 一侧已有索引，revoked_at 一侧没有，每批删除都要全表扫描。
ALTER TABLE sessions
  ADD KEY ix_sessions_revoked (revoked_at);

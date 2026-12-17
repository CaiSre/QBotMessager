-- delivery 创建时持久化主备备用侧快照。
--
-- 主 leg 执行完成后创建 fallback leg 时只读取本快照，不回读实时通道配置；
-- 账号、通道、接收人与绑定的停用/删除运行期校验仍由 worker 执行。

ALTER TABLE deliveries
  ADD COLUMN fallback_snapshot JSON NULL AFTER primary_provider;

-- 放宽自定义插件相关列宽。
--
-- 自定义插件 ID 形如 custom-<slug>：slug 上限为 64 字符（见
-- backend/src/plugins/custom.rs 的 SLUG_MAX_LEN），加上 7 字符前缀后为 71 字符，
-- 超过 plugins.id / channels.hook_type / push_logs.hook_type 原有的
-- VARCHAR(64) / VARCHAR(32) 列宽。这里统一扩到 VARCHAR(128)，
-- 保证插件 ID 在安装状态、通道与推送日志中完整落库，不被截断或报错。

ALTER TABLE plugins MODIFY id VARCHAR(128) NOT NULL;
ALTER TABLE channels MODIFY hook_type VARCHAR(128) NOT NULL;
ALTER TABLE push_logs MODIFY hook_type VARCHAR(128) NOT NULL;

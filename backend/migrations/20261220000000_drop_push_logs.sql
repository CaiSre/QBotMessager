-- 兼容投影 push_logs 已退役；投递结果统一保存在 delivery_leg_targets。
DROP TABLE IF EXISTS push_logs;

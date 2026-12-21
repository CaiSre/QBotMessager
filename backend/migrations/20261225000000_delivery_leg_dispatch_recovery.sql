-- 补派扫描按状态分支过滤未完成 leg，并按最近派发时间、尝试次数与主键轮转。
-- 复合索引让两个等值/IS NULL 分支直接按排序键取候选，避免全表扫描后再排序。
ALTER TABLE delivery_legs
  ADD KEY ix_delivery_legs_dispatch_recovery
    (dispatch_state, completed_at, last_dispatched_at, dispatch_attempts, id);

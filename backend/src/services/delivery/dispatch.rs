//! 未派发或派发失败的 leg 补派。

use std::collections::HashSet;
use std::fmt;
use std::future::Future;

use crate::services::delivery::domain::DispatchState;
use crate::services::delivery::job::DeliveryLegJob;
use crate::services::queue::leg_dedupe_key;

/// 数据库中待补派的一条 leg。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyLeg {
    /// 队列任务。
    pub job: DeliveryLegJob,
    /// 当前 dispatch 状态。
    pub dispatch_state: DispatchState,
    /// 已尝试派发次数。
    pub dispatch_attempts: u32,
}

/// 单条 leg 的派发结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// 首次写入队列。
    Queued { leg_id: i64 },
    /// 队列已有同一稳定幂等键。
    Duplicate { leg_id: i64 },
    /// 本批次内重复出现，未再次调用队列。
    Coalesced { leg_id: i64 },
    /// 本次派发失败，下轮维护任务应重试。
    Failed { leg_id: i64, error: String },
}

/// 一次补派批次的汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchReport {
    /// 逐 leg 结果。
    pub outcomes: Vec<DispatchOutcome>,
}

impl DispatchReport {
    /// 成功写入或确认已在队列中的数量。
    pub fn dispatched(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| {
                matches!(
                    outcome,
                    DispatchOutcome::Queued { .. }
                        | DispatchOutcome::Duplicate { .. }
                        | DispatchOutcome::Coalesced { .. }
                )
            })
            .count()
    }

    /// 失败数量。
    pub fn failed(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| matches!(outcome, DispatchOutcome::Failed { .. }))
            .count()
    }
}

/// 补派一批 ready/failed leg。
///
/// `enqueue` 返回 `Ok(false)` 表示稳定幂等键已在队列中。数据库扫描与
/// `dispatch_state` 更新由调用方负责；本函数保证同一批次不会重复调用队列，
/// 并让每次调用都使用稳定的 delivery/leg 幂等键。
pub async fn dispatch_ready_legs<F, Fut, E>(
    legs: impl IntoIterator<Item = ReadyLeg>,
    mut enqueue: F,
) -> DispatchReport
where
    F: FnMut(DeliveryLegJob, String) -> Fut,
    Fut: Future<Output = Result<bool, E>>,
    E: fmt::Display,
{
    let mut seen = HashSet::new();
    let mut report = DispatchReport::default();
    for leg in legs {
        if !leg.dispatch_state.needs_dispatch() {
            continue;
        }
        let leg_id = leg.job.leg_id;
        if !seen.insert(leg_id) {
            report.outcomes.push(DispatchOutcome::Coalesced { leg_id });
            continue;
        }
        let key = leg_dedupe_key(leg.job.delivery_id, leg.job.leg_id);
        match enqueue(leg.job, key).await {
            Ok(true) => report.outcomes.push(DispatchOutcome::Queued { leg_id }),
            Ok(false) => report.outcomes.push(DispatchOutcome::Duplicate { leg_id }),
            Err(err) => report.outcomes.push(DispatchOutcome::Failed {
                leg_id,
                error: err.to_string(),
            }),
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::delivery::domain::Provider;
    use crate::services::delivery::job::{DeliveryLegJob, RenderedLegContent};

    fn job(leg_id: i64) -> DeliveryLegJob {
        DeliveryLegJob::new(
            10,
            leg_id,
            Provider::Qq,
            20,
            30,
            vec![40],
            RenderedLegContent {
                msg_type: 0,
                content: "补派".to_string(),
                markdown: None,
            },
            100,
        )
        .expect("任务应有效")
    }

    fn ready(leg_id: i64) -> ReadyLeg {
        ReadyLeg {
            job: job(leg_id),
            dispatch_state: DispatchState::Ready,
            dispatch_attempts: 0,
        }
    }

    #[tokio::test]
    async fn ready_legs_use_stable_delivery_leg_keys() {
        let mut calls = Vec::new();
        let report = dispatch_ready_legs([ready(1), ready(2)], |job, key| {
            calls.push((job.leg_id, key));
            async { Ok::<_, String>(true) }
        })
        .await;

        assert_eq!(report.dispatched(), 2);
        assert_eq!(report.failed(), 0);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, leg_dedupe_key(10, 1));
        assert_eq!(calls[1].1, leg_dedupe_key(10, 2));
        assert_eq!(calls[0].1.len(), 36);
    }

    #[tokio::test]
    async fn duplicate_failed_and_coalesced_results_are_reported() {
        let mut first = ready(1);
        first.dispatch_state = DispatchState::Failed;
        first.dispatch_attempts = 2;
        let mut calls = 0;
        let report = dispatch_ready_legs([first, ready(1), ready(2), ready(3)], |job, _| {
            calls += 1;
            async move {
                match job.leg_id {
                    1 => Ok::<_, String>(false),
                    2 => Err("队列不可用".to_string()),
                    _ => Ok(true),
                }
            }
        })
        .await;

        assert_eq!(calls, 3);
        assert_eq!(
            report.outcomes,
            vec![
                DispatchOutcome::Duplicate { leg_id: 1 },
                DispatchOutcome::Coalesced { leg_id: 1 },
                DispatchOutcome::Failed {
                    leg_id: 2,
                    error: "队列不可用".to_string(),
                },
                DispatchOutcome::Queued { leg_id: 3 },
            ]
        );
        assert_eq!(report.dispatched(), 3);
        assert_eq!(report.failed(), 1);
    }

    #[tokio::test]
    async fn queued_legs_are_not_redispatched() {
        let mut leg = ready(1);
        leg.dispatch_state = DispatchState::Queued;
        let mut calls = 0;
        let report = dispatch_ready_legs([leg], |_, _| {
            calls += 1;
            async { Ok::<_, String>(true) }
        })
        .await;
        assert_eq!(calls, 0);
        assert!(report.outcomes.is_empty());
    }
}

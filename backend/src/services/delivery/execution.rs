//! 通用 leg target 执行器。

use std::future::Future;
use std::time::Instant;

use crate::services::delivery::domain::{Provider, TargetStatus};
use crate::services::delivery::provider::{ProviderFailure, ProviderSendOutcome};
use crate::services::queue::SentGuard;

/// 单个 target 的执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegTargetResult {
    /// 已送达，携带平台请求标识（可能缺失）。
    Delivered {
        /// QQ 响应 `id` 或微信 `message_id`。
        provider_request_id: Option<String>,
    },
    /// provider 返回成功但没有消息 ID。
    DeliveredUnconfirmed,
    /// 失败及错误明细。
    Failed(ProviderFailure),
    /// 上一轮已成功，guard 命中。
    SkippedByGuard,
    /// 微信上下文失效，等待待补发。
    WaitingToken(ProviderFailure),
    /// 绑定缺少上下文，不发起请求。
    ContextMissing(ProviderFailure),
    /// 账号登录失效，后续 target 未执行。
    LoginExpired(ProviderFailure),
    /// 账号登录失效后跳过的剩余 target。
    SkippedAfterLoginExpired,
}

impl LegTargetResult {
    /// 当前应落库的 target 状态；`None` 表示由调用方围绕待补发策略决定。
    pub const fn status(&self) -> Option<TargetStatus> {
        match self {
            Self::Delivered { .. } | Self::SkippedByGuard => Some(TargetStatus::Delivered),
            Self::DeliveredUnconfirmed => Some(TargetStatus::DeliveredUnconfirmed),
            Self::Failed(_) | Self::ContextMissing(_) | Self::LoginExpired(_) => {
                Some(TargetStatus::Failed)
            }
            Self::SkippedAfterLoginExpired => Some(TargetStatus::Cancelled),
            Self::WaitingToken(_) => Some(TargetStatus::Pending),
        }
    }
}

/// 单个 target 的执行记录。
#[derive(Debug, Clone, PartialEq)]
pub struct LegExecutionTarget {
    /// target ID。
    pub target_id: i64,
    /// 执行结果。
    pub result: LegTargetResult,
    /// 耗时（毫秒）。
    pub duration_ms: f64,
}

/// 一次 leg 执行结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LegExecutionReport {
    /// provider 使用的账号。
    pub provider: Option<Provider>,
    /// target 执行结果。
    pub targets: Vec<LegExecutionTarget>,
}

impl LegExecutionReport {
    /// 是否至少一个 target 可重试。
    pub fn any_retryable(&self) -> bool {
        self.targets.iter().any(|target| match &target.result {
            LegTargetResult::Failed(failure) => failure.retryable(),
            _ => false,
        })
    }

    /// 是否遇到账号登录失效。
    pub fn login_expired(&self) -> bool {
        self.targets
            .iter()
            .any(|target| matches!(target.result, LegTargetResult::LoginExpired(_)))
    }

    /// 成功与 guard 命中数量。
    pub fn delivered(&self) -> usize {
        self.targets
            .iter()
            .filter(|target| {
                matches!(
                    target.result,
                    LegTargetResult::Delivered { .. }
                        | LegTargetResult::DeliveredUnconfirmed
                        | LegTargetResult::SkippedByGuard
                )
            })
            .count()
    }
}

/// 串行执行 leg 内未成功的 target。
///
/// guard 读取失败按未发送处理；provider 成功后才写 guard，写失败只影响下一次
/// 重试的去重效果，不改变本次送达结果。上下文查询应在调用本函数前完成，
/// 查询失败由调用方按可重试 leg 失败处理。
pub async fn execute_leg_targets<F, Fut>(
    delivery_id: i64,
    leg_id: i64,
    provider: Provider,
    target_ids: &[i64],
    sent: Option<&SentGuard>,
    mut send: F,
) -> LegExecutionReport
where
    F: FnMut(i64) -> Fut,
    Fut: Future<Output = ProviderSendOutcome>,
{
    let mut report = LegExecutionReport {
        provider: Some(provider),
        targets: Vec::with_capacity(target_ids.len()),
    };
    let mut account_stopped = false;

    for target_id in target_ids {
        let started = Instant::now();
        if account_stopped {
            report.targets.push(LegExecutionTarget {
                target_id: *target_id,
                result: LegTargetResult::SkippedAfterLoginExpired,
                duration_ms: 0.0,
            });
            continue;
        }
        if let Some(sent) = sent {
            match sent.leg_target_done(delivery_id, leg_id, *target_id).await {
                Ok(true) => {
                    report.targets.push(LegExecutionTarget {
                        target_id: *target_id,
                        result: LegTargetResult::SkippedByGuard,
                        duration_ms: started.elapsed().as_secs_f64() * 1000.0,
                    });
                    continue;
                }
                Ok(false) => {}
                Err(err) => tracing::warn!(
                    error = %err,
                    delivery_id,
                    leg_id,
                    target_id = *target_id,
                    "读取 leg target guard 失败，按未发送处理"
                ),
            }
        }

        let outcome = send(*target_id).await;
        let result = match outcome {
            ProviderSendOutcome::Delivered {
                provider_request_id,
            } => LegTargetResult::Delivered {
                provider_request_id,
            },
            ProviderSendOutcome::DeliveredUnconfirmed => LegTargetResult::DeliveredUnconfirmed,
            ProviderSendOutcome::Failed(failure) => match failure.kind {
                crate::services::delivery::provider::ProviderFailureKind::ContextExpired => {
                    LegTargetResult::WaitingToken(failure)
                }
                crate::services::delivery::provider::ProviderFailureKind::LoginExpired => {
                    account_stopped = true;
                    LegTargetResult::LoginExpired(failure)
                }
                crate::services::delivery::provider::ProviderFailureKind::ContextMissing => {
                    LegTargetResult::ContextMissing(failure)
                }
                crate::services::delivery::provider::ProviderFailureKind::Retryable
                | crate::services::delivery::provider::ProviderFailureKind::Terminal => {
                    LegTargetResult::Failed(failure)
                }
            },
        };

        if matches!(
            result,
            LegTargetResult::Delivered { .. } | LegTargetResult::DeliveredUnconfirmed
        ) && let Some(sent) = sent
            && let Err(err) = sent.mark_leg_target(delivery_id, leg_id, *target_id).await
        {
            tracing::warn!(
                error = %err,
                delivery_id,
                leg_id,
                target_id = *target_id,
                "写入 leg target guard 失败"
            );
        }

        report.targets.push(LegExecutionTarget {
            target_id: *target_id,
            result,
            duration_ms: started.elapsed().as_secs_f64() * 1000.0,
        });
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn run(results: Vec<ProviderSendOutcome>) -> (LegExecutionReport, Vec<i64>) {
        let mut calls = Vec::new();
        let mut results = results.into_iter();
        let report = execute_leg_targets(1, 2, Provider::Qq, &[10, 11, 12], None, |target_id| {
            calls.push(target_id);
            let result = results.next().expect("每个 target 都应配置结果");
            async move { result }
        })
        .await;
        (report, calls)
    }

    #[tokio::test]
    async fn reports_each_target_and_retryability_independently() {
        let (report, calls) = run(vec![
            ProviderSendOutcome::Delivered {
                provider_request_id: None,
            },
            ProviderSendOutcome::retryable("network", "暂时失败"),
            ProviderSendOutcome::terminal("invalid", "目标非法"),
        ])
        .await;
        assert_eq!(calls, vec![10, 11, 12]);
        assert_eq!(report.delivered(), 1);
        assert!(report.any_retryable());
        assert_eq!(
            report.targets[1].result.status(),
            Some(TargetStatus::Failed)
        );
        assert_eq!(
            report.targets[2].result.status(),
            Some(TargetStatus::Failed)
        );
    }

    #[tokio::test]
    async fn unconfirmed_is_counted_as_delivered() {
        let (report, _) = run(vec![
            ProviderSendOutcome::DeliveredUnconfirmed,
            ProviderSendOutcome::Delivered {
                provider_request_id: None,
            },
            ProviderSendOutcome::Delivered {
                provider_request_id: None,
            },
        ])
        .await;
        assert_eq!(report.delivered(), 3);
        assert!(!report.any_retryable());
    }

    #[tokio::test]
    async fn login_expired_stops_remaining_targets() {
        let (report, calls) = run(vec![
            ProviderSendOutcome::login_expired("-14", "登录失效"),
            ProviderSendOutcome::Delivered {
                provider_request_id: None,
            },
            ProviderSendOutcome::Delivered {
                provider_request_id: None,
            },
        ])
        .await;
        assert_eq!(calls, vec![10]);
        assert!(report.login_expired());
        assert!(matches!(
            report.targets[1].result,
            LegTargetResult::SkippedAfterLoginExpired
        ));
    }

    #[tokio::test]
    async fn binding_blocks_are_failed_with_error_code() {
        let report = execute_leg_targets(
            1,
            2,
            Provider::Qq,
            &[10, 11],
            None,
            |target_id| async move {
                match target_id {
                    10 => ProviderSendOutcome::binding_missing("接收人缺少账号绑定"),
                    _ => ProviderSendOutcome::binding_changed("接收人绑定已失效"),
                }
            },
        )
        .await;

        for (target, code) in report
            .targets
            .iter()
            .zip(["binding_missing", "binding_changed"])
        {
            assert_eq!(target.result.status(), Some(TargetStatus::Failed));
            let LegTargetResult::Failed(failure) = &target.result else {
                panic!("绑定阻断必须是失败结果");
            };
            assert_eq!(failure.code, code);
        }
    }

    #[tokio::test]
    async fn context_expired_waits_without_retrying() {
        let (report, _) = run(vec![
            ProviderSendOutcome::context_expired("-2", "context 已过期"),
            ProviderSendOutcome::Delivered {
                provider_request_id: None,
            },
            ProviderSendOutcome::Delivered {
                provider_request_id: None,
            },
        ])
        .await;
        assert!(!report.any_retryable());
        assert!(matches!(
            report.targets[0].result,
            LegTargetResult::WaitingToken(_)
        ));
        assert_eq!(
            report.targets[0].result.status(),
            Some(TargetStatus::Pending)
        );
    }
}

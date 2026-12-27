//! 推送任务队列：MySQL 队列（apalis + apalis-mysql）与幂等守卫。
//!
//! Webhook 只做校验与入队后立即确认，实际发送由 worker 按频控节奏完成；
//! 仅 `APP_MODE=all` 且通道为 `single` 时，队列满/不可用才降级为同步发送；
//! 拆分模式（`web`/`worker`）与 `failover` 通道一律返回 503，历史 `parallel`
//! 在规划阶段返回需要迁移的错误。
//!
//! 幂等守卫落在 MySQL 表 `sent_guards`：
//! - 目标级 key = `{delivery_id}:{leg_id}:{target_id}`，用于 worker 至少一次语义下跳过已发送目标；
//! - 投递级 key = `delivery:{sha256(channel_id:delivery_id)}`，用于同步降级时
//!   以 `channel_id + delivery_id` 抢占投递权，防止同一投递并发/重投重复推送；
//! - 用 `INSERT IGNORE` 判首次；读取失败按「未发送」处理；
//! - worker 内定时任务清理过期行。
//!
//! 分片：单分片沿用队列名 `push`；多分片按投递账号稳定身份（QQ 为
//! `qq:{host}:{appid}`，微信为 `wechat_ilink:{ilink_bot_id}`）的 SHA-256
//! 映射到 `push-{shards}-{shard}`，保证同一账号只由一个 worker 消费。

use std::time::Duration;

use apalis::prelude::{TaskBuilder, TaskSink, TaskSinkError};
use apalis_mysql::MySqlStorage;
use chrono::{Duration as ChronoDuration, NaiveDateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::{MySql, MySqlPool, QueryBuilder, Transaction};

use crate::config::AppMode;
use crate::crypto::hex_lower;
use crate::db::queries;
use crate::error::AppError;
use crate::services::delivery::domain::{ChannelMode, Provider};
use crate::services::delivery::job::DeliveryLegJob;
use crate::services::delivery::shard::{AccountShardIdentity, account_shard_of};

/// 默认队列任务类型（apalis 的 `job_type`）；单分片时沿用该名称。
pub const QUEUE_NAME: &str = "push";
/// 默认 worker 名称；单分片时沿用该名称。
pub const WORKER_NAME: &str = "push-worker";
/// 最大 worker 分片数。
pub const MAX_SHARDS: u32 = 64;

/// 入队超过该秒数仍未开始的任务按过期处理并丢弃。
pub const JOB_EXPIRES_SECONDS: u64 = 900;
/// 每轮扫描待清理任务的批次大小。
const JOB_PURGE_BATCH: i64 = 200;
/// 单个任务的执行上限（秒）。
pub const JOB_TIMEOUT_SECONDS: u64 = 180;
/// 额外重试次数（最多尝试 `JOB_RETRIES + 1` 次）。
pub const JOB_RETRIES: usize = 2;
/// 固定重试间隔（秒）。
pub const JOB_RETRY_DELAY_SECONDS: u64 = 5;
/// 幂等守卫 TTL（秒）。
pub const SENT_GUARD_TTL_SECONDS: u64 = 900;
/// 同步降级投递占位 TTL（秒）：仅需覆盖平台重投窗口，短于目标级守卫。
pub const DELIVERY_CLAIM_TTL_SECONDS: u64 = 300;
/// 去重键在 `jobs.idempotency_key` 列中的最大长度（`varchar(36)`）。
pub const DEDUPE_KEY_MAX_LEN: usize = 36;

/// 队列操作错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QueueError {
    /// 总积压达到上限。
    #[error("推送队列积压已达 {0}")]
    Full(usize),
    /// 单个用户的积压达到上限。
    #[error("该用户推送队列积压已达 {0}")]
    OwnerFull(usize),
    /// 队列后端不可用。
    #[error("推送队列不可用：{0}")]
    Backend(String),
    /// 数据库中的分片拓扑已变化，当前进程持有旧配置。
    #[error("推送分片拓扑已变化，拒绝写入旧队列")]
    TopologyChanged,
    /// 队列中还有旧版 `PushJob` 活跃任务。
    #[error("推送队列中仍有 {0} 个旧版 PushJob 活跃任务，请先用旧 worker 排空队列")]
    LegacyJobs(i64),
}

/// 数据库中已激活的推送拓扑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushTopology {
    /// 分片总数。
    pub shards: u32,
    /// 拓扑代数；每次分片数变化递增。
    pub generation: u64,
}

/// 推送分片拓扑激活错误。
#[derive(Debug, thiserror::Error)]
pub enum PushTopologyError {
    /// 数据库操作失败。
    #[error("数据库操作失败：{0}")]
    Database(#[from] sqlx::Error),
    /// 不属于当前拓扑的 worker 租约仍有效。
    #[error(
        "worker「{worker}」的租约仍有效（上次心跳 {heartbeat_age_seconds}s 前），拒绝激活分片拓扑"
    )]
    StaleWorker {
        /// worker 名称。
        worker: String,
        /// 上次心跳距现在的秒数。
        heartbeat_age_seconds: i64,
    },
    /// 不属于当前拓扑的队列仍有未终结任务。
    #[error("推送队列中仍有 {active_jobs} 个不属于当前拓扑的未终结任务，拒绝激活分片拓扑")]
    StaleJobs {
        /// 未终结任务数量。
        active_jobs: i64,
    },
}

/// 入队通知广播的通道容量：worker 一次拾取批量 10，短期突发入队超过容量时
/// 通知会丢弃，由间隔轮询兜底拾取，不丢任务本身。
pub const WAKE_CHANNEL_CAPACITY: usize = 64;

/// 分片队列名。
///
/// `shards == 1` 时保持 [`QUEUE_NAME`]，保证默认部署与升级前后队列名不变；
/// 多分片时为 `push-{shards}-{shard}`。
pub fn queue_name(shards: u32, shard: u32) -> String {
    if shards <= 1 {
        QUEUE_NAME.to_string()
    } else {
        format!("{}-{}-{}", QUEUE_NAME, shards, shard)
    }
}

/// 全部分片队列名，按分片序号升序；单分片时只有 `push`。
pub fn all_queue_names(shards: u32) -> Vec<String> {
    (0..shards.max(1))
        .map(|shard| queue_name(shards, shard))
        .collect()
}

/// 分片 worker 名；`shards == 1` 时保持 [`WORKER_NAME`]。
pub fn worker_name(shards: u32, shard: u32) -> String {
    if shards <= 1 {
        WORKER_NAME.to_string()
    } else {
        format!("{}-{}-{}", WORKER_NAME, shards, shard)
    }
}

/// 全部分片 worker 名，按分片序号升序；单分片时只有 `push-worker`。
pub fn all_worker_names(shards: u32) -> Vec<String> {
    (0..shards.max(1))
        .map(|shard| worker_name(shards, shard))
        .collect()
}

/// 机器人所属分片：对 `bot_host + bot_appid` 做 SHA-256，取前 8 字节大端转
/// `u64` 后对 `shards` 取模。
///
/// 使用 SHA-256 而非 `DefaultHasher`，保证跨进程、跨 Rust 版本映射稳定：
/// Web 进程入队与 worker 消费必须算出同一分片。
pub fn shard_of(bot_host: &str, bot_appid: &str, shards: u32) -> u32 {
    if shards <= 1 {
        return 0;
    }
    let mut hasher = Sha256::new();
    hasher.update(bot_host.as_bytes());
    hasher.update(bot_appid.as_bytes());
    let digest = hasher.finalize();
    let mut head = [0u8; 8];
    head.copy_from_slice(&digest[..8]);
    (u64::from_be_bytes(head) % u64::from(shards)) as u32
}

/// 推送队列。
pub struct PushQueue {
    /// 每个分片一个 apalis 存储；`push_task` 需要 `&mut`，故用互斥锁保护。
    /// 单分片时只有下标 0，队列名为 `push`。
    storages: Vec<tokio::sync::Mutex<MySqlStorage<DeliveryLegJob>>>,
    /// 与 `storages` 一一对应的队列名。
    queue_names: Vec<String>,
    /// 分片总数。
    shards: u32,
    /// 连接时激活的拓扑代数；入队前用于数据库侧 fencing。
    topology_generation: u64,
    pool: MySqlPool,
    /// 入队通知：Webhook 入队成功后立刻唤醒空闲 worker 拾取，
    /// 间隔轮询只作为通知丢失时的兜底。
    wake_tx: tokio::sync::broadcast::Sender<()>,
    /// 入队检查与写入的串行闸门。
    ///
    /// 积压计数跨全部分片队列，多分片下不能只锁目标分片，否则并发入队会
    /// 同时越过上限；这里保留旧实现的 check-then-act 原子性。
    enqueue_gate: tokio::sync::Mutex<()>,
}

impl PushQueue {
    /// 连接队列：建表并构造全部分片的后端。
    pub async fn connect(pool: MySqlPool, shards: u32) -> Result<Self, QueueError> {
        MySqlStorage::<()>::setup(&pool)
            .await
            .map_err(|err| QueueError::Backend(err.to_string()))?;
        ensure_no_legacy_active_jobs(&pool).await?;

        // 队列名固定（单分片为 `push`），保证 Web 进程入队与 worker 消费的是同一个队列。
        let shards = shards.max(1);
        let heartbeat_seconds = apalis_mysql::Config::default().heartbeat_interval.as_secs();
        let topology = activate_push_topology(&pool, shards, heartbeat_seconds)
            .await
            .map_err(|err| QueueError::Backend(err.to_string()))?;
        let queue_names = all_queue_names(shards);
        let storages = queue_names
            .iter()
            .map(|name| {
                let config = apalis_mysql::Config::default().queue(name);
                tokio::sync::Mutex::new(
                    MySqlStorage::<DeliveryLegJob>::new(&pool).with_config(config),
                )
            })
            .collect();
        let (wake_tx, _) = tokio::sync::broadcast::channel(WAKE_CHANNEL_CAPACITY);

        Ok(Self {
            storages,
            queue_names,
            shards,
            topology_generation: topology.generation,
            pool,
            wake_tx,
            enqueue_gate: tokio::sync::Mutex::new(()),
        })
    }

    /// 订阅入队通知；worker 用它驱动拾取。
    pub fn wake_receiver(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.wake_tx.subscribe()
    }

    /// 通知 worker 有新任务；当前没有订阅者或通道满时静默跳过，
    /// 由 worker 的间隔轮询兜底。
    fn notify_worker(&self) {
        let _ = self.wake_tx.send(());
    }

    /// 当前积压（全部分片队列中 `status = 'Pending'` 的任务数）。
    pub async fn pending(&self) -> Result<usize, QueueError> {
        let mut builder = QueryBuilder::<MySql>::new(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE job_type IN (",
        );
        {
            let mut separated = builder.separated(", ");
            for name in &self.queue_names {
                separated.push_bind(name.as_str());
            }
        }
        builder.push(") AND status = 'Pending'");
        let count: i64 = builder
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|err| QueueError::Backend(err.to_string()))?;
        Ok(count.max(0) as usize)
    }

    /// 指定用户当前占用的积压（全部分片队列中 `status = 'Pending'` 的任务数）。
    ///
    /// apalis 的 `job` 列保存序列化后的 [`PushJob`]，这里按 JSON 字段计数，
    /// 不额外改第三方队列表结构。
    pub async fn pending_for_user(&self, owner_user_id: i64) -> Result<usize, QueueError> {
        let mut builder = QueryBuilder::<MySql>::new(
            "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE job_type IN (",
        );
        {
            let mut separated = builder.separated(", ");
            for name in &self.queue_names {
                separated.push_bind(name.as_str());
            }
        }
        builder
            .push(") AND status = 'Pending' AND JSON_EXTRACT(CAST(job AS CHAR CHARACTER SET utf8mb4), '$.owner_user_id') = ")
            .push_bind(owner_user_id);
        let count: i64 = builder
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|err| QueueError::Backend(err.to_string()))?;
        Ok(count.max(0) as usize)
    }

    /// 入队；返回 `false` 表示同一 leg 仍在队列中（重复派发）。
    ///
    /// `max_pending` 与 `max_pending_per_user` 由调用方从当前运行期系统设置
    /// 复制快照后传入，保证修改上限后下一次入队立即生效。
    pub async fn enqueue(
        &self,
        job: DeliveryLegJob,
        job_id: &str,
        max_pending: usize,
        max_pending_per_user: usize,
    ) -> Result<bool, QueueError> {
        // 同一投递账号只由一个分片消费：入队前从 provider 子表读取公开稳定身份。
        let identity =
            account_shard_identity(&self.pool, job.delivery_account_id, job.provider).await?;
        let shard = account_shard_of(&identity, self.shards);

        // 入队的检查（过期清理、积压计数、同键结束行清理）与写入全程在
        // 闸门内串行，check-then-act 之间无并发窗口：积压计数跨全部分片，
        // 必须全局串行。临界区内做数据库查询只延迟本进程的其余入队，
        // 低频路径可接受。停机后重新拉起时，过旧的推送已无意义，先清掉再计数。
        let _gate = self.enqueue_gate.lock().await;

        purge_expired_pending(&self.pool, self.shards)
            .await
            .map_err(|err| QueueError::Backend(err.to_string()))?;

        if self.pending().await? >= max_pending {
            return Err(QueueError::Full(max_pending));
        }
        if self.pending_for_user(job.owner_user_id).await? >= max_pending_per_user {
            return Err(QueueError::OwnerFull(max_pending_per_user));
        }

        // `Done` 行保留到每小时 vacuum：它就是已完成 leg 派发的幂等记录，期间同一
        // leg 的重复派发会撞唯一索引并直接确认。只清掉失败终态，让重新规划后的 leg
        // 再次入队；`Killed` 同样按失败处理，否则该键在 vacuum 前无法重试。
        // 分片队列名不同，唯一索引按 (job_type, idempotency_key) 生效，
        // 因此这里覆盖全部分片，避免旧分片的失败行阻塞重投。
        let mut delete = QueryBuilder::<MySql>::new("DELETE FROM jobs WHERE job_type IN (");
        {
            let mut separated = delete.separated(", ");
            for name in &self.queue_names {
                separated.push_bind(name.as_str());
            }
        }
        delete
            .push(") AND idempotency_key = ")
            .push_bind(job_id)
            .push(" AND status IN ('Failed', 'Killed')");
        delete
            .build()
            .execute(&self.pool)
            .await
            .map_err(|err| QueueError::Backend(err.to_string()))?;

        // 重试由 worker 的 retry 中间件完成（固定 5 秒、共 3 次尝试），
        // 因此这里把数据库层的最大尝试次数固定为 1，避免中间件耗尽后又被重新取出。
        let task = TaskBuilder::new(job)
            .idempotency_key(job_id)
            .max_attempts(1)
            .build();

        // 数据库侧拓扑 fencing：锁定单行拓扑并保持到任务写入完成。新拓扑提交后，
        // 旧 Web 进程在此读取到不同 shards/generation 即拒绝；旧进程先拿锁时，
        // 新拓扑激活会等待，并随后看到刚写入的旧队列活跃任务而拒绝切换。
        let topology_fence = self.lock_topology().await?;
        let mut storage = self.storages[shard as usize].lock().await;
        let push_result = storage.push_task(task).await;
        let _ = topology_fence.rollback().await;
        match push_result {
            Ok(()) => {
                // 入队成功即唤醒 worker 立刻拾取；MySQL 没有 LISTEN/NOTIFY 类的
                // 库级通知，跨 storage 实例只能靠共享通道把唤醒传出去。
                self.notify_worker();
                Ok(true)
            }
            // 并发入队时唯一索引冲突：同一投递已经在队列里。
            Err(err) if is_duplicate_key(&err) => Ok(false),
            Err(err) => Err(QueueError::Backend(err.to_string())),
        }
    }

    /// 锁定数据库拓扑并校验本进程仍持有连接时的拓扑。
    ///
    /// 返回的事务必须保持到队列写入完成；回滚只释放行锁，不回滚由
    /// `MySqlStorage::push_task` 在其他连接提交的任务。
    async fn lock_topology(&self) -> Result<sqlx::Transaction<'_, MySql>, QueueError> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(|err| QueueError::Backend(format!("锁定推送分片拓扑失败：{err}")))?;
        let topology = sqlx::query_as::<_, (Option<u32>, u64)>(
            "SELECT shards, generation FROM push_topology WHERE id = 1 FOR UPDATE",
        )
        .fetch_one(&mut *transaction)
        .await;
        let (shards, generation) = match topology {
            Ok(topology) => topology,
            Err(err) => {
                let _ = transaction.rollback().await;
                return Err(QueueError::Backend(format!("读取推送分片拓扑失败：{err}")));
            }
        };

        if shards != Some(self.shards) || generation != self.topology_generation {
            let _ = transaction.rollback().await;
            return Err(QueueError::TopologyChanged);
        }
        Ok(transaction)
    }
}

/// 读取投递账号的分片身份。
pub async fn account_shard_identity(
    pool: &MySqlPool,
    delivery_account_id: i64,
    provider: Provider,
) -> Result<AccountShardIdentity, QueueError> {
    match provider {
        Provider::Qq => {
            let row: Option<(String, String)> = sqlx::query_as(
                "SELECT qq_host, qq_appid FROM qq_accounts WHERE delivery_account_id = ?",
            )
            .bind(delivery_account_id)
            .fetch_optional(pool)
            .await
            .map_err(|err| QueueError::Backend(err.to_string()))?;
            let (host, app_id) =
                row.ok_or_else(|| QueueError::Backend("QQ 投递账号不存在".to_string()))?;
            Ok(AccountShardIdentity::Qq { host, app_id })
        }
        Provider::WechatIlink => {
            let bot_id: Option<String> = sqlx::query_scalar(
                "SELECT ilink_bot_id FROM wechat_ilink_accounts WHERE delivery_account_id = ?",
            )
            .bind(delivery_account_id)
            .fetch_optional(pool)
            .await
            .map_err(|err| QueueError::Backend(err.to_string()))?;
            let ilink_bot_id =
                bot_id.ok_or_else(|| QueueError::Backend("微信投递账号不存在".to_string()))?;
            Ok(AccountShardIdentity::WechatIlink { ilink_bot_id })
        }
    }
}

/// 启动时拒绝仍在队列中的旧版 `PushJob`。
///
/// 新旧任务共用 `push*` 队列名，但 JSON 结构不兼容；升级窗口必须由旧 worker
/// 排空后才能启动新二进制。终态旧任务不影响消费，后续 vacuum 会清理。
pub async fn ensure_no_legacy_active_jobs(pool: &MySqlPool) -> Result<(), QueueError> {
    let count: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs WHERE job_type LIKE 'push%' \
         AND status IN ('Pending', 'Queued', 'Running') AND ( \
           JSON_EXTRACT(CAST(job AS CHAR CHARACTER SET utf8mb4), '$.delivery_id') IS NULL \
           OR COALESCE(JSON_EXTRACT(CAST(job AS CHAR CHARACTER SET utf8mb4), '$.job_version'), 0) <> 1 \
         )",
    )
    .fetch_one(pool)
    .await
    .map_err(|err| QueueError::Backend(err.to_string()))?;
    if count > 0 {
        Err(QueueError::LegacyJobs(count))
    } else {
        Ok(())
    }
}

/// 清理入队超过 [`JOB_EXPIRES_SECONDS`] 仍处于排队状态的任务（覆盖全部分片队列）。
///
/// 旧实现按 SAQ 任务的 `queued` 时间在执行时判断；MySQL 队列没有该字段，
/// 但 `jobs.run_at` 在入队时写入，等价于排队起始时间。每个任务在单事务内完成
/// 队列行锁定、delivery 锁定、未完成 target 过期、汇总与队列行删除，避免任务被
/// 清理后 leg 永远停留在 queued；无关联或结构不合法的过期行仍直接删除。
pub async fn purge_expired_pending(pool: &MySqlPool, shards: u32) -> Result<u64, sqlx::Error> {
    let cutoff = Utc::now().naive_utc() - ChronoDuration::seconds(JOB_EXPIRES_SECONDS as i64);
    purge_jobs(pool, shards, JobCleanup::Expired(cutoff)).await
}

/// 超时或数据库故障耗尽重试后，任务处理器可能没机会写入业务终态。
pub(crate) async fn purge_failed_jobs(pool: &MySqlPool, shards: u32) -> Result<u64, sqlx::Error> {
    purge_jobs(pool, shards, JobCleanup::Failed).await
}

#[derive(Clone, Copy)]
enum JobCleanup {
    Expired(NaiveDateTime),
    Failed,
    StaleShardFailed,
}

impl JobCleanup {
    /// 初筛与锁定后复核使用完全相同的条件，避免队列状态变化时误删。
    fn push_filter(self, query: &mut QueryBuilder<MySql>, names: &[String]) {
        if matches!(self, Self::StaleShardFailed) {
            query.push("job_type LIKE 'push%' AND job_type NOT IN (");
        } else {
            query.push("job_type IN (");
        }
        let mut separated = query.separated(", ");
        for name in names {
            separated.push_bind(name.as_str());
        }
        match self {
            Self::Expired(cutoff) => {
                query
                    .push(") AND status IN ('Pending', 'Queued') AND run_at < ")
                    .push_bind(cutoff);
            }
            Self::Failed | Self::StaleShardFailed => {
                query.push(
                    ") AND (status = 'Killed' OR (status = 'Failed' AND attempts >= max_attempts))",
                );
            }
        }
    }
}

async fn purge_jobs(
    pool: &MySqlPool,
    shards: u32,
    cleanup: JobCleanup,
) -> Result<u64, sqlx::Error> {
    let names = all_queue_names(shards);
    let mut removed = 0u64;
    let mut after_id: Option<String> = None;

    loop {
        let mut query = QueryBuilder::<MySql>::new("SELECT id FROM jobs WHERE ");
        cleanup.push_filter(&mut query, &names);
        if let Some(after_id) = after_id.as_deref() {
            query.push(" AND id > ").push_bind(after_id);
        }
        query.push(" ORDER BY id LIMIT ").push_bind(JOB_PURGE_BATCH);
        let ids: Vec<String> = query.build_query_scalar().fetch_all(pool).await?;
        if ids.is_empty() {
            break;
        }
        for id in &ids {
            if purge_job(pool, &names, id, cleanup).await? {
                removed += 1;
            }
        }
        after_id = ids.last().cloned();
    }

    Ok(removed)
}

/// 收敛单条队列任务，返回是否实际删除了队列行。
async fn purge_job(
    pool: &MySqlPool,
    queue_names: &[String],
    job_id: &str,
    cleanup: JobCleanup,
) -> Result<bool, sqlx::Error> {
    let now = Utc::now().naive_utc();
    let mut tx = pool.begin().await?;

    let mut lock_query = QueryBuilder::<MySql>::new("SELECT job FROM jobs WHERE id = ");
    lock_query.push_bind(job_id).push(" AND ");
    cleanup.push_filter(&mut lock_query, queue_names);
    lock_query.push(" FOR UPDATE");
    let Some(payload) = lock_query
        .build_query_scalar::<Vec<u8>>()
        .fetch_optional(&mut *tx)
        .await?
    else {
        tx.rollback().await?;
        return Ok(false);
    };

    if let Some(job) = serde_json::from_slice::<DeliveryLegJob>(&payload)
        .ok()
        .filter(|job| job.is_current())
        && let Some(delivery) = queries::deliveries::lock_by_id(&mut *tx, job.delivery_id).await?
        && let Some(leg) = queries::delivery_legs::find_by_id(&mut *tx, job.leg_id).await?
        && leg.delivery_id == job.delivery_id
        && leg.delivery_account_id == Some(job.delivery_account_id)
        && matches!(leg.status.as_str(), "pending" | "running")
        // 主通道正在补发时备用 leg 会主动转回 ready，保留其补派状态和原因。
        && (matches!(cleanup, JobCleanup::Expired(_)) || leg.dispatch_state == "queued")
    {
        match cleanup {
            JobCleanup::Expired(_) => {
                queries::delivery_leg_targets::expire_pending(&mut *tx, leg.id, now).await?;
            }
            JobCleanup::Failed | JobCleanup::StaleShardFailed => {
                queries::delivery_leg_targets::fail_unfinished(
                    &mut tx,
                    leg.id,
                    "retries_exhausted",
                    "投递任务重试次数已耗尽",
                    now,
                )
                .await?;
                // 新建的备用任务保留 ready，由维护补派，避免在持有 jobs 行锁时递归入队。
                crate::services::delivery::runner::create_or_keep_fallback_leg(
                    &mut tx, &delivery, &leg,
                )
                .await?;
            }
        }
        crate::services::delivery::runner::aggregate_delivery_in_tx(&mut tx, &delivery, now)
            .await?;
    }

    // jobs.id 是跨 job_type 的主键；队列行已由 FOR UPDATE 锁定，聚合成功后一次删除。
    let removed = sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(job_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(removed > 0)
}

/// 删除不属于当前分片队列集合的历史终态 `push*` 任务行，返回删除数量。
///
/// 防线独立于启动校验：即使拓扑状态被手工改动，也绝不删除 `Pending`、`Queued`
/// 或 `Running` 任务。启动切换拓扑前由 [`activate_push_topology`] 先拒绝活跃租约
/// 与未终结任务，只有全部排空后才允许进入这里清理终态残留。
pub async fn purge_stale_shard_jobs(pool: &MySqlPool, shards: u32) -> Result<u64, sqlx::Error> {
    // 排空只要求旧队列没有活跃任务，切换前耗尽重试的任务仍需收尾。
    let failed = purge_jobs(pool, shards, JobCleanup::StaleShardFailed).await?;
    let names = all_queue_names(shards);
    let mut query = QueryBuilder::<MySql>::new(
        "DELETE FROM jobs WHERE job_type LIKE 'push%' AND job_type NOT IN (",
    );
    {
        let mut separated = query.separated(", ");
        for name in &names {
            separated.push_bind(name.as_str());
        }
    }
    query.push(") AND status = 'Done'");
    let result = query.build().execute(pool).await?;
    Ok(failed + result.rows_affected())
}

/// 删除指定用户全部投递关联的非运行中队列任务行，返回删除数量。
///
/// `jobs` 表由 `apalis-mysql` 在 [`PushQueue::connect`] 时创建，未启用队列或测试
/// 夹具可能不存在该表，因此先检查当前库是否存在再执行。仅删除 `Pending`、
/// `Queued` 与终态行；`Running` 行保留，删除用户历史后 runner 查不到 leg 或
/// delivery 会直接跳过，等待任务自然结束。
pub async fn delete_jobs_for_user_deliveries(
    tx: &mut Transaction<'_, MySql>,
    owner_user_id: i64,
) -> Result<u64, sqlx::Error> {
    let table_exists: i64 = sqlx::query_scalar(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_name = 'jobs'",
    )
    .fetch_one(&mut **tx)
    .await?;
    if table_exists == 0 {
        return Ok(0);
    }
    let result = sqlx::query(
        "DELETE FROM jobs \
         WHERE job_type LIKE 'push%' \
           AND status IN ('Pending', 'Queued', 'Done', 'Failed', 'Killed') \
           AND JSON_EXTRACT(CAST(job AS CHAR CHARACTER SET utf8mb4), '$.delivery_id') \
               IN (SELECT id FROM deliveries WHERE owner_user_id = ?)",
    )
    .bind(owner_user_id)
    .execute(&mut **tx)
    .await?;
    Ok(result.rows_affected())
}

/// 激活当前推送分片拓扑。
///
/// 单行 `push_topology` 是跨进程互斥点。首次启动时按当前配置初始化；之后配置
/// 变化必须先证明没有活跃 worker 租约和未终结任务，再提交新拓扑。检查与更新
/// 在同一事务内完成，避免新旧 Web/worker 进程并发提交不同分片数。
pub async fn activate_push_topology(
    pool: &MySqlPool,
    shards: u32,
    heartbeat_seconds: u64,
) -> Result<PushTopology, PushTopologyError> {
    let shards = shards.max(1);
    let lease = lease_seconds(heartbeat_seconds);
    let mut tx = pool.begin().await?;

    sqlx::query(
        "INSERT INTO push_topology (id, shards) VALUES (1, NULL) ON DUPLICATE KEY UPDATE id = id",
    )
    .execute(&mut *tx)
    .await?;

    let (stored_shards, generation): (Option<u32>, u64) =
        sqlx::query_as("SELECT shards, generation FROM push_topology WHERE id = 1 FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
    let changed = stored_shards != Some(shards);

    let worker_names = all_worker_names(shards);
    let mut active_worker_query = QueryBuilder::<MySql>::new(
        "SELECT id, TIMESTAMPDIFF(SECOND, last_seen, NOW()) \
         FROM workers WHERE id LIKE 'push-worker%' AND id NOT IN (",
    );
    {
        let mut separated = active_worker_query.separated(", ");
        for name in &worker_names {
            separated.push_bind(name.as_str());
        }
    }
    active_worker_query
        .push(") AND (TIMESTAMPDIFF(SECOND, last_seen, NOW()) < ")
        .push_bind(lease)
        .push(" OR (started_at IS NOT NULL AND TIMESTAMPDIFF(SECOND, started_at, NOW()) < ")
        .push_bind(lease)
        .push(")) ORDER BY id LIMIT 1 FOR UPDATE");
    let active_worker: Option<(String, i64)> = active_worker_query
        .build_query_as()
        .fetch_optional(&mut *tx)
        .await?;
    if let Some((worker, heartbeat_age_seconds)) = active_worker {
        tx.rollback().await?;
        return Err(PushTopologyError::StaleWorker {
            worker,
            heartbeat_age_seconds: heartbeat_age_seconds.max(0),
        });
    }

    let queue_names = all_queue_names(shards);
    let mut active_jobs_query = QueryBuilder::<MySql>::new(
        "SELECT CAST(COUNT(*) AS SIGNED) FROM jobs \
         WHERE job_type LIKE 'push%' AND job_type NOT IN (",
    );
    {
        let mut separated = active_jobs_query.separated(", ");
        for name in &queue_names {
            separated.push_bind(name.as_str());
        }
    }
    active_jobs_query.push(") AND status IN ('Pending', 'Queued', 'Running')");
    let active_jobs: i64 = active_jobs_query
        .build_query_scalar()
        .fetch_one(&mut *tx)
        .await?;
    if active_jobs > 0 {
        tx.rollback().await?;
        return Err(PushTopologyError::StaleJobs { active_jobs });
    }

    let generation = if changed {
        sqlx::query(
            "UPDATE push_topology SET shards = ?, generation = generation + 1 WHERE id = 1",
        )
        .bind(shards)
        .execute(&mut *tx)
        .await?;
        generation + 1
    } else {
        generation
    };
    tx.commit().await?;
    Ok(PushTopology { shards, generation })
}

/// 清理已终结的任务行，返回删除数量。
///
/// 语义对齐 apalis 的 vacuum：`Done`、`Killed`，以及尝试次数已耗尽的 `Failed`
/// 行都不再需要；这里覆盖全部分片队列。`Done` 行同时是已完成 leg 派发的
/// 幂等记录，清理后同一 leg 的重派会重新入队；因此完成态幂等窗口为
/// `VACUUM_INTERVAL_SECONDS`，窗口内 worker 重试由 `sent_guards` 跳过。
pub async fn vacuum_finished(pool: &MySqlPool, shards: u32) -> Result<u64, sqlx::Error> {
    let failed = purge_failed_jobs(pool, shards).await?;
    let names = all_queue_names(shards);
    let mut query = QueryBuilder::<MySql>::new("DELETE FROM jobs WHERE job_type IN (");
    let mut separated = query.separated(", ");
    for name in &names {
        separated.push_bind(name.as_str());
    }
    query.push(") AND status = 'Done'");
    let result = query.build().execute(pool).await?;
    Ok(failed + result.rows_affected())
}

/// worker 租约回收错误。
#[derive(Debug, thiserror::Error)]
pub enum RegistrationRecoveryError {
    /// 数据库操作失败。
    #[error("数据库操作失败：{0}")]
    Database(#[from] sqlx::Error),
    /// 旧 worker 的租约仍然有效：另一实例可能仍在运行，拒绝启动以免抢任务。
    #[error("worker「{0}」的租约仍有效（上次心跳 {1}s 前），判定另一实例仍在运行")]
    LeaseActive(String, i64),
}

/// 租约时长：心跳间隔的 3 倍。
///
/// apalis 的注册去重窗口只有 1 个心跳周期，但崩溃恢复必须更保守：
/// 只有连续错过 3 次心跳才判定旧实例已死，避免新实例抢走仍在运行的任务。
pub fn lease_seconds(heartbeat_seconds: u64) -> i64 {
    heartbeat_seconds.saturating_mul(3).min(i64::MAX as u64) as i64
}

/// 回收崩溃残留的 worker 注册状态（fail-closed 租约回收）。
///
/// apalis 用 `workers` 表做 worker 注册去重。容器被强杀时旧进程来不及清理，
/// 注册行与锁住的任务都会残留。这里按租约回收，检查、回收与回拨在同一事务内
/// 完成，并用 `SELECT ... FOR UPDATE` 锁住该 worker 行，使同一 worker 名的
/// 启动串行化：
/// - `last_seen` 已超过 [`lease_seconds`]（3 个心跳周期）才认定旧实例已死：
///   把属于该 worker 的 `Running`/`Queued` 任务退回 `Pending`，回拨注册行心跳，
///   同时把 `started_at` 写为 `NOW()` 作为本次启动的认领标记；
/// - `started_at` 仍在租约内说明另一个实例刚认领、正在向 apalis 注册：
///   并发启动者会在行锁上等待，先到者提交后它读到新的 `started_at`，
///   返回 [`RegistrationRecoveryError::LeaseActive`] 拒绝启动（fail-closed）；
/// - 租约仍有效时同样返回 [`RegistrationRecoveryError::LeaseActive`]。
///
/// `started_at` 为 NULL 的旧行按「已过期」处理；先到者若在注册前崩溃，
/// `started_at` 超过一个租约后允许新实例接管。行不存在时不做任何回拨，
/// apalis 会按首次注册处理。
///
/// 返回退回队列的任务数。
pub async fn recover_worker_registration(
    pool: &MySqlPool,
    worker_name: &str,
    heartbeat_seconds: u64,
) -> Result<u64, RegistrationRecoveryError> {
    let lease = lease_seconds(heartbeat_seconds);
    let mut tx = pool.begin().await?;

    // 行锁保证同一 worker 名的启动串行化。
    let row: Option<(i64, Option<i64>)> = sqlx::query_as(
        "SELECT TIMESTAMPDIFF(SECOND, last_seen, NOW()), \
                TIMESTAMPDIFF(SECOND, started_at, NOW()) \
         FROM workers WHERE id = ? FOR UPDATE",
    )
    .bind(worker_name)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some((heartbeat_age, started_age)) = row {
        if heartbeat_age < lease {
            tx.rollback().await?;
            return Err(RegistrationRecoveryError::LeaseActive(
                worker_name.to_string(),
                heartbeat_age.max(0),
            ));
        }
        // last_seen 已过期，但 started_at 仍新：另一个实例刚认领、正在向 apalis 注册。
        if started_age.is_some_and(|age| age < lease) {
            tx.rollback().await?;
            return Err(RegistrationRecoveryError::LeaseActive(
                worker_name.to_string(),
                heartbeat_age.max(0),
            ));
        }
    }

    let requeued = sqlx::query(
        "UPDATE jobs SET status = 'Pending', lock_by = NULL, lock_at = NULL, done_at = NULL, \
         attempts = attempts + 1, last_result = ? WHERE lock_by = ? \
         AND status IN ('Running', 'Queued')",
    )
    .bind("已退出的 worker 残留，重新入队")
    .bind(worker_name)
    .execute(&mut *tx)
    .await?
    .rows_affected();

    // 心跳回拨一个窗口再留一秒余量：apalis 的注册 SQL 只在心跳过期时才允许写入。
    // 同时写 started_at 作为启动认领标记，供并发启动者 fail-closed 判定。
    sqlx::query(
        "UPDATE workers \
         SET last_seen = TIMESTAMPADD(SECOND, ?, NOW()), started_at = NOW() \
         WHERE id = ?",
    )
    .bind(-(lease) - 1)
    .bind(worker_name)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(requeued)
}

/// 优雅停止时把租约标记为过期，让下次启动可以立即回收而不必等满一个租约。
///
/// 不能删除 `workers` 行：`jobs.lock_by` 是指向它的外键且 `ON DELETE CASCADE`，
/// 删除会连带删掉所有归属任务。这里回拨 `last_seen` 并清除 `started_at`
/// 启动认领标记，让下次启动可以立即接管。
pub async fn release_worker_registration(
    pool: &MySqlPool,
    worker_name: &str,
    heartbeat_seconds: u64,
) -> Result<u64, sqlx::Error> {
    // TIMESTAMP 列按 UTC 解码（见 apalis 的 utc 迁移），不能用 NaiveDateTime。
    let previous: Option<chrono::DateTime<Utc>> =
        sqlx::query_scalar("SELECT last_seen FROM workers WHERE id = ?")
            .bind(worker_name)
            .fetch_optional(pool)
            .await?;
    let Some(previous) = previous else {
        return Ok(0);
    };

    // 乐观校验：只有 last_seen 仍是刚读到的值才回拨，避免滚动部署时
    // 覆盖新实例刚写入的心跳。清除 started_at 让下个实例立即接管。
    let rollback = lease_seconds(heartbeat_seconds) + 1;
    let result = sqlx::query(
        "UPDATE workers \
         SET last_seen = TIMESTAMPADD(SECOND, ?, NOW()), started_at = NULL \
         WHERE id = ? AND last_seen = ?",
    )
    .bind(-rollback)
    .bind(worker_name)
    .bind(previous)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// 是否为唯一索引冲突（MySQL 1062）。
fn is_duplicate_key(err: &TaskSinkError<apalis_mysql::Error>) -> bool {
    match err {
        TaskSinkError::PushError(apalis_mysql::Error::Database(sqlx::Error::Database(db_err))) => {
            db_err.is_unique_violation()
        }
        _ => false,
    }
}

/// 记录已成功推送的目标（apalis 至少一次语义下的幂等守卫）。
#[derive(Debug, Clone)]
pub struct SentGuard {
    pool: MySqlPool,
    ttl_seconds: u64,
}

impl SentGuard {
    /// 用默认 TTL 创建。
    pub fn new(pool: MySqlPool) -> Self {
        Self {
            pool,
            ttl_seconds: SENT_GUARD_TTL_SECONDS,
        }
    }

    /// 指定 TTL 创建。
    pub fn with_ttl(pool: MySqlPool, ttl_seconds: u64) -> Self {
        Self { pool, ttl_seconds }
    }

    /// 守卫 TTL。
    pub fn ttl_seconds(&self) -> u64 {
        self.ttl_seconds
    }

    /// 该目标是否已经在上一轮发送成功。
    ///
    /// 过期行即使尚未被清理也视为未发送。
    pub async fn done(&self, guard_key: &str) -> Result<bool, AppError> {
        let row: Option<(NaiveDateTime,)> =
            sqlx::query_as("SELECT expires_at FROM sent_guards WHERE guard_key = ?")
                .bind(guard_key)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.is_some_and(|(expires_at,)| guard_valid(expires_at, Utc::now().naive_utc())))
    }

    /// 指定 target 是否已在当前 delivery leg 中发送成功。
    pub async fn leg_target_done(
        &self,
        delivery_id: i64,
        leg_id: i64,
        target_id: i64,
    ) -> Result<bool, AppError> {
        self.done(&leg_target_guard_key(delivery_id, leg_id, target_id))
            .await
    }

    /// 标记该目标已发送成功。
    pub async fn mark(&self, guard_key: &str) -> Result<(), AppError> {
        let now = Utc::now().naive_utc();
        let expires_at = guard_expiry(now, self.ttl_seconds);
        // 重复标记（例如读取标记失败后的重发）会刷新 TTL。
        sqlx::query(
            "INSERT INTO sent_guards (guard_key, expires_at, created_at) VALUES (?, ?, ?) \
             ON DUPLICATE KEY UPDATE expires_at = VALUES(expires_at)",
        )
        .bind(guard_key)
        .bind(expires_at)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 标记 delivery leg target 已发送成功。
    pub async fn mark_leg_target(
        &self,
        delivery_id: i64,
        leg_id: i64,
        target_id: i64,
    ) -> Result<(), AppError> {
        self.mark(&leg_target_guard_key(delivery_id, leg_id, target_id))
            .await
    }

    /// 清理过期行，返回删除数量。
    pub async fn cleanup_expired(&self) -> Result<u64, AppError> {
        let now = Utc::now().naive_utc();
        let result = sqlx::query("DELETE FROM sent_guards WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }

    /// 抢占一条投递的同步发送权。
    ///
    /// 返回 `Some(claim)` 表示本次抢到，可以进入同步发送；`None` 表示同一
    /// `channel_id + delivery_id` 正在处理或已处理过，应直接确认重复投递。
    /// 过期占位视为无人持有，会被接管；数据库冲突由唯一键保证原子性。
    pub async fn claim_delivery(
        &self,
        channel_id: i64,
        delivery_id: &str,
    ) -> Result<Option<DeliveryClaim>, AppError> {
        let key = delivery_guard_key(channel_id, delivery_id);
        // `created_at` 是释放时的所有权凭据，必须与 DATETIME（秒精度）列存下的
        // 值完全一致，否则释放删不掉自己的占位。
        let now = chrono::DateTime::<Utc>::from_timestamp(Utc::now().timestamp(), 0)
            .ok_or_else(|| AppError::internal("当前时间戳超出可表示范围"))?
            .naive_utc();
        let expires_at = guard_expiry(now, DELIVERY_CLAIM_TTL_SECONDS);

        let inserted = sqlx::query(
            "INSERT IGNORE INTO sent_guards (guard_key, expires_at, created_at) VALUES (?, ?, ?)",
        )
        .bind(&key)
        .bind(expires_at)
        .bind(now)
        .execute(&self.pool)
        .await?;
        if inserted.rows_affected() == 1 {
            return Ok(Some(DeliveryClaim {
                key,
                created_at: now,
            }));
        }

        // 已存在占位：仅当它已过期时接管，避免抢占仍在处理中的投递。
        let taken = sqlx::query(
            "UPDATE sent_guards SET expires_at = ?, created_at = ? \
             WHERE guard_key = ? AND expires_at <= ?",
        )
        .bind(expires_at)
        .bind(now)
        .bind(&key)
        .bind(now)
        .execute(&self.pool)
        .await?;
        if taken.rows_affected() == 1 {
            Ok(Some(DeliveryClaim {
                key,
                created_at: now,
            }))
        } else {
            Ok(None)
        }
    }

    /// 释放未完成的投递占位，让提供方重投后可以再次处理。
    ///
    /// 只删除自己持有的行（`created_at` 作为所有权凭据），不会误删其他
    /// 实例接管后的占位。
    pub async fn release_delivery(&self, claim: &DeliveryClaim) -> Result<(), AppError> {
        sqlx::query("DELETE FROM sent_guards WHERE guard_key = ? AND created_at = ?")
            .bind(&claim.key)
            .bind(claim.created_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// 同步降级的一次投递占位；释放时凭 `created_at` 只删除自己持有的行。
#[derive(Debug, Clone)]
pub struct DeliveryClaim {
    key: String,
    created_at: NaiveDateTime,
}

/// 投递级占位键：与目标级 `request_id:target` 守卫共用一张表，用前缀隔离。
///
/// 投递 ID 由平台提供、长度不可控，这里哈希成定长，避免超出 `varchar(255)`。
fn delivery_guard_key(channel_id: i64, delivery_id: &str) -> String {
    let digest = Sha256::digest(format!("{channel_id}:{delivery_id}").as_bytes());
    format!("delivery:{}", hex_lower(&digest))
}

/// 守卫行是否仍在有效期内。
fn guard_valid(expires_at: NaiveDateTime, now: NaiveDateTime) -> bool {
    expires_at > now
}

/// 计算守卫的过期时间。
fn guard_expiry(now: NaiveDateTime, ttl_seconds: u64) -> NaiveDateTime {
    now + ChronoDuration::seconds(ttl_seconds as i64)
}

/// delivery leg 的队列幂等键。
///
/// 由 delivery 与 leg ID 稳定生成，长度压缩到 `jobs.idempotency_key` 的
/// `varchar(36)` 上限；重复派发只会命中同一任务。
pub fn leg_dedupe_key(delivery_id: i64, leg_id: i64) -> String {
    let raw = format!("push:delivery:{delivery_id}:leg:{leg_id}");
    let digest = Sha256::digest(raw.as_bytes());
    hex_lower(&digest)[..DEDUPE_KEY_MAX_LEN].to_string()
}

/// delivery leg target 的发送守卫键。
pub fn leg_target_guard_key(delivery_id: i64, leg_id: i64, target_id: i64) -> String {
    format!("{delivery_id}:{leg_id}:{target_id}")
}

/// 同步回退是否允许：仅 `all` 模式下的 `single` 通道。
pub const fn sync_fallback_allowed(app_mode: AppMode, channel_mode: ChannelMode) -> bool {
    matches!(app_mode, AppMode::All) && matches!(channel_mode, ChannelMode::Single)
}

/// 任务超时。
pub fn job_timeout() -> Duration {
    Duration::from_secs(JOB_TIMEOUT_SECONDS)
}

/// 重试间隔。
pub fn job_retry_delay() -> Duration {
    Duration::from_secs(JOB_RETRY_DELAY_SECONDS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(hours: i64) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            + ChronoDuration::hours(hours)
    }

    #[test]
    fn leg_dedupe_key_is_stable_bounded_and_distinct() {
        let key = leg_dedupe_key(42, 7);
        assert_eq!(key.len(), DEDUPE_KEY_MAX_LEN);
        assert_eq!(key, leg_dedupe_key(42, 7));
        assert_ne!(key, leg_dedupe_key(42, 8));
        assert_ne!(key, leg_dedupe_key(43, 7));
    }

    #[test]
    fn leg_target_guard_key_contains_delivery_leg_and_target() {
        assert_eq!(leg_target_guard_key(42, 7, 99), "42:7:99");
    }

    #[test]
    fn sync_fallback_is_limited_to_all_single() {
        assert!(sync_fallback_allowed(AppMode::All, ChannelMode::Single));
        assert!(!sync_fallback_allowed(AppMode::Web, ChannelMode::Single));
        assert!(!sync_fallback_allowed(AppMode::Worker, ChannelMode::Single));
        assert!(!sync_fallback_allowed(AppMode::All, ChannelMode::Failover));
    }

    #[test]
    fn queue_and_worker_names_follow_shards() {
        // 单分片沿用旧名称，保证默认部署与升级兼容。
        assert_eq!(queue_name(1, 0), "push");
        assert_eq!(all_queue_names(1), vec!["push"]);
        assert_eq!(worker_name(1, 0), "push-worker");
        assert_eq!(all_worker_names(1), vec!["push-worker"]);

        // 多分片按分片序号命名。
        assert_eq!(queue_name(4, 2), "push-4-2");
        assert_eq!(worker_name(4, 2), "push-worker-4-2");
        assert_eq!(all_queue_names(3), vec!["push-3-0", "push-3-1", "push-3-2"]);
        assert_eq!(
            all_worker_names(3),
            vec!["push-worker-3-0", "push-worker-3-1", "push-worker-3-2"]
        );
    }

    #[test]
    fn shard_of_is_stable_and_covers_range() {
        let shards = 8;
        // 同输入稳定。
        assert_eq!(
            shard_of("api.bot.qq.com", "appid-1", shards),
            shard_of("api.bot.qq.com", "appid-1", shards)
        );
        // 不同 AppID 应覆盖全部 0..shards。
        let mut seen = [false; 8];
        for index in 0..1_000 {
            let shard = shard_of("api.bot.qq.com", &format!("appid-{index}"), shards);
            assert!(shard < shards);
            seen[shard as usize] = true;
        }
        assert!(seen.iter().all(|hit| *hit));
        // 单分片恒为 0。
        assert_eq!(shard_of("api.bot.qq.com", "appid", 1), 0);
    }

    #[test]
    fn shard_of_handles_empty_appid() {
        // 空 AppID 不应 panic，且结果落在合法范围。
        let shard = shard_of("api.bot.qq.com", "", 4);
        assert!(shard < 4);
        assert_eq!(shard_of("", "", 1), 0);
    }

    #[test]
    fn sent_guard_hit_and_expiry() {
        let now = at(0);
        let expires_at = guard_expiry(now, SENT_GUARD_TTL_SECONDS);
        // 未到期：命中去重
        assert!(guard_valid(expires_at, now));
        assert!(guard_valid(
            expires_at,
            at(0) + ChronoDuration::seconds(899)
        ));
        // 到期即失效（不含过期时刻本身）
        assert!(!guard_valid(expires_at, expires_at));
        assert!(!guard_valid(
            expires_at,
            expires_at + ChronoDuration::seconds(1)
        ));
        // TTL 为 0 时立即过期
        assert!(!guard_valid(guard_expiry(now, 0), now));
    }
}

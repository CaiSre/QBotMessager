# Tasks

## 1. Schema and configuration foundation

- [x] 1.1 新增数据库迁移与模型字段：微信绑定级 `keepalive_enabled`（默认 false）和 `context_recovery_pending`、delivery target 的 `cancel_reason`，以及 `delivery_notices` 所需的租约/重试字段；更新 `backend/src/db/models.rs`、查询映射和迁移断言，并用数据库集成测试验证默认值与读写往返。
- [x] 1.2 为微信绑定增加保活开关的读取与更新接口，默认关闭，仅绑定所有者可修改；在 `backend/tests/admin_it.rs` 覆盖默认值、开启、关闭、越权修改和持久化结果。
- [x] 1.3 把 token 级提醒去重键改为 `recipient_binding_id + notice_type + token_hash`，实现带租约的原子领取、成功提交、可重试释放和过期租约回收；在 `backend/tests/wechat_it.rs` 覆盖并发领取只有一次成功和失败重试可重新领取。

## 2. Remove parallel delivery mode

- [x] 2.1 通道校验、创建和更新只接受 `single`/`failover`；拒绝新 `parallel` 配置，保留历史行读取，并在 dispatch 前阻止旧 `parallel` 通道创建新 leg，返回明确迁移错误；在 `admin_it` 与 `delivery_it` 覆盖拒绝新建、拒绝执行和历史查询。
- [x] 2.2 更新 delivery 规划、leg 创建、汇总及测试以移除 `parallel` 执行路径，保留历史 `parallel` 记录的时间线读取；在 `delivery_it` 覆盖只有 `single`/`failover` 会生成新 leg。
- [x] 2.3 更新 webhook 队列降级与 QQ 目标模式约束：`SyncFallback` 仍只用于 `single`，`failover` 队列不可用返回 503，QQ 群只允许 `single`；在 `webhook_it` 与 `delivery_it` 验证这些拒绝和不降级行为。

## 3. Context state, pending replay and failover convergence

- [x] 3.1 在发送前上下文缺失时把微信 target 落为 `context_missing` 终态失败，不写 `wechat_pending_outbox`、不追加过期提醒，同时仍允许 `failover` 创建 QQ 备用 leg；在 `delivery_it` 覆盖无备用时失败和有备用时由 QQ 送达两种结果。
- [x] 3.2 将 `context_expired` 生产路径接入 `wechat_pending_outbox`：仅在 QQ 备用未送达时暂存，窗口到期只标记微信 target/outbox 为 `expired`，用户回复后按原始顺序补发并加时间前缀；在 `wechat_it` 与 `delivery_it` 覆盖暂存、到期、补发和 `-2` 不重试。
- [x] 3.3 在 QQ 备用变为 `delivered`/`delivered_unconfirmed` 时，以条件更新把对应 `pending + -2` 微信 target 收敛为 `cancelled`，保留原始 `-2` 错误并写入 `cancel_reason=superseded_by_provider`，同时取消活跃待补发并重新汇总 leg；在 `delivery_it` 覆盖幂等收敛、主 leg 终态和 delivery 保持 `delivered`。
- [x] 3.4 调整 delivery 详情查询，只在 target 为 `pending` 且 outbox 为 `pending`/`replaying` 时返回 `pending_expires_at`；在 `delivery_it` 覆盖活跃、取消、过期和已送达四种状态。

## 4. Unified reminders, keepalive and recovery

- [x] 4.1 建立统一的 `pre_expiry` 判定：同一绑定和 token 版本的时间窗口与额度阈值共享一个资格，先到者触发，同条消息同时命中时只生成一条合并提醒；移除额度路径的独立追加和独立的 QQ 临近失效提醒代码，改由 `wechat_it` 覆盖四种触发与去重组合。
- [x] 4.2 在真实微信消息发送前领取或复用 `pre_expiry` 资格，按该资格把提醒附在正文末尾；成功发送计入 token 额度，确定未送达时释放资格以便重试；在 `delivery_it`/`wechat_it` 覆盖第 9 条、时间窗口、同时命中、发送失败重试和 `-2` 后不再走微信提醒。
- [x] 4.3 在 worker 中实现保活调度：只扫描开启开关、token 仍在窗口内且没有真实消息领取资格的绑定，使用稳定客户端标识发送一次独立微信提醒，成功后递增额度并消耗同一资格；在 `wechat_it` 覆盖默认关闭、开启发送、关闭停止、额度先触发、发送失败重试和 token 刷新重置。
- [x] 4.4 使真实消息 worker 与保活调度竞争同一个原子资格，任一先领取后另一方不再发送或追加提醒；增加并发测试验证不会产生两条提前提醒，且保活消息成为阈值消息时不会再生成第二种提醒。
- [x] 4.5 实现恢复状态机：仅在绑定曾进入 `context_expired` 后由新入站 token 触发恢复流程；健康刷新、新绑定和 `context_missing` 不确认；有待补发时只补发不加独立确认；无待补发时发送一次确认并计入额度；在 `wechat_it` 覆盖上述分支。
- [x] 4.6 实现恢复确认和保活的可重试失败语义：网络错误不永久消耗 token 资格，`ret=-2` 转为新的过期状态并停止旧确认循环；在 `wechat_it` 覆盖失败后重试成功、超时恢复和 `-2` 不循环。

## 5. QQ failover reminder formatting

- [x] 5.1 在 QQ 发送路径按 target 从不可变原始正文构造独立 payload，只为被 `context_expired` 主备规则命中的 target 追加提醒；同一 leg 混合接收人时不得影响未命中的 target，并用 `delivery_it` 验证。
- [x] 5.2 按 `msg_type` 分别格式化：Markdown 追加 `\n\n> **...**` 且 `content` 为空串，纯文本追加 `\n\n*...`；保持消息类型不变，并用单元测试覆盖空正文、两种格式和精确文案。
- [x] 5.3 追加提醒前按 2000/4000 字符预算截断原正文并保留完整提醒，重试从原始正文重建 payload；在单元测试和 `delivery_it` 验证不超限、重试只出现一次，且不写 `delivery_notices`。

## 6. Frontend behavior

- [x] 6.1 更新通道配置界面，只提供 `single`/`failover`，旧 `parallel` 通道显示迁移提示并禁用新投递；在 `web/` 运行 `bun run typecheck` 并人工核对新建、编辑和旧通道展示。
- [x] 6.2 在微信绑定界面增加默认关闭的保活开关，显示保存成功或失败并恢复失败后的原状态；运行 `bun run typecheck` 并核对开关交互。
- [x] 6.3 更新投递详情时间线：主备接管显示“已转投”，同时显示 `superseded_by_provider` 取消原因和原始 `-2` 错误；仅活跃 pending 显示“待补发至”，历史并行记录使用独立历史标识；运行 `bun run typecheck` 并核对主备、混合和历史样例。

## 7. Integration verification

- [x] 7.1 在 `backend/` 运行 `cargo fmt --all --check` 和 `cargo clippy --all-targets --all-features -- -D warnings`，确认全部通过。
- [x] 7.2 运行 `cargo test --lib --all-features`，并按项目连接 MySQL 的既有方式运行 `delivery_it`、`wechat_it`、`admin_it`、`webhook_it`，确认提醒、模式移除、待补发、接管和迁移测试全部通过。
- [x] 7.3 在 `web/` 运行 `bun run typecheck`，并在项目支持构建时运行 `bun run build`，确认静态导出成功且页面类型检查通过。

# Design

## Context

P0 变更已覆盖核心流程阻断项。P1 面向的是审计中“部分实现/行为漂移/边界缺口”：多数可以通过对齐现有规格修复；少数是主规格本身过时或内部冲突，需要先裁决，不能由实现单方面决定。本设计明确哪些项直接对齐既有规格，哪些项是决策门槛，以及实现与验证策略。

约束：

- 不修改历史迁移文件；涉及 schema 的变更新增迁移，兼容 MySQL 与 MariaDB。
- 不新增外部依赖，不改变单进程设计目标。
- 规格与代码只能有一个权威来源：歧义项先记录决策，再同步实现或 delta 规格，避免测试继续锁定漂移。

## Goals / Non-Goals

**Goals:**

- 让 P1 范围内所有可明确判定的 drift 与既有规格对齐，并补上对应测试。
- 落盘两处明确规格同步（`runtime-settings` 微信设置、`service-runtime` legacy 迁移语义）。
- 把所有需要产品裁决的口径集中记录，决策后在 apply 阶段按结论执行（必要时补充 delta）。

**Non-Goals:**

- 不处理 P0 核心阻断项（已在 `fix-audit-p0` 跟踪）。
- 不做 P2 纯死代码清理与完整测试矩阵补齐（已在 `fix-audit-p2` 跟踪；本变更只包含修复所必需的回归测试）。
- 不修改未受影响的 capability 或历史归档文档。

## Decisions

### 1. 规格同步先于实现

`runtime-settings` 主规格虽然声称维护 34 项设置，但正文只列 31 项，遗漏的 3 项微信设置已经在代码/README 中存在；本变更用 ADDED Requirement 补齐它们，并写入 `reminder_at < send_limit` 校验。`service-runtime` 的 Legacy 身份迁移 Requirement 仍写着“标记后的旧表写入中止启动”，与归档 `retire-legacy-delivery-identity` 的 design（检测 schema、不信任 marker）、当前 `backfill.rs` 与 `bootstrap_it` 测试相反；按归档决策修正主规格，并保留“检测 schema 重映射/清理标记”的语义。这两项是明确的无歧义同步，不依赖额外产品裁决。

### 2. 决策门槛集中记录

以下议题需要产品/架构裁决，P1 任务中标记为阻塞项，不在本次提案中替用户决定：

- OAuth 回调对外状态码：保留统一 302 固定失败页，还是让 400/502/409/403 可观测（当前规格 Req 4/5/6 与 Req 7 互斥）。
- 队列幂等键：坚持规格 `SHA-256("push:...")[:36]`（需处理一个 delivery 多 leg 的撞键）还是改为 `leg_dedupe_key(delivery_id, leg_id)`（需修订 push-queue/webhook-ingestion 规格）。
- 保活与真实消息竞争：是否接受“先领取者消费、最多一次”，还是要求真实消息优先。
- 验证码冷却与邮件失败重试：邮件失败立即重试是否作为规格例外；冷却查询是否包含已消费记录。
- 新会话初始 `verified_at=now` 与 HTTPS 下临时 Cookie `__Host-` 前缀是否写入规格。
- Webhook 自定义插件能力模型与响应文案：`body_targets` 是否保留、路径凭据归属、Ignored/重复投递是否所有插件统一带原因文案。
- 通道名称字段是否存在、微信目标格式是否按通用 128 ASCII 收紧、`WORKER_HEALTH_BIND` 是否强制回环、部分目标失效是否 502。

### 3. 投递与队列边界

- 执行前任务过期状态以既有规格/语义为准：先确认 `failed` vs `expired` 的统计与 `attempts` 语义，再改 `runner.rs`/`job.rs`/queries 与测试；旧版本 job 不得静默 `Ok(())` 遗留 pending target。
- 失败接收人没有备用绑定时，主备规划不应生成无目标的 `not_needed` leg；如保留该行仅用于展示，需同步规格与测试。
- `prepare_sender` 的数据库查询错误返回可重试的 `RunError::Database`，只有解密失败/账号缺失/登录失效等配置终态才阻断 target。
- `provider_request_id` 由 QQ/微信响应或消息 ID 写入 `delivery_leg_targets`，结果落库失败不把 provider 已成功的事实改写为失败（按规格只记录错误或明确重试策略）。
- 统计接口补齐 fallback 成功数与 leg/target 成功率字段，并处理顶层旧 target 口径的兼容字段。
- QQ Host 规范结果必须写回设置与账号，并统一用于 `account_key` 与分片身份；同时拒绝空 `?`/`#`。分享链接请求是否受账号 limiter 约束按规格“每次实际请求”实现并补测试。

### 4. 数据保留与去标识化

- `clear_delivery_payloads` 同时清空 `content_markdown` 并纳入 WHERE，保证 Markdown 正文与纯文本/ payload 同周期清理。
- stale token 清理判据改为按“上次捕获/刷新时间超过窗口”计算（避免 `stale_at` 被账号重登刷新后重新计时），前端文案与规格统一。
- 解绑单平台与删除接收人/账号的去标识化边界对齐：明确是否清空 `target_hash`/历史正文/pending content/notice 字段；未明确的部分先记录，实施时按规格优先。
- retention 批次循环加入 `yield_now`，日志输出完整报告或总计；清理未使用 helper。

### 5. Webhook / 插件 / 适配器契约

- 对每个插件统一“能力声明 → 路由/鉴权/响应”契约：`meta.token_in_path`、`accepts_path_token()`、`body_targets()` 不再各自为政；空 `message_rules` 分支必须设置 `source_msgtype="custom"`；错误码与响应文案按裁决后的规格统一，并同步修改锁定旧行为的测试。
- 空白凭据在提取时 trim；目标格式校验按平台规则在保存/解析阶段前移；适配器细节（企业微信媒体 content、GitHub release notes 截断）按规格文字修正或明确规格口径。
- 旧 `ingest.rs` 若不再被生产调用，退休或迁移测试，避免测试验证非生产路径造成“已覆盖”的假象。

### 6. 运行期设置、认证与前端

- `wechat_ilink_channel_version` 必须真实驱动所有生产 `WechatClient`（`getupdates`/`sendmessage` 等请求的 `base_info.channel_version`），否则删除设置与 UI 描述；不能保留“修改后立即生效”的假承诺。
- 设置 PATCH 的 `runtime.validate` 纳入 `SETTINGS_PATCH_GATE` 临界区，非对象/反序列化统一 400；加载路径也执行 QQ 白名单校验，非法布尔告警忽略而非静默 false。
- 管理端请求体上限统一 128 KiB；删除被引用接收人返回引用通道列表；QQ 回调先确认 AppID 再按 op 处理。
- 认证口径：分页统一走 `normalize_pagination`（移除 API 层 422 预检）；修改邮箱同值不允许早退；`password-code` 走来源 IP 限速；OAuth/Passkey/重置密码错误码按规格或裁决对齐；邀请码按 `created_at DESC`；停用账号边界与前端 step-up/OAuth 提示/缓存清理/待补发展示修复。
- 服务运行时：健康 detail 中文化；严格回环健康绑定或修订规格；bootstrap 禁用超管边界；发布 tag 版本一致性校验。

## Risks / Trade-offs

- 决策项若长期不裁决，P1 中相关任务保持阻塞；其他不依赖决策的任务可先并行实施。
- 修改规格文本会要求同步更新测试与归档，避免只改代码不改规格造成新一轮漂移。
- 前端/CI 改动需要真实浏览器或 workflow 环境验证；本地静态检查不足以完全替代，需记录未验证范围。
- 新增迁移与 `provider_request_id`/统计字段变更可能影响旧数据读路径；通过新增列默认值与向后兼容查询降低风险。

## Migration Plan

- 先落地两处规格 delta 与不依赖决策的 P1 修复；决策项确认后按结论实施并补充相应 delta/测试。
- 涉及数据库的变更追加新迁移，不回改历史迁移；发布前做好备份，回滚采用应用版本回退策略，不依赖降级 DDL。

## Resolved Decisions（原 Open Questions）

以下口径已在 apply 阶段与用户确认，并已写入对应 capability delta 与实现：

1. **OAuth 回调状态码**：暴露细粒度状态码（400/502/409/403/401 可观测），修改 `oauth_callback`、前端失败页与测试；不保留统一 302 固定失败页，`/oauth/failure` 仅作静态兜底。
2. **队列幂等键**：采用 leg 粒度 `leg_dedupe_key(delivery_id, leg_id)`；修订 `push-queue`/`webhook-ingestion` 规格并清理 `dedupe_key`。
3. **保活与真实消息竞争**：接受“先领取者消费、最多一次”，保持先领取者消费，写入 `wechat-ilink-delivery` 规格。
4. **验证码冷却与邮件失败重试**：冷却按全部签发记录计算（含已消费）；邮件发送失败立即重试作为显式规格例外，同步 `email_codes.rs` 与 `account-auth`。
5. **会话与临时 Cookie**：新登录会话初始 `verified_at=now`；HTTPS 下会话与临时 flow Cookie 统一使用 `__Host-` 前缀，写入 `account-auth`/`oauth-identity`/`passkey-auth`。
6. **Webhook 插件能力与响应**：`token_in_path` 仅表示路径凭据是否必需；`accepts_path_token` 决定是否接受路径凭据，自定义插件保留旧路径兼容；`body_targets` 内置插件为 true、RustFS/自定义插件为 false；Ignored/重复原因文案只在 `{errcode, errmsg}` 类响应输出，其余插件保持平台响应形状并修订规格。
7. **通道名称、平台目标、健康绑定与部分目标失效**：删除规格中的通道名称字段；QQ 目标按 128 字符 ASCII 允许集校验，微信按 iLink `UserId`（trim 非空、≤256 字符、无控制字符）；`WORKER_HEALTH_BIND` 仅允许回环地址；部分目标失效仍继续投递可用目标并同步规格。
8. **设置 `kind` 命名**：统一改为 `str`（API、前端类型与测试同步）。
9. **RustFS 凭据来源**：复用统一凭据提取，继续接受路径、`X-Webhook-Token`、Bearer 与受开关控制的可选 `?token=`；修订 `hook-plugins` 并补 HTTP 用例。
10. **绑定分享链接限流**：`generate_url_link` 纳入账号级 limiter，在获取有效令牌后、实际请求前申请许可，并补请求频控测试。

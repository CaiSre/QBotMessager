# Tasks

## 0. 规格同步与口径裁决

- [x] 0.1 将 `specs/runtime-settings/spec.md` 的「微信 iLink 设置」delta 与 `specs/service-runtime/spec.md` 的「Legacy 身份迁移」delta 保留为本次规格变更；运行 `openspec validate fix-audit-p1 --strict` 确认 delta 有效。
- [x] 0.2 与产品确认 OAuth 回调对外状态码口径：保留统一 302 固定失败页（修订 `oauth-identity` Req 4/5/6），还是让 400/502/409/403 可观测（修改 `oauth_callback`、前端失败页与测试）；确认后补充对应 delta 或实现。
- [x] 0.3 确认队列幂等键口径：坚持 `SHA-256("push:{hook_type}:{channel_id}:{delivery_id|request_id}")[:36]`（处理同一 delivery 多 leg 碰撞），还是修订 `push-queue`/`webhook-ingestion` 规格为 `leg_dedupe_key(delivery_id, leg_id)` 并清理 `dedupe_key`；确认后实施。
- [x] 0.4 确认保活与真实消息竞争语义：接受“先领取者消费、最多一次”并写入 `wechat-ilink-delivery` 规格，还是实现真实消息优先/延迟窗口；确认后实施。
- [x] 0.5 确认验证码冷却是否包含已消费记录、邮件发送失败立即重试是否作为规格例外；同步 `account-auth` 规格与 `email_codes.rs`。
- [x] 0.6 确认新登录会话初始 `verified_at=now` 与 HTTPS 下临时 Cookie 统一 `__Host-` 前缀是否写入规格；同步 `account-auth`/`oauth-identity`/`passkey-auth`。
- [x] 0.7 确认 Webhook 插件能力与响应契约：`body_targets` 保留或删除、路径凭据由 `meta.token_in_path` 还是 `accepts_path_token` 决定、Ignored/重复投递是否所有插件统一原因文案；同步 `hook-plugins`/`webhook-ingestion`。
- [x] 0.8 确认通道名称字段、微信目标字符集/长度规则、`WORKER_HEALTH_BIND` 是否必须回环、部分目标失效语义；确认后同步实现或规格。

## 1. 队列与投递边界

- [x] 1.1 对齐执行前任务过期的 target 状态（`failed` vs `expired`）与 `attempts` 语义；处理缺失 `enqueued_at` 的 v1 任务和 `job_version != 1` 任务被静默 `Ok(())` 吞掉的问题；补 `delivery_it` 过期集成测试。
- [x] 1.2 主备规划在“有失败接收人但无备用绑定”时不创建 `target_count=0, status='not_needed'` 的 fallback leg（或按 0.8 口径调整规格）；补 `delivery_it` 断言。
- [x] 1.3 修改 `backend/src/services/delivery/runner.rs` 的 `prepare_sender`：账号表查询数据库错误返回可重试的 `RunError::Database`，仅解密失败/配置非法返回终态；补数据库故障测试。
- [x] 1.4 让 QQ/微信发送结果携带 `provider_request_id`（QQ 响应/微信 `message_id`）并写入 `delivery_leg_targets`；结果批量落库失败不改变 provider 成功事实（按规格“只记录错误”或明确重试策略）；补断言。
- [x] 1.5 统计接口补齐 fallback 成功数及显式 leg/target 成功率字段，处理顶层 `today`/`success_rate` 旧 target 口径并存问题；补 `admin_it` 与前端读取验证。
- [x] 1.6 将 QQ Host 规范化结果写回设置与投递账号，统一 `account_key` 与分片身份（小写、去 `:443`/尾斜杠）；拒绝空 `?`/`#`；补 `admin_it`/`qqbot_it`。
- [x] 1.7 按 0.2/0.8 口径实现 QQ `generate_url_link` 是否纳入账号 limiter，并补请求频控测试。
- [x] 1.8 复核主备上下文过期转投提醒依赖执行期 pending 状态的问题：若 pending 已过期重试会丢失提醒，应改为基于 target 终态/快照判定；补 `delivery_it` 重试提醒幂等测试。
- [x] 1.9 确认重试/备用 leg 的 `dispatch_state='ready'` 是否立即唤醒队列而非等待 60 秒补派；按结果统一 `api/delivery.rs`/`worker.rs` 行为并补测试。
- [x] 1.10 复核 `execute_leg` 返回 `Err` 时同步回退返回 503 而非 502 的边界，对齐规格响应语义；补 `webhook_it`。

## 2. 数据保留与去标识化

- [x] 2.1 修改 `backend/src/services/retention.rs` 的 `clear_delivery_payloads`：同时清空 `content_markdown` 并把 `content_markdown IS NOT NULL` 纳入 WHERE；补 `retention_it` Markdown delivery 用例。
- [x] 2.2 修正 stale token 清理判据，按“上次捕获/刷新时间超过窗口”计算而非被 `stale_at` 刷新延迟；统一 API/前端“上下文失效/待激活”文案；补 `wechat_it` 边界测试。
- [x] 2.3 明确并对齐解绑单平台与删除接收人/账号的去标识化范围（`target_hash`、历史正文、pending `content`、`delivery_notices` 字段等），为解绑路径补去标识化测试。
- [x] 2.4 retention 的短会话与 stale token 批次循环加入 `yield_now`；`run` 日志输出完整保留报告或合计；清理未使用的 `list_context_tokens_to_clear`/`clear_context_token` helper。
- [x] 2.5 核查 `deidentify` 后残留的 `delivery_leg_targets.target_hash`、delivery 正文、notice `token_hash/body` 是否属于规格要求清理的“其他可直接识别字段”，按结论补清理与测试。

## 3. Webhook、插件与适配器契约

- [x] 3.1 统一自定义插件校验错误码与 token-only 不支持错误码（按 0.7 裁决结果修实现或规格），同步修改锁定旧值的 `admin_it` 断言。
- [x] 3.2 修复 `backend/src/plugins/custom.rs`：拒绝空/纯空白 `message_rules` 路径；空 rules 分支设置 `source_msgtype="custom"`；headers 数量按规范化后计数；明确创建/更新 `body_limit=0` 语义；补 `admin_it`/`webhook_it`。
- [x] 3.3 收敛插件能力模型：让 `meta.token_in_path`/`accepts_path_token()`/`body_targets()` 语义一致；补非路径插件路径凭据 404「该插件不接受路径凭据」与请求体目标测试。
- [x] 3.4 统一 Ignored 与重复投递响应文案契约：按 0.7 结论修改 `plugins::respond`/各插件或规格；补飞书/GitHub/RustFS/自定义 HTTP 响应断言。
- [x] 3.5 统一空白凭据边界：`X-Webhook-Token` trim，GitHub `X-GitHub-Delivery` trim 与提交层一致；补 `webhook_it`。
- [x] 3.6 按 0.8 口径统一目标标识校验：QQ 与微信 `UserId` 格式/长度在保存或解析阶段校验，不再仅在发送期拒绝；补 `webhook_it`/`admin_it`。
- [x] 3.7 对齐适配器细节：企业微信媒体子对象含非空 `content` 时正文占位 vs content、GitHub release notes 500/501 截断口径；按规格修正并补适配器单测。
- [x] 3.8 统一 Webhook 入口与提交路径数据库错误语义：入口查询异常返回 503；`SubmitError::Database` 保留“数据库繁忙，请稍后重试”或有明确规格例外；补 `error.rs`/`webhook_it`。
- [x] 3.9 明确 RustFS 凭据提取是否接受 `X-Webhook-Token` 与可选 query；按 0.7 结论更新规格或限制提取；补 `webhook_it`（含 RustFS HTTP 成功/失败用例）。
- [x] 3.10 收口旧 `backend/src/services/delivery/ingest.rs` 生产死路径：迁移依赖测试到 `submit.rs` 主路径或标记/退休，删除误导性注释。

## 4. 运行期设置与管理端契约

- [x] 4.1 将 `wechat_ilink_channel_version` 接入所有生产 `WechatClient` 构造（`production.rs`、`runner.rs`、`worker.rs`、`identity.rs` 等），确保 `getupdates`/`sendmessage` 请求头使用运行期设置；或删除该设置与 UI 描述。补 `wechat_it` 请求头断言。
- [x] 4.2 修复 `PATCH /api/admin/settings`：非 JSON 对象与反序列化错误返回 400「请求体必须是 JSON 对象」；将 `runtime.validate` 纳入 `SETTINGS_PATCH_GATE` 临界区保证并发串行；补 `admin_it` 并发/错误码用例。
- [x] 4.3 修复设置加载边界：环境变量导入与数据库加载也校验 `QQ_ALLOWED_HOSTS`；布尔非法字符串告警并忽略/保留默认（含默认 `true` 的 `passkey_require_uv`）；统一 `env_default` 的 `REGISTER_ENABLED` 布尔解析；补 `runtime_settings.rs` 单测。
- [x] 4.4 若按规格“数据库存在 key 来源为 database”，修复数据库非法值加载后来源仍标 `database`；修正 CATALOG 中 `public_base_url` 描述残留；`validate_public_base_url` 拒绝空 `?`/`#`；补测试。
- [x] 4.5 统一设置 API `kind` 字段命名（`string` vs 规格 `str`）或修订规格；核查 `wechat_context_token_reminder_at < wechat_context_token_send_limit` 校验在并发/仅改一项时的边界并补测试。
- [x] 4.6 将 `/api/delivery-accounts`、`/api/wechat-login-sessions`、`/api/recipients` 的 JSON 请求体上限统一为 128 KiB；补 `admin_it`/`delivery_it` 上限断言。
- [x] 4.7 删除被引用接收人的 409 响应返回引用通道列表；按 0.8 口径补通道名称字段或从规格删除；统一 `PATCH /api/admin/channels/{id}` 仅改 `enabled` 时是否重校验；补 `admin_it`。
- [x] 4.8 修复 QQ 回调处理顺序：先校验 AppID 对应启用的 QQ 账号，再判断 `op`，保证未知/停用 AppID 搭配非 0/13 `op` 仍返回 404；补 `qqbot_it`。

## 5. 认证、访问控制与前端

- [x] 5.1 移除 `/api/deliveries` 与 `/api/admin/audit` 对越界 `page`/`page_size` 的 422 预检，统一走 `normalize_pagination` 截断；`list_audits` 返回截断后的页码；补 `admin_it` 分页边界（`page_size=1000/0`、`page>10000`、审计默认 50、`since>=until`）。
- [x] 5.2 修改邮箱同值路径：后端 `update_profile_email` 与前端 `account/page.tsx` 拒绝同邮箱、不跳过验证码、不写 `auth.email.change`、不无条件 `mark_verified`；补 `auth_it`。
- [x] 5.3 为 `/api/auth/me/password-code` 接入 `issue_limiter.try_acquire` 来源 IP 限速；按 0.5 裁决修复验证码冷却查询；补 `auth_it`（含邮件失败作废/已消费记录场景）。
- [x] 5.4 修复 OAuth：start 的 client secret 解密失败映射 404/503 而非 500；`require_https` 拒绝空 `?`/`#`；按 0.2 裁决处理回调状态码；link Cookie 存在但会话失效时按规格失败而不降级登录/注册；补 `auth_it`。
- [x] 5.5 Passkey finish 缺 flow 或非法 flow 返回 400 规格文案（而非 serde/`finish_flow` 的 422），并补失败 Cookie 清理断言；补 `auth_it`。
- [x] 5.6 对齐认证/管理边界：重置密码格式非法验证码错误码统一或规格明确；邀请码列表改 `created_at DESC`（稳定排序）；用户提交与自身相同 role/status 的 PATCH 返回 400；停用账号 logout/oauth_start 的 403 语义；补 `auth_it`/`admin_it`。
- [x] 5.7 前端修复：控制台布局 `/api/auth/me` 401 调用 `clearApiCache()`；`api.ts` 对 408/504 无 `detail` fallback 文案对齐规格；`security/page.tsx` 的 `bindProvider` 真正执行 step-up 预检；`readOAuthNotice` 展示白名单明确提示（如重复绑定）；个人中心无密码设置首个密码接入 step-up；补前端测试或至少 `bun run typecheck`。
- [x] 5.8 待补发展示：后端详情接口只对 `expires_at > now`（或仍活跃 pending outbox）返回 `pending_expires_at`，或前端按当前时间判断，避免展示“待补发至过去时间”；补详情接口与前端场景。

## 6. 服务运行时与发布流水线

- [x] 6.1 `/readyz` 数据库失败 detail 改为中文；补健康探针测试（数据库失败、workers 心跳过期、all/web 全部分片、worker 自身分片）。
- [x] 6.2 按 0.8 口径限制 `WORKER_HEALTH_BIND` 为回环或修订规格；评估并记录 `all` 模式单副本的技术/部署约束；修正 `main.rs`/`config.rs` 注释漂移。
- [x] 6.3 修复 bootstrap 同邮箱禁用超管提前跳过、普通禁用账号只改 role 不恢复 active 的边缘；补 `bootstrap_it`。
- [x] 6.4 对齐静态路径 `..` 段口径（精确 `..` 段 vs 段包含 `..`）并补真实 HTTP 集成测试（安全头、CSP、缓存头、SPA 回退、API JSON 404、路径穿越变体）。
- [x] 6.5 补充 `AppError` sqlx 映射（PoolTimedOut/40001/1205/1213→503）与 429 `Retry-After` 测试；核对 `webhook` 错误映射统一。
- [x] 6.6 `release.yml` 增加 tag 版本与 `backend/Cargo.toml`、`backend/Cargo.lock`、`web/package.json` 版本一致性校验，覆盖手动 tag 发布路径；不满足时拒绝发布。
- [x] 6.7 评估 MariaDB/MySQL 多实例同时启动时 pre-cleanup→legacy backfill→cleanup 的并发窗口，必要时加互斥/锁或写入部署约束与文档。
- [x] 6.8 记录或补充容器 musl 静态产物、uid 10001 与 HEALTHCHECK 的真实运行验证方式（CI 或运维验证清单）。

## 7. 微信 iLink 入站语义

- [x] 7.1 处理入站私聊的 `original_created_at` 与消息 ID 语义（持久化去重/刷新用途按规格落地）；缺少 `context_token` 的忽略增加原因日志；补 `wechat_it`。
- [ ] 7.2 核查账号重新登录后旧 poller 立即停止/游标清理（与 P0 6 衔接，若 P0 已完整落地则补回归断言，不重复实现）。
- [ ] 7.3 核查保活/恢复/待补发发送前账号与接收人启用状态校验（与 P0 8 衔接），补剩余边界测试。

## 8. 集成验证

- [x] 8.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- [x] 8.2 使用 MySQL 8.4 与 MariaDB 11.8 运行八个集成套件；记录无法执行的环境限制与剩余风险。
- [x] 8.3 在 `web/` 运行 `bun run typecheck`；改前端构建/路由时运行 `bun run build`。
- [ ] 8.4 对 0.x 决策项更新 design Open Questions/规格 delta，运行 `openspec validate fix-audit-p1 --strict`，确认所有 delta 与实现一致后按流程归档。

## Workflow follow-up

- 本变更包含 2 处明确规格 delta；涉及决策项的规格修改在裁决后补充到对应 capability 的 delta 后再进入 apply。实现按模块提交，避免与 P0 变更相互冲突。

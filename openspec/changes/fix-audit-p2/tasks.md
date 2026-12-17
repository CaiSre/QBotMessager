# Tasks

## 1. 死代码与遗留清理

- [x] 1.1 根据 P1 0.3 决定删除或接线 `backend/src/services/queue.rs` 的 `dedupe_key`，并清理 `queue.rs:425-428` 与测试中的误导性“队列按幂等键判重”注释。
- [x] 1.2 根据 P1 0.7 决定删除或实现 `backend/src/plugins/mod.rs` 的 `body_targets` 以及 RustFS/自定义插件的相关覆盖；同步删除无用测试。
- [x] 1.3 在 P1 3.10 完成主路径迁移后删除或标记 `backend/src/services/delivery/ingest.rs` 遗留路径及仅验证该路径的测试（迁移为 `submit.rs` 主路径测试）。
- [x] 1.4 清理 `recipients.keepalive_interval_seconds` 遗留字段：新增迁移删除或明确标为废弃；移除 `db/models.rs`/queries/测试中的残余引用，用 `retention_it`/`wechat_it` 与迁移单测验证。
- [x] 1.5 清理无生产调用的 `backend/src/services/wechat/token.rs` 辅助（`pre_expiry_reminder`、`pre_expiry_text`、`recovery_confirmation`、`PendingBook`、`RecoveryAction` 等）或接线；同步删除仅测试引用。
- [x] 1.6 收敛微信状态机与绑定辅助：`BindingSession::attempt`、`binding_store.rs` 失败计数方法、`WechatAccountService`/`LoginMachine` 状态机在 P0/P1 接线后删除重复实现或标记内部使用；更新 `wechat_it` 只走生产路径。
- [x] 1.7 确认 `WechatClient::set_channel_version`、`qq_bind::generate_code` 等辅助的调用方已接线或删除；清理 `config.rs`/`main.rs` 中“worker 不绑定端口/不加载设置”等过期注释。

## 2. 测试矩阵补齐：Webhook / 插件 / 适配器

- [x] 2.1 补 `webhook_it` 的 RustFS 成功/失败/重复投递 HTTP 用例，以及飞书 401/400/非法 JSON/Payload 非法/Ignored/重复投递响应断言。
- [x] 2.2 补非路径插件收到路径 token 返回 404「该插件不接受路径凭据」、GitHub 缺 token `path_hint` 已有回归、GitHub workflow_run 非 completed 的 Ignored HTTP 用例。
- [x] 2.3 补自定义插件校验矩阵：空/空白 `message_rules` 路径、8 KiB 上限、headers 上限/非法 token/去重、名称/说明边界、`body_limit=0` 创建与 PATCH 清除、重复 slug/PATCH 自定义前缀/热加载失败仅日志。
- [x] 2.4 补请求体上限路径：纯数字 Content-Length 预检、非纯数字回退、读取错误、GitHub 专用上限、自定义 body_limit 运行时覆盖。
- [x] 2.5 补拆分 `web`/`worker` 模式队列不可用 503 的 HTTP 集成用例，以及单通道/failover/历史 parallel 降级组合。
- [x] 2.6 补适配器边界单测：企业微信媒体带非空 content、飞书 interactive 顶层 card vs content.card、GitHub 非 http/https 链接/事件头大小写/RustFS 外层 Key 无桶前缀/custom 签名缺少头。

## 3. 测试矩阵补齐：队列 / 投递 / 保留

- [ ] 3.1 补执行前任务年龄过期集成测试（覆盖 target 状态、attempts、leg/delivery 汇总），以及缺失 `enqueued_at`/旧版本 job 的处理。
- [ ] 3.2 补 `prepare_sender` 数据库故障可重试路径测试（可通过可注入查询错误或集成故障构造）。
- [ ] 3.3 补无目标备用 leg、手动重试端到端（failover 混合接收人）、QQ Host 规范化保存值、`provider_request_id`、统计 fallback/成功率字段的 `delivery_it`/`admin_it` 断言。
- [ ] 3.4 补 retention 清空 `content_markdown`、短会话/stale token 批次让出、完整报告日志的 `retention_it` 用例；补 stale token 边界与前端状态文案测试。
- [ ] 3.5 补解绑 `replaying` outbox、解绑历史去标识化字段清理、`delivery_it` 去标识化残留边界的用例。
- [ ] 3.6 补 QQ 回调未知/停用 AppID 搭配非 0/13 `op` 返回 404、QQ 绑定码生成→私聊/好友添加端到端、分享链接失败无残留会话的 `qqbot_it`/`admin_it`。

## 4. 测试矩阵补齐：认证 / 设置 / 运行时

- [ ] 4.1 补审计写入失败故障注入测试（业务仍成功、仅告警）；补分页边界（`/api/deliveries`、`/api/admin/audit`、默认 50、`since>=until`）、修改邮箱同值、`password-code` IP 限速/冷却、邀请码重复撤销与 `created_at` 排序、停用账号边界。
- [ ] 4.2 补 OAuth 失败分类（缺 code、token/userinfo 失败、不可信邮箱、停用、绑定他人、secret 解密失败、空 `?`/`#`、link Cookie 会话失效）与 Passkey flow 缺失/非法/失败 Cookie 清理测试。
- [ ] 4.3 补运行期设置测试：34 项目录数量与微信 3 项默认值/范围/跨字段、PATCH 非对象 400、非法布尔、数据库非法值来源、`qq_host` 环境/库白名单、并发 PATCH、敏感项解密失败、60 秒 worker 重载失败保留旧值。
- [ ] 4.4 补健康探针测试（数据库失败中文 detail、workers 心跳过期、all/web 全部分片、worker 自身分片）与 `AppError` sqlx 映射/`Retry-After` 测试。
- [x] 4.5 补静态资源真实 HTTP 测试：六个安全头、`/api/*` no-store、HTML CSP 哈希、缓存头、SPA 回退、API JSON 404、路径穿越变体；补 `web.rs` 相关单测。
- [ ] 4.6 补进程级启动/关停测试（非法 APP_MODE、`WORKER_HEALTH_BIND`、SIGTERM/SIGINT 预算、worker 异常退出非零码、租约释放）与 bootstrap 禁用超管边界、配置默认值/分片告警测试。
- [x] 4.7 补 CI 工作流判定脚本测试/检查（release-only diff 矩阵、release.yml tag 版本校验、package-cleanup 多页/org/90 天边界）；评估 MariaDB 初始化使用 `mysql` 客户端的兼容性。

## 5. 前端与文档收尾

- [ ] 5.1 若前端仍无自动化测试框架，不引入新依赖；用 `bun run typecheck`（改构建/路由时 `bun run build`）验证 P1 前端修复，并记录缺少组件测试的限制。
- [ ] 5.2 统一校对 `README.md`、`AGENTS.md`、`web/README.md` 与模块头部注释：移除过期实验性/legacy/设置数量/保活/迁移描述，与 P0/P1 最终实现与规格一致。
- [x] 5.3 修复 `PORT=0` 启动日志输出实际监听端口（如可获取），补 `/api` 精确路径缓存头等低风险边界并按需补测试。

## 6. 验证与收尾

- [ ] 6.1 运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`。
- [ ] 6.2 使用 MySQL 8.4 与 MariaDB 11.8 运行八个集成套件；记录无法执行的环境限制与剩余风险。
- [ ] 6.3 在 `web/` 运行 `bun run typecheck`，修改构建或路由时运行 `bun run build`。
- [ ] 6.4 运行 `openspec validate fix-audit-p2 --strict`，确认没有改坏主规格与 P0/P1 变更的一致性，然后按流程归档。

## Workflow follow-up

- 本变更跳过规格 delta（`skip_specs: true`），仅清理死代码、补测试与低风险可观测性/文档收尾；如清理过程中发现新的规格级行为变化，应转入 P1 决策或新建独立 spec change。
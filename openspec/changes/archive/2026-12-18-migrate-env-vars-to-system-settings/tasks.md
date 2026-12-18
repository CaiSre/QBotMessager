# Tasks

## 1. 运行期设置目录、校验、导入与管理端响应

- [x] 1.1 扩展 `backend/src/services/runtime_settings.rs` 的 `CATALOG` 到 50 项：新增 `app_name`、`cookie_name`、`trust_proxy`、`trusted_proxies`、`push_queue_max`、`push_queue_max_per_user` 与 10 项 `retention_*`，调整为 8 个分组顺序并增加 `section` 小节元数据，补齐对应 getter 与 `retention_policy()`；用 `cargo test --lib runtime_settings` 覆盖目录数量、默认值、分组/小节与敏感项断言。
- [x] 1.2 在 `runtime_settings.rs` 实现新增 PATCH 语义校验与规范化：`app_name` 非空且 ≤64、`cookie_name` RFC 6265 token 1..64 且禁 `__Host-`/`__Secure-` 前缀、`trusted_proxies` 逐项 CIDR（`trust_proxy=false` 允许保留）、保留天数 0..36500 与间隔 1..8760、队列两项 ≥1 且单用户不大于总上限（仅改一项时联合当前值）；用单元测试覆盖每条规则与跨字段组合。
- [x] 1.3 更新 `load` 的一次性环境变量导入与数据库加载：迁入的 16 个 key 按同名大写变量导入，复用语义校验，非法值告警忽略；`TRUST_PROXY=false` 时 `TRUSTED_PROXIES` 可导入为未生效；队列组合非法时告警忽略并回退默认值，数据库非法组合同样回退默认值；补充 `load` 与 `load_readonly` 的导入断言，并通过相关 `admin_it` 用例验证（需要测试数据库）。
- [x] 1.4 更新 `backend/src/api/admin/settings.rs` 与 `SettingItem` 响应：每项增加 `section`，响应增加只读 `deployment`（`app_mode`、分片、端口、`worker_health_bind`、`actix_workers`、`static_dir`、连接池三项、`qq_allowed_hosts` 及 `mysql_configured`/`app_secret_key_configured`/`plaintext_secrets`/`bootstrap_admin_configured`），不返回连接串、密钥、邮箱或密码；PATCH 拒绝 `deployment` 等非目录 key；补充 `admin_it` 断言 50 项/8 分组/小节/只读字段/脱敏与 `qq_host` 行为不回归。

## 2. Config 收窄、运行期接线与文档同步

- [x] 2.1 收窄 `backend/src/config.rs`：移除 `app_name`、`cookie_name`、`trust_proxy`、`trusted_proxies`、`push_queue_max*` 与 `RetentionPolicy::from_env` 及相关解析，只保留环境变量边界字段；共享可信代理默认列表、保留/队列范围校验辅助；更新 config 单测与所有手工构造 `Config` 的测试夹具（`admin_it`、`auth_it`、`bootstrap_it`、`qqbot_it`、`retention_it`、`webhook_it`、`wechat_it` 及 `src` 测试模块）；用 `cargo test --lib config::` 与 `cargo test --all-features --no-run` 验证编译与默认值。
- [x] 2.2 让 `backend/src/state.rs` 的 `client_ip`、`trusted_proxy`、`forwarded_https` 从 `state.settings()` 读取 `trust_proxy`/`trusted_proxies`（缓存或复用解析后的 CIDR），保证 `trust_proxy=false` 时保留列表不生效、启用留空用默认列表；补充修改后下一请求生效与关闭时忽略转发头测试。
- [x] 2.3 让 `backend/src/auth/sessions.rs` 及会话调用点使用 `state.settings().cookie_name()` 解析出的 Cookie 名（HTTPS 自动补 `__Host-`），移除对 `Config.cookie_name` 的依赖；在 `auth_it` 中覆盖默认 `sid`、自定义名、改名后旧 Cookie 返回 401 与非法名 400，并用 `cargo test --test auth_it` 验证。
- [x] 2.4 调整 `backend/src/services/queue.rs` 与 `services/delivery/queue_ops.rs`：`PushQueue` 不再保存固定上限，入队时从当前 `state.settings()` 复制 `push_queue_max`/`push_queue_max_per_user` 快照（释放读锁后再 await），更新构造点与测试辅助；补修改上限后下一次入队立即生效的测试，并用相关 `admin_it`/`webhook_it` 用例验证。
- [x] 2.5 调整 `backend/src/worker.rs` 与 `services/retention.rs`：清理监督循环从共享 `RuntimeSettings` 读取策略，启动首轮立即执行，修改天数下一轮生效，修改间隔在约 60 秒内从观察时刻重新排期且不立即补跑，拆分 worker 60 秒重载采用新值；保持 `cleanup_once` 为纯函数；补充单元/`retention_it` 验证。
- [x] 2.6 在 `backend/src/api/auth.rs` 的 `GET /api/auth/providers` 响应增加 `app_name`（当前系统设置值，默认 `QBotMessager`）；用 `auth_it` 覆盖未登录读取、默认值与修改后值。
- [x] 2.7 同步文档：更新 `.env.example`（迁入变量移到「已迁移到系统设置」并注明仅首次导入，环境变量专属项保留）、`README.md`（环境变量边界、系统设置 50 项与 8+1 分类、代理/队列/保留/应用名说明）、`AGENTS.md` 与 `docker-compose.yml` 注释中的相关不变量；人工通读 diff 并 `grep` 确认无过期的「34 项」或旧环境变量说明。

## 3. 前端系统设置页重构

- [x] 3.1 新增 `web/lib/system-settings.ts`（可拆分同目录模块）纯函数：分类顺序/slug/小节、草稿与默认值表示转换、脏字段 diff、本地校验（必填、数值范围、长度、Cookie 名格式）、跨分类搜索、例外徽标状态；配 `bun test` 单元测试，用 `bun run test` 验证。
- [x] 3.2 更新 `web/lib/types.ts` 中 `SettingItem.section` 与 `SystemSettings.deployment` 类型，重写 `web/app/(console)/settings/page.tsx`（可拆 `web/components/settings/*`）：左侧/窄屏横向分类导航与 URL hash 同步、单分类表单与小节标题、按分类仅提交脏字段并走 `withStepUp`、未保存确认（切分类/搜索跳转/离开页面）、字段级本地校验与服务端 `detail` 就近展示、来源与状态徽标/导航圆点、跨分类搜索跳转高亮、非敏感项恢复默认、只读「启动与部署」分类；用 `bun run typecheck` 与 `bun run build` 验证。
- [x] 3.3 复核并测试设置页边界交互：数字输入与开关草稿转换、敏感项留空不提交且无恢复默认、空搜索返回原分类、保存失败保留草稿、只读区不出现敏感值；用补充的纯函数测试与 `bun run test`、`bun run build` 验证。

## 4. 应用名称前端品牌展示

- [x] 4.1 在 `web/lib/types.ts` 为 `AuthMeta` 增加 `app_name`，新增共享 `useAppName`（基于 `/api/auth/providers`，加载前或失败回退 `QBotMessager`）；为回退逻辑补充单元测试并用 `bun run test` 验证。
- [x] 4.2 将根布局标题同步（保留静态 `metadata.title` 回退）、登录页、控制台侧栏、OAuth 失败/错误/兜底页与调试页默认文案改为读取应用名称；用 `bun run typecheck` 与 `bun run build` 验证，并检查硬编码 `QBotMessager` 仅保留在默认回退与元数据处。

## 5. 集成验证与收尾

- [x] 5.1 后端静态与单元门禁：运行 `cargo fmt --all --check`、`cargo clippy --all-targets --all-features -- -D warnings`、`cargo test --lib --all-features`，确认全部通过。
- [x] 5.2 集成套件：按项目门禁使用 MySQL 8.4 与 MariaDB 11.8 运行八个集成套件（至少覆盖 `admin_it`、`auth_it`、`retention_it`、`webhook_it`、`wechat_it` 及受 `Config`/迁移影响的套件），记录环境限制与剩余风险。
- [x] 5.3 前端门禁：在 `web/` 运行 `bun run test`、`bun run typecheck`、`bun run build`，确认全部通过且静态导出产物生成。
- [x] 5.4 规格一致性检查：运行 `openspec validate migrate-env-vars-to-system-settings --strict`，核对主规格 Purpose、无过期「34 项」/旧环境变量描述，并确认上述任务勾选状态与实际验证结果一致。

## Workflow follow-up

- 等待用户确认计划后，再进入 `openspec-apply-change` 实施；本规划阶段不修改项目代码。
- 实施与验证完成后按 OpenSpec 流程归档本变更并同步主规格。
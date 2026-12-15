## 1. 后端契约

- [x] 1.1 在 `backend/src/api/admin.rs` 的 `ChannelView` 增加 `owner_name`，并让 `list_channels` 按所属用户缓存邮箱与用户名。
- [x] 1.2 更新 `bot_and_channel_views_match_frontend_contract`，断言通道响应包含 `owner_name`。
- [x] 1.3 在 `backend/tests/admin_it.rs` 的通道 CRUD 测试中补充 `owner_email` 与 `owner_name` 断言。

## 2. 前端数据与共用展示

- [x] 2.1 在 `web/lib/types.ts` 的 `Channel` 中增加 `owner_name`。
- [x] 2.2 增加共用所属用户展示组件，实现用户名优先、邮箱悬停提示、用户名缺失时回退到邮箱前缀或 `—`。

## 3. 机器人表

- [x] 3.1 在 `web/components/bots/bots-card.tsx` 使用共用所属用户展示组件。
- [x] 3.2 为 AppID、API 域名与默认群 openid 补充单行截断和完整值悬停提示。
- [x] 3.3 将默认接收方展示为 `默认群`、`N 个默认用户` 或 `未设置`。

## 4. 通道表

- [x] 4.1 在 `web/components/bots/channels-card.tsx` 删除独立 `Token` 列。
- [x] 4.2 将认证列改为 `签名`、`Token` 或红色 `签名（缺密钥）`。
- [x] 4.3 仅在 `plugin_available` 为假时显示 `插件不可用` 标记。
- [x] 4.4 使用共用所属用户展示组件，并保持推送来源、Webhook 地址的空值与长文本规则一致。

## 5. 验证

- [x] 5.1 运行 `bun run typecheck`。
- [x] 5.2 运行 `cargo fmt --all --check`。
- [x] 5.3 运行 `cargo clippy --all-targets --all-features -- -D warnings`。
- [x] 5.4 运行 `cargo test --lib --all-features`。
- [x] 5.5 本地 MySQL/MariaDB 可用时运行 `cargo test --test admin_it channel_crud_rotate_and_secret --all-features`；不可用时记录未覆盖范围。
- [x] 5.6 检查最终 diff，确认没有无关格式、依赖或文档改动。

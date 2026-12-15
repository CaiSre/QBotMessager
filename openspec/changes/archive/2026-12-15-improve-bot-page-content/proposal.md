## Why

机器人页中，机器人表显示所属用户名，通道表却显示邮箱，超管需要对照两种标识确认资源归属。通道表的 `Token` 列对所有行重复同一句提示，没有提供有效状态；默认接收方、长 ID 和插件不可用状态也缺少清晰展示。现在统一这些信息可以降低误判与排查成本，同时不改变页面结构。

## What Changes

**通道所属用户**
- From: 通道表显示 `owner_email`，接口只返回邮箱。
- To: 接口同时返回 `owner_name`；通道表与机器人表统一显示用户名，邮箱通过悬停提示查看；用户名缺失时回退到邮箱前缀或 `—`。
- Reason: 两张表使用一致的用户标识，避免超管来回对照。
- Impact: 非破坏性 API 增量字段；超管可见展示变化。

**通道认证信息**
- From: “认证”列显示签名或 Token，独立的 `Token` 列重复展示“仅创建/轮换时展示一次”。
- To: 删除独立 `Token` 列；认证列正常显示 `签名` 或 `Token`，仅签名模式缺少密钥时显示红色 `签名（缺密钥）`。
- Reason: 删除无信息量内容，只保留影响判断的异常状态。
- Impact: 非破坏性展示变化；普通用户与超管均适用。

**机器人默认接收方**
- From: 默认群直接展示原始 openid，默认用户只显示数量。
- To: 按配置显示 `默认群`、`N 个默认用户` 或 `未设置`；长 ID 保持单行截断并通过悬停展示完整值。
- Reason: 让默认目标更易扫读，同时保留完整信息。
- Impact: 非破坏性展示变化。

**插件不可用状态**
- From: 通道的 `plugin_available` 已返回，但页面没有展示。
- To: 仅在插件不可用时，于钩子类型旁显示 `插件不可用` 标记。
- Reason: 明确提示该通道当前无法接收新请求。
- Impact: 非破坏性展示变化。

## Capabilities

### New Capabilities

<!-- 本次没有新增能力。 -->

### Modified Capabilities

- `web-console`: 调整机器人页的所属用户、默认接收方、通道认证与插件不可用状态展示规则。

## Impact

- 后端接口：`GET /api/channels` 增加 `owner_name` 字段，保持向后兼容。
- 后端代码：`backend/src/api/admin.rs`。
- 后端测试：`backend/src/api/admin.rs` 序列化契约测试、`backend/tests/admin_it.rs` 通道 CRUD 断言。
- 前端代码：`web/lib/types.ts`、`web/components/bots/bots-card.tsx`、`web/components/bots/channels-card.tsx`。
- 不涉及数据库迁移、新依赖、新路由或页面结构重排。

# Design

## Context

见 `proposal.md` 的 Why。当前相关约束：

- Webhook 主流程 `backend/src/api/webhook.rs` 先计算 `delivery = plugin.delivery_id(...)`，再计算 `replay_guard = plugin.replay_guard(&inbound)`；仅在 `replay_guard && delivery.is_none()` 时返回 400「缺少投递 ID，无法防重放」，并且仅当 `replay_guard` 为 true 时用 `delivery` 作为进程内防重放键。
- `CustomPlugin::replay_guard()` 当前无条件返回 `true`（0183d6d 引入）；`meta.replay_guard` 静态声明为 `true`。
- `submit_delivery` 在 `provider_delivery_id` 存在时始终按 `provider_delivery_hash` 做数据库级去重，与 `replay_guard` 开关无关。
- 创建通道时 `backend/src/api/admin/channels.rs` 对 `auth_mode` 缺省值一律按 `Signature` 处理；`prepare_channel_with_mode` 默认实现对非 `Signature` 返回 422「该插件不支持 token-only 模式」，仅 `CustomPlugin` 覆盖支持 `Token` 且拒绝非空 secret。
- `effective_auth_mode()` 对无显式 `auth_mode` 的通道返回 `Signature`（旧通道判定）。
- 前端通道对话框始终在创建请求体里携带 `auth_mode`；认证方式下拉仅在 `supportsTokenOnly && !channel` 时渲染。当前无折叠/展开 UI 基础组件。

## Goals / Non-Goals

**Goals:**

- token-only 模式下不强制任何签名或防重放请求头，携带投递 ID 时仍保持去重能力。
- 新自定义插件通道默认 token-only；显式签名与旧通道语义不受影响。
- 界面把签名校验与识别请求头收纳到默认折叠的「高级选项」，主流程只呈现仅 Token 对接方式。
- 不新增数据库迁移、不新增 UI 依赖。

**Non-Goals:**

- 不改变 `signature` 模式的签名算法、时间戳/nonce 校验或强制防重放规则。
- 不改变旧通道（无显式 `auth_mode`）的签名模式判定与 401 轮换恢复行为。
- 不改变内置插件（GitHub、钉钉、企业微信、飞书、RustFS）的鉴权、默认值与防重放策略。
- 不改变路径凭据兼容性与 Webhook token 提取顺序。

## Decisions

### 1. token-only 采用机会性防重放（插件内动态 `replay_guard`）

`CustomPlugin::replay_guard(ctx)` 改为按模式判定：

- `signature`：始终 `true`（与现状一致；`verify()` 已强制校验 nonce，投递 ID 至少有 `X-QBot-Nonce` 回退，正常不会触发 400）。
- `token`：仅当请求携带配置的投递请求头或 `X-QBot-Nonce` 时返回 `true`，否则返回 `false`。

这样主流程无需改动：无投递 ID 的 token 请求不触发 400、不占防重放键；携带投递 ID 的 token 请求继续走进程内窗口去重，同时 `provider_delivery_id` 仍然进入 `submit_delivery` 获得数据库哈希去重。`meta.replay_guard` 保持 `true`，表示插件具备防重放能力。

备选方案：修改主流程为「只要 `delivery` 存在就去重」。否决原因：钉钉/企业微信/飞书声明 `replay_guard=false` 但也提供投递 ID，改动会改变它们的去重语义。

### 2. 创建通道缺省认证方式的判定顺序

`POST /api/channels` 的 `auth_mode` 解析顺序：

1. 显式传入 `auth_mode` → 按 `ChannelAuthMode::parse`（非法值仍 422）。
2. 未传且提交了非空 `secret` → `Signature`（调用方传 secret 即签名意图，兼容既有 API 调用方）。
3. 未传且插件 `supports_token_only()` → `Token`。
4. 其余 → `Signature`（内置插件不支持 token-only，保持原默认，避免 422）。

备选方案：全局缺省改 `Token`（会破坏内置插件无 `auth_mode` 的创建请求）；未传 `auth_mode` 传 secret 直接 422（破坏兼容，不采纳）。

旧通道判定不变：`effective_auth_mode()` 仍将无显式 `auth_mode` 的历史通道按 `Signature` 处理；新建通道经 `prepare_channel_with_mode` 总会在 `extra.auth_mode` 落库显式值。

### 3. 前端「高级选项」折叠区

- `web/components/bots/channel-dialog.tsx`：在 `supportsTokenOnly && !channel` 时把「认证方式」下拉放入默认折叠的「高级选项」区域；打开弹窗与切换钩子类型时按选中插件的 `supports_token_only` 设置默认值（`token` 或 `signature`），避免给内置插件提交 `auth_mode=token`。选项文案：`仅 Token（默认）` / `签名校验（高级）`，并更新说明文案。
- `web/app/(console)/plugins/page.tsx`：自定义插件创建弹窗的「识别请求头」移入默认折叠的「高级选项」，说明改为可选去重字段；插件卡片说明同步默认 token-only。
- 折叠区用组件内本地状态 + 带 `aria-expanded` 的按钮实现（或原生 `<details>/<summary>`），不引入新依赖。

### 4. 测试与验收口径

- `custom.rs` 单测覆盖：token 无头 `replay_guard=false`、带 nonce/投递头 `replay_guard=true`；signature 与旧通道行为不变。
- `webhook_it`：token-only 无投递头正常投递且不去重；带投递头重复请求仍去重；旧通道 401/轮换恢复不变。
- `admin_it`：缺省创建 → `token` 且无 secret；未传 `auth_mode` 传 secret → `signature` 并返回 secret；显式 `auth_mode=signature` 的签名流程保持不变；token-only 无投递头不再 400（该夹具下进入投递流程）。
- 文档同步：`README.md` 自定义插件章节、`AGENTS.md` 关键不变量；OpenSpec 归档合并三份 delta 到主规格。

## Risks / Trade-offs

- [token-only 不带投递 ID 时没有去重，上游重试会造成重复推送] → 通过管理台文案（「仅携带时用于防重放去重」）与 README 披露，由选择 token-only 且不发送投递头的对接方承担；需要去重时仍可发送配置的投递头或 `X-QBot-Nonce`。
- [缺省从 signature 降为 token，新通道默认失去完整性校验] → 签名模式保留为显式高级选项；旧通道仍强制签名；README/UI 标注清楚。
- [API 调用方未传 `auth_mode` 的既有脚本行为变化] → 传了 secret 的调用方自动保持 signature；未传 secret 的调用方得到 token（更宽松），文档说明。
- [前端折叠区隐藏了认证方式，用户可能不知道可切换签名] → 折叠标题「高级选项」保持可见并可展开，说明文案点明签名校验入口。

## Migration Plan

无数据库迁移。后端与前端分别发布即可：旧通道 `extra.auth_mode` 已显式落库或按旧规则判定为 signature，不受影响。回滚时回退代码与静态前端构建即可，无需数据回滚；期间新建的 token-only 通道在回滚后仍按原逻辑运行（可能重新出现缺少投递 ID 的 400），需要时重新发布新版本。
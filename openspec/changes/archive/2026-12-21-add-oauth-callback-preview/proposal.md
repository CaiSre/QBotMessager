# Proposal

## Why

新增 OAuth2 提供方时，GitHub 等平台要求先在提供方后台填写回调地址，之后才展示 Client ID / Client Secret；但当前安全页的「新增提供方」弹窗完全不显示回调地址，只能在保存并出现在列表后看到，且列表中的回调地址拼接的是 `window.location.origin`，与后端实际使用的运行期设置 `public_base_url` 可能不一致（反向代理、独立域名或不同端口场景下会得到错误地址）。需要在新增与编辑弹窗中提前展示与实际回调一致的回调地址，让所有者能先复制到提供方后台再回填凭据。

## What Changes

- 在安全页 OAuth2 提供方的新增与编辑弹窗中，「标识」字段正下方、显示名称与 Client ID 之前增加只读「回调地址」展示块（支持长地址换行与复制按钮），随标识输入实时更新；编辑时标识不可修改，地址固定。
- 回调地址统一改为按运行期设置 `public_base_url` 拼接：`{public_base_url 去尾部斜杠}/api/auth/oauth/{key}/callback`，与后端 `redirect_uri` 一致；安全页从已加载的 `/api/admin/settings` 读取该值，不新增后端接口；提供方列表的回调地址列同步改用该来源，卡片描述更新为「采用授权码模式；新增或编辑提供方时可直接复制回调地址填入平台后台」。
- 标识为空时显示占位「填写标识后生成回调地址」并禁用复制；标识含非法字符或超过 64 字符时实时提示「标识只能包含小写字母、数字、- 与 _」，不自动改写用户输入；唯一性仍由后端 409 提示。
- 回调地址块下方显示引导文案「请先将回调地址填入提供方后台，再回填 Client ID 与 Client Secret」；GitHub 预设开关位置与行为不变。
- `public_base_url` 为空时不展示伪地址：弹窗与列表显示「尚未配置对外访问地址，请先在「系统设置 → 站点与访问」中填写「对外访问地址」」并提供跳到 `/settings#site` 的链接，复制禁用，但不阻断保存提供方；设置数据加载期间显示占位，避免闪现未配置警示。
- 不修改后端接口、数据库、依赖或 OAuth 流程；不改变既有提供方字段与保存/step-up 行为。归档后同步更新 `frontend-console` 主规格。

## Capabilities

### New Capabilities

无。

### Modified Capabilities

- `frontend-console`: 新增安全页 OAuth2 提供方弹窗的回调地址预告与复制要求（位置、实时更新、标识校验提示、引导文案、编辑态展示），并将提供方列表与弹窗的回调地址展示统一为运行期 `public_base_url` 来源及未配置公开地址时的提示、链接与不阻断保存行为。

## Impact

- 前端：`web/app/(console)/security/page.tsx`（从 `SystemSettings` 读取 `public_base_url` 并传给卡片与弹窗）、`web/components/security/oauth-provider-dialog.tsx`、`web/components/security/oauth-providers-card.tsx`，以及相关纯函数/类型（若抽取标识校验或地址拼接 helper 则同步单测）。
- 接口：不新增或修改 `/api/*`；继续使用现有 `GET /api/admin/settings`（owner 专属）与 `/api/admin/oauth-providers`；错误响应契约保持 `{"detail":"中文信息"}`。
- 数据与运维：无数据库迁移、无新依赖、无后端行为变化；`public_base_url` 为空时 OAuth 启动仍按既有逻辑返回 503，界面提前给出配置指引。
- OpenSpec：新增 `frontend-console` 增量规格；不修改 `oauth-identity`、`runtime-settings` 既有要求。
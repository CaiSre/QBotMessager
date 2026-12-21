# Design

## Context

参见 `proposal.md` 的 Why 与 `specs/frontend-console/spec.md` 的增量需求。当前基线：

- 后端 `backend/src/auth/oauth.rs::redirect_uri` 以 `settings.public_base_url()`（`passkey::resolve_origin` 去除全部尾部 `/`）拼接 `/api/auth/oauth/{key}/callback`；`public_base_url` 为空时 `oauth_start` 返回 503「未配置对外访问地址（PUBLIC_BASE_URL）」。
- `backend/src/api/admin/settings.rs::get_settings` 已返回完整设置分组（`groups[].items`，含 `public_base_url` 的 `value`）；安全页 `web/app/(console)/security/page.tsx` 仅对 `owner`（`manage = isOwner(me.role)`）已调用 `useApi<SecuritySettings>("/api/admin/settings")`，但类型只声明了 `register_enabled` 等子集字段。
- 安全页当前用 `window.location.origin` 作为 `origin` 传给 `OAuthProvidersCard` 展示回调地址；`OAuthProviderDialog` 不展示回调地址，字段顺序为 标识 → 显示名称 → Client ID → Client Secret → GitHub 预设 → 端点 URL。
- 后端标识规则：1..64 个 `[a-z0-9_-]` 字符；前端提交时对标识做 `trim()`，目前仅本地校验非空，格式与唯一性由后端返回 400/409。
- `CopyButton`（`web/components/ui.tsx`）无可禁用属性；`web/lib/` 下纯函数 helper 配套同名 `.test.js`（bun test）。

## Goals / Non-Goals

**Goals:**

- 在新增/编辑提供方弹窗的标识字段下方、凭据字段之前展示与实际 `redirect_uri` 一致的回调地址，并支持实时更新与复制。
- 列表与弹窗共用同一份 `public_base_url` 状态和同一套地址/标识纯函数，消除浏览器 origin 与后端运行期设置不一致的偏差。
- 对标识格式、未配置公开地址、设置加载/失败状态给出明确且不误报的界面反馈。

**Non-Goals:**

- 不新增或修改后端接口、数据库迁移、OAuth 流程与 `oauth-identity` / `runtime-settings` 主规格。
- 不改变提供方保存的 step-up 流程、字段校验文案（除标识格式的本地实时提示）与 GitHub 预设语义。
- 不改造 `CopyButton` 公共组件，不触及其他页面的 `window.location.origin` 用法（如调试页）。

## Decisions

### 1. 复用 `/api/admin/settings` 读取 `public_base_url`

- 安全页将 `useApi<SecuritySettings>` 改为 `useApi<SystemSettings>`（同一接口响应已包含 `groups` 与 `deployment`，类型是其超集），从 `groups` 的全部 `items` 中按 `key === "public_base_url"` 取出字符串值；删除 `origin` state 及其 `window.location.origin` 副作用。
- 用判别联合归一化基础地址状态，供列表与弹窗共同消费：
  - `loading`：设置请求尚未完成；
  - `error`：设置请求失败（非 401 的失败；401 仍由 SWR 既有逻辑跳登录）；
  - `unconfigured`：设置已加载且 `public_base_url` 为空；
  - `configured`：设置已加载且非空，附带去除全部尾部 `/` 后的 origin。
- 只有 `configured` 展示回调地址；`unconfigured` 展示未配置提示与 `/settings#site` 链接；`loading`/`error` 展示中性占位（不展示「未配置」以免误报），且均不可复制。
- 备选：后端在 `/api/admin/oauth-providers` 返回完整 `callback_url` 或新增查询接口——需要改后端并增加接口，而地址完全可由运行期设置与标识推导，不采用；备选：继续用 `window.location.origin`——反向代理/独立域名下与真实 `redirect_uri` 不一致，正是本次要修的问题，不采用。

### 2. 新增纯函数 helper `web/lib/oauth.ts`

- `normalizePublicBaseUrl(value: string): string` / `oauthCallbackUrl(baseUrl: string, key: string): string`：对 base 执行 `trim()` 并按 `/\/+$/` 去除尾部斜杠后拼接 `/api/auth/oauth/${key}/callback`，镜像后端 `resolve_origin` + `redirect_uri` 规则。
- `validateOAuthKey(key: string): string | null`：对 `key.trim()` 校验；超过 64 字符返回「标识最多 64 个字符」，否则含 `[a-z0-9_-]` 以外字符返回「标识只能包含小写字母、数字、- 与 _」。顺序与后端一致（长度后字符集）；空串由调用方判定为未填写（返回 `null` 交由占位逻辑处理）。
- `oauthCallbackBaseState(settings)` 或在 `oauth.ts` 中提供一个把 `{ loading, error, data }` 归一化为上述判别联合的纯函数，便于单测覆盖 `loading` / `error` / `unconfigured` / `configured` 与尾斜杠归一化。
- 校验与回调地址预览均作用于 `form.key.trim()`，与现有保存提交值一致；但**不回写**输入框，保留用户原始输入（不自动转小写或过滤字符）。
- 配套 `web/lib/oauth.test.js`，沿用 `bun:test` 与既有 `lib/*.test.js` 风格，覆盖地址拼接、尾斜杠、标识字符集/长度/空串与状态归一化。
- 备选：把逻辑直接写在两个组件内——列表与弹窗会重复拼接与状态判断，且难以单测，不采用。

### 3. 弹窗字段与展示块

- 在 `oauth-provider-dialog.tsx` 中，紧接「标识」`Field` 之后插入只读「回调地址」展示块，位于「显示名称」与 Client ID 之前；组件新增接收基础地址状态 prop（与列表同源，由安全页传入）。
- 展示块按状态渲染：
  - `configured` 且标识非空且合法：等宽字体展示完整地址（长地址 `break-all` 换行）+ 现有 `CopyButton`；
  - 标识为空：占位「填写标识后生成回调地址」，不渲染复制按钮；
  - 标识格式/长度非法：不展示地址与复制按钮，并在标识字段下方以现有 `FieldError` 实时显示 `validateOAuthKey` 的提示；提交时同样阻止并写入 `errors.key`；
  - `unconfigured`：显示「尚未配置对外访问地址，请先在「系统设置 → 站点与访问」中填写「对外访问地址」」+ `next/link` 指向 `/settings#site`，不渲染复制按钮，但不影响保存按钮与提交流程；
  - `loading` / `error`：显示中性占位（如「正在读取对外访问地址…」/「无法读取对外访问地址配置」），不渲染复制按钮。
- 展示块下方始终显示引导文案「请先将回调地址填入提供方后台，再回填 Client ID 与 Client Secret」；编辑弹窗同样展示（标识禁用、地址固定）。GitHub 预设开关保持原位不动。
- 不扩展 `CopyButton`；不可复制时通过不渲染来禁用复制，避免改动公共组件。

### 4. 列表卡片同步

- `oauth-providers-card.tsx` 移除 `origin` prop，改接收与弹窗相同的基础地址状态；回调地址列按同一状态规则渲染（`configured` 显示地址 + `CopyButton`；`unconfigured` 显示提示 + `/settings#site` 链接；`loading`/`error` 显示中性占位）。
- 卡片描述文案改为「采用授权码模式；新增或编辑提供方时可直接复制回调地址填入平台后台」。

## Risks / Trade-offs

- [设置页修改 `public_base_url` 后安全页缓存未刷新] → `useApi` 不在聚焦时重验证；与现有注册开关等设置展示行为一致，刷新页面或重新进入安全页即更新。本次不新增轮询或页面聚焦重验证，避免扩大范围。
- [前端拼接规则与后端漂移] → 在 `web/lib/oauth.ts` 集中实现并用单测锁定 `/api/auth/oauth/{key}/callback` 与去尾斜杠行为；后端路径变化时同步修改该 helper。
- [`/api/admin/settings` 请求失败被误报为未配置] → 状态归一化区分 `error` 与 `unconfigured`，失败时只显示中性占位且不可复制。
- [标识前后空白导致预览与保存不一致] → 预览与校验统一使用 `trim()` 后的值，与提交值一致；输入框不回写，不违背「不自动改写输入」。

## Migration Plan

纯前端改动，无数据迁移与接口兼容影响；部署新静态产物即生效。回滚时还原对应前端提交即可，无持久化副作用。
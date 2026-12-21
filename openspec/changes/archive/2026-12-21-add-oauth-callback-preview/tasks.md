# Tasks

## 1. 回调地址纯函数与单测

- [x] 1.1 新增 `web/lib/oauth.ts`，实现 `normalizePublicBaseUrl` / `oauthCallbackUrl`（去除 base 尾部斜杠后拼接 `/api/auth/oauth/{key}/callback`）、`validateOAuthKey`（空串返回无错误，超 64 字符返回「标识最多 64 个字符」，含 `[a-z0-9_-]` 以外字符返回「标识只能包含小写字母、数字、- 与 _」）以及把 `/api/admin/settings` 请求状态归一化为 `loading` / `error` / `unconfigured` / `configured` 的纯函数；验证 `cd web && bun run typecheck` 通过。
- [x] 1.2 新增 `web/lib/oauth.test.js`，沿用 `bun:test` 覆盖尾斜杠归一化、回调地址拼接、标识空串/合法/非法字符/超长、以及设置加载中/请求失败/空值/非空值的状态归一化；验证 `cd web && bun run test` 全部通过。

## 2. 安全页接入 public_base_url 与列表展示

- [x] 2.1 在 `web/app/(console)/security/page.tsx` 把设置查询类型改为 `SystemSettings`，通过 `web/lib/oauth.ts` 归一化 `public_base_url` 基础地址状态并同时传给 `OAuthProvidersCard` 与 `OAuthProviderDialog`，移除基于 `window.location.origin` 的 `origin` state；验证 `cd web && bun run typecheck` 通过，且确认未新增网络请求（仍只调用既有 `/api/admin/settings`）。
- [x] 2.2 更新 `web/components/security/oauth-providers-card.tsx`：移除 `origin` prop 改收基础地址状态；回调地址列在 `configured` 展示地址与 `CopyButton`，`unconfigured` 展示「尚未配置对外访问地址，请先在「系统设置 → 站点与访问」中填写「对外访问地址」」与指向 `/settings#site` 的链接，`loading`/`error` 展示中性占位；卡片描述改为「采用授权码模式；新增或编辑提供方时可直接复制回调地址填入平台后台」；验证 `cd web && bun run typecheck` 通过。

## 3. 提供方弹窗回调地址展示

- [x] 3.1 更新 `web/components/security/oauth-provider-dialog.tsx`：接收基础地址状态 prop，在「标识」字段之后、显示名称与 Client ID 之前加入只读「回调地址」展示块与 `CopyButton`；`configured` 且标识合法时按 `form.key.trim()` 实时拼接并展示，标识为空显示「填写标识后生成回调地址」且不渲染复制按钮，`unconfigured` 显示未配置提示与 `/settings#site` 链接且不阻断保存，`loading`/`error` 显示中性占位；展示块下方始终显示「请先将回调地址填入提供方后台，再回填 Client ID 与 Client Secret」；验证 `cd web && bun run typecheck` 通过。
- [x] 3.2 在弹窗标识字段接入 `validateOAuthKey` 实时提示与提交校验：非法字符或超 64 字符时在标识字段下方以 `FieldError` 显示对应文案、阻止提交并写入 `errors.key`，且不自动改写输入框内容；保持 GitHub 预设开关位置与保存/step-up 流程不变；验证 `cd web && bun run test`、`cd web && bun run typecheck` 通过并核对非法标识无法提交。

## 4. 集成验证

- [x] 4.1 运行 `cd web && bun run test && bun run typecheck && bun run build`，确认单测、类型检查与静态导出构建全部通过。
- [x] 4.2 对照 `specs/frontend-console/spec.md` 逐条核对场景（弹窗位置与实时更新、复制按钮、标识空/非法/超长提示、公开地址与浏览器地址不一致时的回调地址、未配置提示与链接且可保存、加载占位、列表描述与引导文案），记录核对结果；无法实际联调时说明原因与剩余风险。
- [x] 4.3 检查 `git status --short` 与 `git diff --stat`，确认改动仅限前端相关文件，无后端接口、迁移或依赖变更。

## Workflow follow-up

- 归档变更后确认 `openspec/specs/frontend-console/spec.md` 已合入本次增量要求。
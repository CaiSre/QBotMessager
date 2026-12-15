# 机器人页展示信息优化实施计划

> **For agentic workers:** This plan is executed by the OpenSpec `apply`
> phase. Use `subagent-driven-development` whenever subagent support is
> available (the default); use `executing-plans` only as a fallback when
> the platform has no subagent support. Workspace setup is handled by
> apply (`using-git-worktrees`); do not assume a fixed worktree path.

**Goal:** 让机器人页的所属用户、默认接收方、认证状态与插件状态展示更准确、更易扫读，同时保持现有页面结构。

**Architecture:** 先由通道列表接口补充 `owner_name`，再用共用展示组件统一两张表的所属用户规则；最后在机器人表与通道表内做局部展示调整，不引入新路由、依赖或数据库迁移。

**Tech Stack:** Rust 2024、Actix Web 4、sqlx 0.9、Next.js 16、React 19、TypeScript、Tailwind v4。

**Spec:** `openspec/changes/improve-bot-page-content/specs/web-console/spec.md`；设计见 `openspec/changes/improve-bot-page-content/design.md`，任务分解见 `openspec/changes/improve-bot-page-content/tasks.md`。

## Global Constraints

- 只改本变更涉及的文件；不顺手调整格式、命名、依赖、CI 或文档。
- `GET /api/channels` 只增加 `owner_name` 字段，保持向后兼容；不新增路由、数据库迁移或运行时依赖。
- 所属用户规则：用户名优先；用户名为空时回退到邮箱 `@` 前部分；两者都为空时显示 `—`；邮箱只通过悬停提示展示。
- 普通空值显示 `—`；未配置项显示 `未设置`。
- 长 AppID、API 域名、默认群 openid 与 Webhook 地址必须单行截断，并通过 `title` 提供完整值。
- 删除独立的 `Token` 列；认证列正常显示 `签名` 或 `Token`，仅签名模式缺少密钥时显示红色 `签名（缺密钥）`。
- `plugin_available === false` 时显示 `插件不可用`；可用时不增加额外展示。
- 不重排页面结构，不增加通道数量角标、筛选、搜索或分页。
- 前端未配置测试框架，按项目约定使用 `bun run typecheck` 和人工核对作为最小验证，不新增测试依赖。
- 注释与提交说明使用中文；提交遵循 Conventional Commits。

## Review Focus

- 用户名为空、邮箱也为空时，所属用户单元格必须显示 `—`，不能出现空白。
- 签名模式但 `has_secret === false` 时，认证列必须使用红色异常标记。
- `plugin_available === false` 的通道必须显示 `插件不可用`，即使通道本身仍为启用状态。
- 超长 AppID、API 域名、默认群 openid 与 Webhook 地址不得撑破表格，悬停必须能看到完整值。
- 通道列表响应缺少 `owner_name` 或前端类型未同步时，类型检查或后端契约测试必须失败。

---

## Task 1: 后端通道所属用户契约

**Files:**
- Modify: `backend/src/api/admin.rs:1088-1163`
- Test: `backend/src/api/admin.rs:3127-3155`

**Interfaces:**
- Consumes: `queries::users::find_by_id(pool, owner_user_id)` 返回 `Option<User>`，其中 `User` 含 `email` 与 `name`。
- Produces: `ChannelView.owner_name: String`；`GET /api/channels` 的 JSON 增加 `owner_name` 字段。

- [ ] **Step 1: 写失败断言**

在 `bot_and_channel_views_match_frontend_contract` 的通道 `assert_fields` 期望数组中增加 `"owner_name"`，暂不修改 `ChannelView`。

```rust
&[
    "id",
    "owner_user_id",
    "owner_email",
    "owner_name",
    "hook_type",
    // ...
]
```

- [ ] **Step 2: 运行测试并确认失败**

Run: `cargo test --lib bot_and_channel_views_match_frontend_contract --all-features`
Expected: FAIL，实际字段集合缺少 `owner_name`。

- [ ] **Step 3: 实现字段与缓存**

在 `ChannelView` 增加 `owner_name: String`。把 `emails: HashMap<i64, String>` 改为 `owners: HashMap<i64, (String, String)>`，一次查询同时缓存邮箱和用户名：

```rust
let (owner_email, owner_name) = match owners.get(&bot.owner_user_id) {
    Some((email, name)) => (email.clone(), name.clone()),
    None => {
        let (email, name) = queries::users::find_by_id(&state.pool, bot.owner_user_id)
            .await?
            .map(|user| (user.email, user.name))
            .unwrap_or_default();
        owners.insert(bot.owner_user_id, (email.clone(), name.clone()));
        (email, name)
    }
};
```

在 `ChannelView` 构造处写入 `owner_name`。

- [ ] **Step 4: 补齐测试样本并运行通过**

在测试的 `ChannelView` 构造中增加 `owner_name: "owner".to_string()`，然后运行：

Run: `cargo test --lib bot_and_channel_views_match_frontend_contract --all-features`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add backend/src/api/admin.rs
git commit -m "feat(api): add owner name to channel list"
```

## Task 2: 通道集成测试断言

**Files:**
- Modify: `backend/tests/admin_it.rs:1110-1150`

**Interfaces:**
- Consumes: Task 1 提供的 `owner_name` 响应字段。
- Produces: 通道 CRUD 集成测试覆盖所属用户名与邮箱。

- [ ] **Step 1: 补充集成断言**

把测试中的 `let (_user, token) = make_user(...)` 改为 `let (user, token) = ...`，在通道列表断言处增加：

```rust
assert_eq!(item["owner_email"], json!(user.email));
assert_eq!(item["owner_name"], json!(user.name));
```

- [ ] **Step 2: 运行测试**

Run: `MYSQL_URL='mysql://user:password@<容器IP>:3306/qbot_test_admin' cargo test --test admin_it channel_crud_rotate_and_secret --all-features`
Expected: PASS。数据库不可用时记录未执行原因，不修改测试来跳过断言。

- [ ] **Step 3: 提交**

```bash
git add backend/tests/admin_it.rs
git commit -m "test(api): assert channel owner fields"
```

## Task 3: 前端类型与共用所属用户组件

**Files:**
- Modify: `web/lib/types.ts:80-93`
- Create: `web/components/bots/owner-cell.tsx`

**Interfaces:**
- Consumes: `Channel.owner_name` 与 `Channel.owner_email`；`BotProfile.owner_name` 与 `BotProfile.owner_email`。
- Produces: `OwnerCell({ name, email }: { name: string; email: string })`，供两张表复用。

- [ ] **Step 1: 同步 Channel 类型**

在 `Channel` 中增加：

```ts
owner_name: string;
```

- [ ] **Step 2: 创建 OwnerCell**

实现用户名优先、邮箱悬停、空值回退：

```tsx
export function OwnerCell({ name, email }: { name: string; email: string }) {
  const trimmedName = name.trim();
  const trimmedEmail = email.trim();
  const primary = trimmedName || trimmedEmail.split("@")[0] || "—";

  return (
    <span className="text-sm" title={trimmedEmail || undefined}>
      {primary}
    </span>
  );
}
```

- [ ] **Step 3: 运行类型检查**

Run: `cd web && bun run typecheck`
Expected: PASS。

- [ ] **Step 4: 提交**

```bash
git add web/lib/types.ts web/components/bots/owner-cell.tsx
git commit -m "feat(web): add shared owner display cell"
```

## Task 4: 机器人表展示调整

**Files:**
- Modify: `web/components/bots/bots-card.tsx:76-110`

**Interfaces:**
- Consumes: `OwnerCell`、`BotProfile.owner_name`、`BotProfile.owner_email`。
- Produces: 机器人表的所属用户、默认接收方与长文本展示符合规格。

- [ ] **Step 1: 替换所属用户单元格**

导入 `OwnerCell`，将原来的 `bot.owner_name` 文本替换为：

```tsx
<OwnerCell name={bot.owner_name} email={bot.owner_email} />
```

- [ ] **Step 2: 补充长文本悬停**

为 AppID、API 域名与默认群展示增加 `title`，并保留 `truncate`：

```tsx
<span className="block max-w-32 truncate text-sm" title={bot.qq_appid}>
  {bot.qq_appid || "—"}
</span>
```

API 域名使用相同方式，`title={bot.qq_host}`。

- [ ] **Step 3: 调整默认接收方**

按优先级展示：

```tsx
{bot.default_group_openid ? (
  <span className="block max-w-44 truncate text-sm" title={bot.default_group_openid}>
    默认群
  </span>
) : Array.isArray(bot.default_openids) && bot.default_openids.length > 0 ? (
  <span className="text-sm">{bot.default_openids.length} 个默认用户</span>
) : (
  <span className="text-sm text-muted-foreground">未设置</span>
)}
```

- [ ] **Step 4: 运行类型检查**

Run: `cd web && bun run typecheck`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add web/components/bots/bots-card.tsx
git commit -m "feat(web): clarify bot table display"
```

## Task 5: 通道表展示调整

**Files:**
- Modify: `web/components/bots/channels-card.tsx:81-137`

**Interfaces:**
- Consumes: `OwnerCell`、`Channel.owner_name`、`Channel.has_secret`、`Channel.plugin_available`。
- Produces: 通道表删除 Token 列，认证、插件、所属用户与空值展示符合规格。

- [ ] **Step 1: 删除独立 Token 列**

删除表头 `<TableHead>Token</TableHead>` 与对应的单元格。

- [ ] **Step 2: 调整认证列**

按 `auth_mode` 与 `has_secret` 展示：

```tsx
const missingSecret = channel.auth_mode === "signature" && !channel.has_secret;

<Badge
  variant={
    missingSecret
      ? "destructive"
      : channel.auth_mode === "signature"
        ? "outline"
        : "secondary"
  }
>
  {missingSecret
    ? "签名（缺密钥）"
    : channel.auth_mode === "signature"
      ? "签名"
      : "Token"}
</Badge>
```

- [ ] **Step 3: 增加插件不可用标记**

钩子类型单元格改为：

```tsx
<TableCell>
  <div className="flex items-center gap-1">
    <span>{hookLabel(channel.hook_type)}</span>
    {!channel.plugin_available ? (
      <Badge
        variant="destructive"
        title="当前服务未注册该插件，通道无法接收新请求"
      >
        插件不可用
      </Badge>
    ) : null}
  </div>
</TableCell>
```

- [ ] **Step 4: 替换所属用户单元格**

将 `channel.owner_email` 替换为：

```tsx
<OwnerCell name={channel.owner_name} email={channel.owner_email} />
```

- [ ] **Step 5: 运行类型检查**

Run: `cd web && bun run typecheck`
Expected: PASS。

- [ ] **Step 6: 提交**

```bash
git add web/components/bots/channels-card.tsx
git commit -m "feat(web): clarify channel table display"
```

## Task 6: 全量验证与差异检查

**Files:**
- Verify: `backend/src/api/admin.rs`
- Verify: `backend/tests/admin_it.rs`
- Verify: `web/lib/types.ts`
- Verify: `web/components/bots/owner-cell.tsx`
- Verify: `web/components/bots/bots-card.tsx`
- Verify: `web/components/bots/channels-card.tsx`

**Interfaces:**
- Consumes: Task 1-5 的全部改动。
- Produces: 可交付的验证记录。

- [ ] **Step 1: 前端类型检查**

Run: `cd web && bun run typecheck`
Expected: PASS，无 TypeScript 错误。

- [ ] **Step 2: 后端格式检查**

Run: `cargo fmt --all --check`
Expected: PASS。

- [ ] **Step 3: 后端静态检查**

Run: `cargo clippy --all-targets --all-features -- -D warnings`
Expected: PASS，无 warning。

- [ ] **Step 4: 后端单元测试**

Run: `cargo test --lib --all-features`
Expected: PASS。

- [ ] **Step 5: 集成测试**

Run: `MYSQL_URL='mysql://user:password@<容器IP>:3306/qbot_test_admin' cargo test --test admin_it channel_crud_rotate_and_secret --all-features`
Expected: PASS；数据库不可用时记录原因与未覆盖范围。

- [ ] **Step 6: 检查差异**

Run: `git diff --check && git diff --stat`
Expected: 无空白错误；改动仅限本计划列出的文件。若验证中发现需要修正的问题，修复后提交：

```bash
git add <修正文件>
git commit -m "fix(web): address bot page display verification"
```

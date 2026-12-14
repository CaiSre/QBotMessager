# Superspec 模式

将 OpenSpec 的产物治理工作流与 Superpowers 的执行技能集成为统一的单一工作流。

本模式面向需要完整规范与审计轨迹的行为变更，不要求所有改动都走六阶段流程。探索性 spike、bounded 小修，以及纯 bug fix / 测试 / 构建 / 文档调整，应优先使用 Superpowers 的直接流程或 `spec-driven`；边界见 [根 README 的适用边界](../../../README.md#适用边界)。

## 兼容性

本模式面向 **OpenSpec 2.4.x** 与 **Superpowers 7.1.x**。OpenSpec 2.0 移除了 `/opsx:*` 命令文件，因此当前流程使用 `openspec-*` 技能。Superpowers 6.x 可能仍能运行，但当前支持与验证基线是 7.1.x；7.1.x 的执行器从 `main`/`master` 启动时会自动创建分支，并包含更安全的工作树清理逻辑。

- Codex：`$openspec-propose`、`$openspec-continue-change`、`$openspec-apply-change`、`$openspec-verify-change`、`$openspec-archive-change`
- Claude Code：`/openspec-propose`、`/openspec-continue-change`、`/openspec-apply-change`、`/openspec-verify-change`、`/openspec-archive-change`

下面的 Superpowers 技能名称省略了运行环境命名空间。Claude Code 使用 `superpowers:<skill>`；Codex 使用 Skills 选择器或 `$<skill-name>`。工作树路径与分支名取决于运行环境；`apply.md` 记录实际值。

## 本模式解决什么问题

OpenSpec 管理“做什么”（proposal → specs → design → tasks），Superpowers 管理“怎么做”（brainstorming、writing-plans、subagent-driven-development）。两者各自都很出色，但在实际开发中交替使用时会出现三个结构性问题：

1. **输出重复** — 头脑风暴会在 Superpowers 目录（`docs/superpowers/specs/`）中生成设计文档，而 OpenSpec 又在变更目录中写入 proposal/design，内容高度重叠。
2. **任务碎片化** — OpenSpec 的 `tasks.md`（粗粒度复选框）与 Superpowers 的计划（TDD 微步骤）描述相同的工作，但格式、位置与状态跟踪彼此独立。
3. **人工编排** — 用户必须自行决定“现在该用哪个技能”；两个系统之间没有自动交接。

### 为什么使用自定义模式而不是修改现有技能

曾考虑过两个替代方案：

- **向 config.yaml 添加自定义字段**（例如 `skill_bindings`）：OpenSpec CLI 不识别这些字段——没有验证、没有可发现性，而且需要修改多个 SKILL.md 文件才能读取它们。
- **直接修改 opsx 技能文件**：侵入性很强，影响所有变更，并且会在 SKILL.md 升级时被覆盖。

自定义模式利用 OpenSpec **原生支持的项目级模式机制**：
- CLI 会验证模式结构
- `openspec schemas` 会自动列出它
- 每个变更可以独立选择模式（`--schema spec-driven` 或 `--schema superspec`）
- 不修改任何现有 SKILL.md 或命令文件

---

## 工作流概览

```text
brainstorm ──→ proposal ──→ specs ──→ tasks ──→ plan ──→ apply ──→ verify ──→ finalize
                  │                     ↑
                  └──→ design ──────────┘
```

与 `spec-driven` 的差异：

| | spec-driven | superspec (v4) |
|---|---|---|
| 起点 | proposal（手动编写） | **brainstorm**（调用头脑风暴技能） |
| 终点 | tasks（粗粒度） | **finalize**（git 侧收尾：合并工作树 → 功能分支 + 推送分支 + 如果存在 PR，发布代码评审者入门评论；随后作为 CLI 步骤归档） |
| apply 需要 | tasks | **plan** |
| apply 方式 | 标准逐任务 | **工作树 + 子代理驱动开发** |
| 额外产物 | — | brainstorm、design、plan、apply（回执）、**finalize（回执）** |
| verify 需要 | tasks | **apply**（v2——v1 中为 plan） |
| finalize 需要 | — | **verify**（v3） |

---

## 集成的 Superpowers 技能

| 模式阶段 | 调用的 Superpowers 技能 | 触发方式 |
|------------|------------------------|---------|
| brainstorm 产物 | `brainstorming` | 产物指令 |
| plan 产物 | `writing-plans` | 产物指令 |
| apply 阶段 | `using-git-worktrees` | apply 指令 |
| apply 阶段 | `subagent-driven-development` | apply 指令 |
| finalize 产物 | `finishing-a-development-branch` | **仅手动逃生通道（v4）**——git 侧收尾由模式直接执行 |

所有集成都通过 schema.yaml 的 `instruction` 字段实现——通过运行环境原生的技能机制，指示 AI 在适当时机调用相应技能。不修改任何 Superpowers 技能文件。

### 交接边界

Superpowers 的若干技能带有自己的“下一步”交接。SuperSpec 必须有意识地切断这些默认终态，否则会绕过 OpenSpec 产物或重复执行 git 收尾：

| 技能 | 官方默认下一步 | SuperSpec 的边界 |
|---|---|---|
| `brainstorming` | architectural 路径末尾调用 `writing-plans` | 写入 `brainstorm.md` / `design.md` 后返回，先创建 proposal、specs、tasks |
| `writing-plans` | 提供 subagent-driven / inline 执行选择 | 写入 `plan.md` 后返回；实现由独立的 `apply` 产物进入 |
| `subagent-driven-development` / `executing-plans` | 最终评审后调用 `finishing-a-development-branch` | 最终评审后返回 apply 写回执；`finalize` 独占合并、推送与清理 |

### 输出重定向

Superpowers 技能有默认输出路径（例如头脑风暴写入 `docs/superpowers/specs/`）。在本模式中，产物指令包含重定向指令，告诉被调用的技能将输出写入变更目录：

- brainstorming → `openspec/changes/<name>/brainstorm.md`（+ 可选的 `design.md`）
- writing-plans → `openspec/changes/<name>/plan.md`

这通过上下文注入（调用技能时附加指令）实现，而不是修改技能代码。

---

## 用法

### 快速流程（推荐，Codex 语法）
```text
$openspec-ff-change my-feature   # brainstorm + proposal + specs + tasks + plan (+ design if needed)
$openspec-apply-change           # worktree + subagent-driven-development (writes apply.md)
$openspec-verify-change          # 官方 3 维报告 + SuperSpec 项目门禁（由代理写入 verify.md；需要 apply.md）
$openspec-continue-change        # → finalize (git-side closeout; writes finalize.md)
$openspec-archive-change         # sync delta specs + archive change dir
```

### 分步流程（推荐）
```text
# Create the change and use the skills in order
# (Codex syntax shown; Claude Code uses /openspec-*).
$openspec-new-change my-feature   # → creates the change, shows brainstorm instructions
$openspec-continue-change   # → brainstorm (interactive conversation)
$openspec-continue-change   # → proposal
$openspec-continue-change   # → design (brief if no technical decisions)
$openspec-continue-change   # → specs
$openspec-continue-change   # → tasks
$openspec-continue-change   # → plan
$openspec-apply-change      # writes apply.md
$openspec-verify-change     # 官方 3 维报告；由代理写入 verify.md（需要 apply.md）
$openspec-continue-change   # → finalize
$openspec-archive-change    # sync delta specs + archive change dir
```

### 切回 spec-driven
```bash
# Use a different schema for a single change
openspec new change my-simple-fix --schema spec-driven

# Or change the project default
# openspec/config.yaml: schema: spec-driven
```

`openspec-*` 名称是技能，不是 shell 可执行文件。它们的 CLI 等价命令为：
创建时使用 `openspec new change <name> --schema superspec`，
产物指引使用 `openspec instructions <artifact> --change <name>`，
归档使用 `openspec archive <name>`。

---

## 设计决策日志

> 历史说明：下面的设计日志早于 OpenSpec 2.0。对 `/opsx:*` 的引用描述的是旧命令名；如今请使用 `openspec-*` 技能。

### 为什么 brainstorm 是产物而不是钩子

头脑风暴是需要用户参与的交互式多轮对话。将其作为第一个产物而不是模式级钩子有两个好处：
1. **可跳过** — 如果用户已经知道要构建什么，可以直接创建 brainstorm.md，而无需调用技能
2. **可跟踪** — `openspec status` 可以显示 brainstorm 是否完成，后续产物之间也有明确的依赖关系

### 为什么 plan 与 tasks 分开

`tasks.md` 包含粗粒度复选框（“Add PdfServiceTest”），而 `plan.md` 包含微步骤（“Create test skeleton → Write downloadPdf test → Run → Commit”）。两者在粒度与目的上不同：
- `tasks.md` → 跟踪整体进度（apply 阶段的 `tracks` 字段会解析复选框）
- `plan.md` → 指导子代理逐步实现（执行器的输入）

apply 阶段需要 `plan` 而不是 `tasks`，因为执行器需要微步骤才能有效工作。不过，`tracks: tasks.md` 确保进度仍通过粗粒度复选框跟踪。

### 为什么 apply 既是产物又是阶段块（v2）

OpenSpec CLI 严格根据 `artifacts:` 列表构建 DAG，而 `ApplyPhase` 的 zod 模式没有 `generates` 字段——因此 apply 阶段本身无法标记自己完成，也无法被另一个产物的 `requires` 引用。在 v1 中，这表现为 `verify.requires: [plan]` 加上一条内联注释：“实际上 verify 需要 apply，但模式无法这样表达。”代理可以预见地在 apply 之前就运行 verify。

v2 通过两次表示 apply 来解决这个问题：一个真实产物（`generates: apply.md`、`requires: [plan]`），使 `verify.requires: [apply]` 名副其实；*以及*现有的顶层 `apply:` 块，使 `openspec-apply-change` 行为保持不变（处理器读取 `schema.apply.instruction`，不会看到产物的指令）。为避免漂移，标准正文位于 `apply:` 块中；apply 产物的指令只是一个简短重定向。

### 为什么 finalize 是 DAG 产物（v3）

在 v2 中，verify 之后的 git 收尾（创建 PR / 合并 / 清理工作树）只存在于 apply: 块的第 5 步——刚刚运行完 `openspec-verify-change` 的代理通常不会重新阅读那里。verify 产物的 PASS 条目只说“继续”，没有指明下一个调用点，因此代理经常直接跳到 `openspec-archive-change`，完全跳过 `superpowers:finishing-a-development-branch`。

v3 将 `finalize` 提升为真正的 DAG 产物（`generates: finalize.md`、`requires: [verify]`）。verify 完成后，`openspec-continue-change` 会呈现其指令，该指令调用 `superpowers:finishing-a-development-branch` 并记录结果。推荐的回顾指引从 apply: 块（那里位置不当——apply 以 verify 结束）移到 finalize 的指令中，作为归档前的活动更合适。`openspec-archive-change` 不变；它在 finalize 之后运行，并在 `docs/workflow-details.md` 阶段 6 中以标准的“归档先于合并”黄金路径记录。

### 为什么我们拥有 git 侧收尾逻辑而不是调用技能（v4）

v3 的 finalize 产物调用 `superpowers:finishing-a-development-branch`，并让其选项菜单驱动收尾（当时文档按 4 个选项描述；当前官方技能只呈现 3 个标准选项，丢弃仅在用户明确要求时执行）。实践中，这对任何使用标准 Superspec PR 预评审工作流的团队都产生了两种失败模式：

1. **finalize.md 落在 PR 分支之外。** 技能在写入 finalize.md 之前运行了选项 2（推送 + 创建 PR）；随后代理从它所在的任意 CWD（通常是主检出中的用户功能分支）写入 finalize.md。从工作树分支创建的 PR 不包含 finalize.md。
2. **远程出现两个相关分支。** 用户的功能分支（带有产物与预评审 PR）被孤立，而技能从工作树分支打开了新 PR。

该技能检测/确认的 base branch 通常是 `main`；其“功能分支”是工作树分支。两者都不符合 Superspec 的“将工作树合并到用户的功能分支，然后推送”的意图。曾尝试从模式指令覆盖技能的解释，但被认为过于脆弱。

v4 的解决方式：模式直接执行 git 侧收尾（合并工作树 → 功能分支 → 推送 → 如果存在 PR 则发布代码评审者评论）。有两个很小的部分借用自该技能，并附有明确归属与文档化的重建方法——工作树清理来源校验，以及“测试验证 → 合并 → 测试验证 → 清理”的结构模式。由模式执行的收尾能干净地处理“存在规范预评审 PR”和“尚无 PR”两种情况——存在 PR 时，推送会更新它，评论子程序会发布；不存在 PR 时，推送会创建远程分支，评论子程序会自行跳过。对于真正偏离标准的流程（单人合并到 base branch、通过技能创建全新 PR、保持原样），该技能仍是首选的手动逃生通道；丢弃仅在用户明确要求时执行。

### 回退策略

如果 Superpowers 技能不可用（未安装、版本不兼容等），每条指令都包含回退路径：
- brainstorm → 手动编写 brainstorm.md
- plan → 手动编写 plan.md
- apply → 标准逐任务手动实现
- finalize → 手动执行 git 操作（合并 / 推送 / 打开 PR / 评论），并根据 templates/finalize.md 直接编写 finalize.md

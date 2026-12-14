# OpenSpec × Superpowers Integration Guide

> This document explains how the `superspec` schema integrates OpenSpec's artifact governance workflow with Superpowers' execution skills into a single workflow. It serves as a reference table for new member onboarding, change reviews, and as required reading before modifying the schema.
>
> Corresponding schema version: `superspec` v4
>
> **Compatibility (OpenSpec 2.4.x / Superpowers 7.1.x):** OpenSpec 2.0 removed
> `/opsx:*` commands; current flows use the `openspec-*` skills. Skill names
> below omit the harness namespace: Claude Code uses `superpowers:<skill>`,
> while Codex uses the Skills picker or `$<skill-name>`. Worktree paths and
> branch names are harness-dependent; use the values recorded in `apply.md`.

---

## 1. The Nature of the Integration: What Goes Where

OpenSpec handles **"WHAT"** — governance, validation, and archival of markdown artifacts like proposal / specs / design / tasks.
Superpowers handles **"HOW"** — execution skills such as brainstorming conversations, TDD discipline, subagent dispatch, code review, etc.

The two are integrated through a custom schema [schema.yaml](./schema.yaml). The integration is not at the code level — instead, OpenSpec artifact instructions direct the agent to invoke the named skill through the harness's native skill mechanism. **No Superpowers skill files are modified**, nor is the OpenSpec CLI — the integration is purely at the instruction layer.

---

## 2. Overview of the 7 Superpowers Touch Points

| # | Superpowers skill | Where it hooks in | Trigger method |
|---|---|---|---|
| 1 | `brainstorming` | `brainstorm` artifact instruction | Direct |
| 2 | `writing-plans` | `plan` artifact instruction | Direct |
| 3 | `using-git-worktrees` | apply step 1 | Direct |
| 4 | `subagent-driven-development` | apply step 2a | Direct |
| 5 | `test-driven-development` | (auto-triggered inside #4) | **Transitive** |
| 6 | `requesting-code-review` | whole-branch final review | **Final review** |
| 7 | `finishing-a-development-branch` | Manual escape hatch only — the git-side closeout is executed by the schema directly (v4) | **Fallback** |

There is also one **fallback**:

- `executing-plans` (apply step 2b) — only used when the current platform lacks subagent support (for example, a constrained session with no Task/subagent tool). Claude Code, Codex CLI/App with multi-agent enabled, GitHub Copilot CLI, Gemini CLI, and similar harnesses should use `subagent-driven-development` instead.

SuperSpec also suppresses three default Superpowers handoffs so they cannot bypass OpenSpec's artifacts or duplicate git closeout: `brainstorming` must not call `writing-plans`; `writing-plans` must not start execution; and `subagent-driven-development` / `executing-plans` must not call `finishing-a-development-branch`. The next OpenSpec artifact owns each transition.

---

## 3. Artifact DAG (with Superpowers Injection Points)

```text
┌──────────────┐
│  brainstorm  │ ◄── superpowers:brainstorming
│  (root)      │     (2-3 approaches + Alternatives Considered)
└──────┬───────┘
       │
       ├──► ┌──────────┐
       │    │ proposal │    Why (50-1000 chars) / What Changes / Capabilities
       │    └────┬─────┘
       │         │
       │         ▼
       │    ┌──────────────────┐
       │    │ specs/**/*.md    │    ADDED / MODIFIED / REMOVED / RENAMED
       │    │ (delta specs)    │    Each requirement includes SHALL/MUST + scenario
       │    └────┬─────────────┘
       │         │
       │         ▼
       │    ┌──────────┐
       │    │  tasks   │    Coarse-grained checkboxes (tracking vehicle for apply)
       │    └────┬─────┘
       │         │
       │         ▼
       │    ┌──────────┐
       │    │  plan    │ ◄── superpowers:writing-plans
       │    └────┬─────┘     (2-5 minute micro-steps)
       │         │
       │         ▼
       │    ┌──────────┐
       │    │  apply   │ ◄── superpowers:using-git-worktrees
       │    │ (DAG +   │ ◄── superpowers:subagent-driven-development
       │    │  apply:  │         ├── superpowers:test-driven-development (transitive)
       │    │  phase)  │         └── superpowers:requesting-code-review (transitive)
       │    │ writes   │
       │    │ apply.md │
       │    └────┬─────┘
       │         │
       ▼         ▼
    ┌──────────┐ ┌──────────┐
    │  design  │ │  verify  │ ◄── openspec-verify-change (3-dimension advisory report)
    │ (leaf)   │ └────┬─────┘
    └──────────┘      │
                      ▼
                  ┌──────────┐
                  │ finalize │ ◄── schema-executed git-side closeout (v4)
                  │          │     writes finalize.md + optionally manages PR
                  └──────────┘
                      │
                      ▼
              openspec-archive-change  (not in DAG; OpenSpec skill/CLI)
```

**Key points**:

- `design` is a **leaf beside the main chain**, not a dependency of `tasks` (`tasks.requires: [specs]`). `openspec-continue-change` still visits it after `proposal`, so write a short note when there are no non-trivial technical decisions; `openspec-ff-change` may omit it because it is outside the apply dependency closure.
- `apply` is a **real DAG node** as of schema v2. It generates `apply.md` (a minimal receipt — iteration counter, worktree, branch, commit range, task counts) so the DAG can honestly express "verify depends on apply having run." The canonical `openspec-apply-change` instruction body still lives in the top-level `apply:` phase block; the apply artifact's own instruction is a short redirect to avoid drift.
- `verify` requires `apply` (was `plan` in v1). The OpenSpec CLI will refuse to surface verify as a `ready` artifact until `apply.md` exists.
- `finalize` is a **real DAG node** as of schema v3. It generates `finalize.md` (a minimal git-closeout receipt: outcome, PR URL, final branch state) and requires `verify`. `openspec-continue-change` surfaces finalize's instruction after verify completes. As of schema v4 (see §4 Step 4 and §6 Design Choice #6), that instruction executes the git-side closeout directly (merge worktree → feature branch, push the branch — updating an existing spec pre-review PR if one exists, or creating a remote branch otherwise — and post a code-reviewer comment when a PR is present); `superpowers:finishing-a-development-branch` is retained as a manual escape hatch only. `openspec-archive-change` is the lifecycle close that follows finalize and is not in the DAG.
- The convergence loop (apply → verify → loop back on code-fixable FAILs, capped at 5 iterations) is documented in `docs/workflow-details.md`. The schema enforces the file-existence dependency; the iteration decision is made by the agent or by a future loop-runner command (not in scope for the current v4 schema).

---

## 4. Complete Development Workflow (Lifecycle of a Single Change)

### Step 0: Decide Whether to Use the Change Process

Ask yourself: is this a behavioral change?

| Type | Requires a change? | Which schema |
|---|---|---|
| New feature / new capability | Yes | `superspec` |
| Breaking change | Yes | `superspec` |
| Architecture change | Yes | `superspec` |
| Exploratory spike / unknown direction | No | Superpowers brainstorming only |
| Small bounded change showable in one message | No | Superpowers direct flow, or `spec-driven` |
| Bug fix (restoring original behavior) | No | Direct PR |
| Adding/backfilling tests | No | Direct PR |
| Build tool tweaks (linter rules, coverage thresholds, etc.) | No | Direct PR |
| Non-breaking dependency upgrades | No | Direct PR |
| Documentation updates | No | Direct PR |
| Pure refactor / tooling / docs with no behavior change | No | Direct PR, or `spec-driven` with `skip_specs: true` if an OpenSpec record is wanted |

SuperSpec intentionally takes Superpowers brainstorming's architectural path rather than its spike or bounded path. Use the lighter path when the change does not justify a governed spec and audit trail. OpenSpec's lightweight-change guidance is at [Concepts](https://github.com/Fission-AI/OpenSpec/blob/main/docs/concepts.md); the full artifact contract for the default schema is at [spec-driven](https://openspec.dev/docs/schemas/spec-driven).

---

### Step 1: Create a Change + Enter Brainstorming

```bash
openspec new change my-feature --schema superspec
# → Creates openspec/changes/my-feature/ empty directory + .openspec.yaml
# → Prints the next step (brainstorm)
```

Then invoke the `openspec-continue-change` skill (Codex `$openspec-continue-change`, Claude Code `/openspec-continue-change`):

```text
$openspec-continue-change
# → Triggers the brainstorm artifact
# → Instruction says to invoke the brainstorming skill
# → Enters multi-turn interactive conversation: context exploration → clarify questions → 2-3 approaches + trade-offs → approve design
# → After conversation ends, writes brainstorm.md (with Alternatives Considered)
# → If design artifacts were produced, simultaneously writes design.md (pre-populated)
```

**Key**: This step is the alignment ceremony for the entire workflow. All subsequent proposal / specs are distilled from brainstorm.md. Use the brainstorming skill's architectural path, redirect its design output into the change directory, and stop before its default `writing-plans` handoff. `proposal`, `specs`, and `tasks` must run before SuperSpec invokes `writing-plans` at the plan artifact.

---

### Step 2: Sequentially Produce proposal → design → specs → tasks → plan

You can invoke the `openspec-continue-change` skill step by step (with human review opportunity at each step), or the `openspec-ff-change` skill to fill in all remaining artifacts at once.

| Step | Output | Key rules |
|---|---|---|
| 2a | `proposal.md` | Why section 50-1000 chars; inspect `openspec list --specs` before listing new/modified capabilities; zero-delta changes require `skip_specs: true` |
| 2b | `design.md` | Brief when no non-trivial technical decisions; brainstorm may have already pre-populated it |
| 2c | `specs/<capability-path>/spec.md` | 4 delta types (ADDED / MODIFIED / REMOVED / RENAMED); each requirement includes SHALL/MUST + `#### Scenario:`; new capabilities start with `## Purpose` (50+ chars); path segments use kebab-case and preserve the project's existing layout |
| 2d | `tasks.md` | Coarse-grained checkboxes (`- [ ] X.Y description`), tracked during apply |
| 2e | `plan.md` | The `openspec-continue-change` skill invokes `writing-plans`, breaking tasks into 2-5 minute micro-steps; stop before its Execution Handoff |

After completion, run:

```bash
openspec validate --all --json
# → Run manually here (and in CI/pre-commit if the project configures it)
```

---

### Step 3: Apply (Implementation Phase)

```bash
# Invoke the openspec-apply-change skill (Codex syntax)
$openspec-apply-change

# CLI equivalent for the phase instruction body
openspec instructions apply --change my-feature --json
```

This triggers the steps in [schema.yaml](./schema.yaml) `apply.instruction`:

#### 3-0. Pre-flight — Commit change artifacts to the current branch first

Before creating the worktree, confirm that `openspec/changes/<name>/` is committed on the current branch. If `git status --porcelain openspec/changes/<name>/` is non-empty (untracked, modified, or staged entries), **commit only that change directory** (do not use `git add -A`) as `docs(openspec): scaffold <name> change`. Use a path-limited commit (`git commit -m "..." -- openspec/changes/<name>/`) so unrelated files already in the index are not swept in.

**Why this step is needed**: The worktree branches off from the current branch; if the change directory still has uncommitted or untracked content, merging the worktree back into the feature branch can fail with an "untracked files would be overwritten by merge" error or conflict with the uncommitted edits. This step separates "planning phase artifacts" and "implementation phase artifacts" into two commits, ensuring the feature branch never has a drifting uncommitted copy.

#### 3-1. Workspace — Invoke `using-git-worktrees`

- Detects whether the agent is already in an isolated workspace
- May ask for consent before creating a worktree
- Prefers the harness's native worktree mechanism when available
- Records the actual worktree path, branch, and ownership in `apply.md`
- Runs project setup and confirms a clean test baseline

#### 3-2. Executor — Invoke `subagent-driven-development` (2a default path)

- Main agent reads plan.md, dispatches a **fresh subagent** for each micro-task
- Each subagent automatically:
  - **Enforces TDD** (`test-driven-development` triggered transitively)
    - Write a failing test first
    - Watch it fail
    - Write the minimum code to make it pass
    - No test before production code? Delete and redo
  - **Per-task review** by the subagent-driven-development task reviewer
    - Spec compliance review (does it satisfy the task's requirements?)
    - Code quality review (any smells?)
    - Critical issues block progress
- Updates `tasks.md` checkboxes as coarse tasks complete
- After all tasks finish, runs a whole-branch final review with `requesting-code-review`
- Stops before the skill's `finishing-a-development-branch` handoff and returns to apply

> **2b fallback**: Only use `executing-plans` when the current platform lacks subagent support. The skill still requires `test-driven-development` and runs a whole-branch final review, but it does not give each task a fresh subagent or a per-task reviewer. Confirm both disciplines actually happened, then stop it before `finishing-a-development-branch`; finalize owns closeout.

#### 3-3. Receipt — Write `apply.md`

Before invoking verify, the executor writes a minimal `apply.md` receipt per `openspec/schemas/superspec/templates/apply.md`: change name, iteration counter (1 on first apply, incremented on re-entry), applied-at timestamp, executor identity, actual worktree path, worktree ownership, branch, commit range, and `X of Y` tasks completed. This is the v2 DAG artifact that satisfies `verify.requires: [apply]`. If `apply.md` already exists in the change directory, read its `Iteration:` field, increment by one, and overwrite the file. Commit the receipt and the final `tasks.md` state on the implementation branch with a path-limited commit so finalize can merge them cleanly.

#### 3-4. Verification — Invoke `openspec-verify-change` (record the report in `verify.md`)

`openspec-verify-change` is **report-only and advisory**: it creates no files and does not archive. The agent records its report in `verify.md`, then adds the SuperSpec project gates.

Official report dimensions:

1. **Completeness** — task completion and spec coverage
2. **Correctness** — requirement implementation mapping and scenario coverage
3. **Coherence** — design adherence and code pattern consistency

Each dimension can produce CRITICAL / WARNING / SUGGESTION issues. Checks the schema does not define, or artifacts intentionally skipped, are `Not applicable`. Applicable checks with missing or unusable evidence are `Not verified`. `Not applicable` is excluded from the readiness assessment; `Not verified` or a partially verified check is never a pass. For a removal/rename-only change, Requirement Implementation Mapping and Scenario Coverage are `Not applicable`, not `Not verified`. If only task evidence is available, verify task completion only and mark the remaining applicable checks `Not verified` with the reason "Only task evidence available". If any applicable check is `Not verified`, do not claim the change is ready for archive; the user must explicitly accept each gap.

Official verification is advisory and does not replace archive's own checks and user confirmation. SuperSpec's stricter rule — no CRITICAL and no unaccepted `Not verified` — is a project discipline for entering finalize; archive still validates the change, checks task completion, and asks for any required confirmation.

SuperSpec project gates (record in `verify.md`):

1. **Structural validation**: `openspec validate --all --json` all PASS
2. **Task completion**: All `- [ ]` in `tasks.md` changed to `- [x]` (cross-check official Completeness)
3. **Delta spec archive readiness**: delta specs are parseable, and MODIFIED / RENAMED entries match an existing baseline. Do not require pre-sync; archive performs the sync.
4. **Design / specs coherence**: design decisions and spec requirements are consistent (cross-check official Coherence; non-blocking warning)
5. **Implementation signal**: No unstaged files in the worktree; commits exist on the worktree branch

If any gate fails, go back to the corresponding artifact, fix it, and re-run verify. The schema maps the official assessment to `PASS`, `PASS WITH WARNINGS`, `KNOWN GAPS`, or `FAIL` for the convergence loop.

After writing `verify.md`, commit it on the implementation branch (the worktree branch recorded in `apply.md`, or the current feature branch when apply recorded `Worktree: in place`) with a path-limited commit. Finalize expects `apply.md`, the final `tasks.md` state, and `verify.md` to be committed; uncommitted non-ignored files stop the merge, while git-ignored `.superpowers` scratch is preserved during cleanup rather than silently discarded.

---

### Step 4: Finalization

`openspec-continue-change` after verify completes surfaces the `finalize` artifact's instruction. As of schema v4, the instruction executes **the git-side closeout** directly — it does NOT invoke `finishing-a-development-branch` in the canonical flow.

#### 4-1. Canonical git-side closeout sequence (executed by the schema)

1. Read the actual worktree path, branch, and ownership from `apply.md`; detect the feature branch. Do not assume `.worktrees/<change-name>/`.
   If `apply.md` records `Worktree: in place`, skip steps 2–7 below and use the current feature branch. Stop if `git status --porcelain -uall` is non-empty and ask the user to commit, stash, or explicitly remove the changes. Otherwise run `git pull --ff-only` when the branch has an upstream (stop and ask the user if the pull fails), verify tests there, write the receipt with `Worktree: N/A (in place)`, `Cleanup: N/A (in place)`, and `Branch cleanup: N/A (in place)`, then continue at step 9 with the receipt commit, push, PR, and comment handling.
2. Verify tests pass in the worktree; record `git status --porcelain -uall` and any entries under `.superpowers/sdd` / `.superpowers/brainstorm`. If tracked or untracked non-ignored files remain, stop before merging and ask the user to commit, stash, or explicitly remove them; never merge a worktree branch whose implementation is still uncommitted.
3. Switch to the feature branch in the main checkout and run `git pull --ff-only` (skip if the branch has no upstream yet; if the pull fails, stop and ask the user rather than forcing or rebasing).
4. `git merge --ff-only <worktree-branch>` into the feature branch.
5. Re-verify tests on the merged result.
6. Worktree cleanup with provenance guard (only for paths under `.worktrees/`, `worktrees/`, or a directory explicitly declared in project instructions and recorded as Superpowers-owned). Harness-owned worktrees are preserved; never clean the legacy `~/.config/superpowers/worktrees/` path. Uncommitted non-ignored files already blocked the merge in step 2. If `.superpowers/sdd` or `.superpowers/brainstorm` still contains entries, those files exist only in the worktree and `git worktree remove` would delete the git-ignored scratch; preserve the worktree, show them, and ask whether to move, delete, or leave them. The same applies if removal is refused. No answer means leave. Never use `--force`.
7. Delete the local worktree branch only when the worktree was removed; otherwise leave the branch checked out in the preserved worktree.
8. Write `finalize.md` on the feature branch. Use Outcome/Final state `pr-updated` when a PR already exists; otherwise use `pushed` (step 11 may create a PR).
9. Commit the receipt on the feature branch with a path-limited commit so unrelated staged files are not swept in.
10. `git push origin <feature-branch>` — if a PR was opened manually between plan and apply for spec pre-review, it auto-updates with the merge commits and finalize.md. If no PR exists, this push creates the remote branch.
11. **PR creation prompt** — if no PR exists for the feature branch and the session is interactive, prompt the user to open one. The agent suggests a conventional-commit title derived from the change's proposal.md (default `feat: <change-name>`). The user picks: create with suggested title, create with custom title, or skip. If skipped or non-interactive, no PR is created and the orientation-comment step self-skips. If `gh` is unavailable or unauthenticated, record `PR comment: skipped (gh unavailable)`, add a path-limited follow-up receipt commit, and push it.
12. Post (or edit in place) a single code-reviewer onboarding comment on the PR, summarizing the change for a reviewer who did not see the spec pre-review. If step 11 or 12 changes `finalize.md` after step 10's push, add a path-limited follow-up receipt commit and push it; do not amend an already-pushed commit.

The comment uses a marker (`<!-- superspec:finalize-comment -->`) for idempotent upsert; re-running finalize edits the existing comment rather than duplicating it. The body is **summarized in the agent's own words** from the change artifacts; verbatim paste is forbidden.

The spec pre-review PR is an **optional** team-workflow pattern — recommended for teams that want a logic-review checkpoint before code is written, but not required. The canonical git-side closeout works whether or not a PR exists at finalize time; the comment subroutine self-skips when there's no PR. If the user didn't open a pre-review PR, finalize's PR-creation prompt is the natural moment to open the code-review PR — Superspec doesn't force the decision to happen earlier.

#### 4-2. Escape hatch (manual skill invocation)

If your workflow doesn't match the git-side closeout — e.g. solo merge-to-base-branch (Option 1), brand-new PR from the skill (Option 2), or keep the worktree alive for iteration (Option 3) — invoke `finishing-a-development-branch` directly, pick the matching option, hand-write `finalize.md` from `templates/finalize.md`, and then run the comment-posting subroutine (defined in the finalize instruction). Discard is not a menu option: it happens only when the user explicitly asks to throw the work away and confirms with the required input. The subroutine self-skips when there's no PR and posts/edits the orientation comment when one exists. If the comment outcome changes `finalize.md` after its commit, add a follow-up receipt commit and push it. Note: "no pre-review PR opened" is NOT an escape-hatch case — the canonical git-side closeout handles it (push creates the remote branch, comment subroutine self-skips).

#### 4-3. Retrospective (recommended, non-blocking)

Same as v3 — write a short `retrospective.md` in the change directory before `finalize.md` if the change is non-trivial. Six suggested sections: Wins, Misses, Plan deviations, Skill/workflow compliance, Surprises, Promote candidates.

---

### Step 5: Archive

```bash
# Invoke the openspec-archive-change skill (Codex syntax)
$openspec-archive-change my-feature

# CLI equivalent
openspec archive my-feature
```

Behavior:

- Validates artifacts and checks task completion. Incomplete artifacts or unchecked tasks are listed with a confirmation prompt; the skill does not proceed by default.
- Syncs delta specs back to `openspec/specs/<capability-path>/spec.md`
  - Order: RENAMED → REMOVED → MODIFIED → ADDED
  - If already manually synced, use `--skip-specs`
- Moves `changes/my-feature/` to `changes/archive/YYYY-MM-DD-my-feature/`
- History is frozen; the unix timeline is treated as the source of truth

`openspec-archive-change` does NOT merge git branches, create PRs, or create Git commits. The git-side closeout is the `finalize` artifact's responsibility (Step 4-1 above). The CLI `openspec archive` deterministic spec merge remains supported but is in maintenance mode; agent workflows should prefer the skill.

#### Canonical PR-review golden path (v4)

```text
1. verify completes (apply.md, final tasks.md, and verify.md committed on the implementation branch)
2. finalize (the git-side closeout — schema merges worktree → feature
   branch, pushes to update the existing PR, posts code-reviewer
   onboarding comment; finalize.md records Outcome: pr-updated, Final
   state: pr-updated; worktree is removed when safe, otherwise preserved
   and recorded)
3. [PAUSE: human code review on the PR; reviewer approves]
4. openspec-archive-change on the feature branch (syncs delta specs, moves change
   dir)
5. Review the archive result and commit the synced specs plus archived change dir
6. Push the archive commits to update the PR
7. PR merge (gh pr merge --squash --delete-branch or GitHub UI)
```

This is the PR-pre-review variant of the golden path — applicable when a team uses the optional spec pre-review PR pattern (PR opened manually between plan and apply). A **no-PR variant** also exists: step 2 ends with finalize.md recording `PR comment: skipped (no PR)` instead of posting a comment, and step 3 onward becomes the user's choice — they can `gh pr create` after finalize to enter the PR-review variant late, or skip the PR entirely (run `openspec-archive-change` on the feature branch and merge locally). The schema-executed closeout is identical in both variants.

The archive-before-merge ordering keeps the PR's diff complete: every commit that went into the change (implementation, finalize.md, archive sync) is in the PR. If the PR is merged before archive runs, the archive commits would have to be authored on main after the fact — recoverable but loses the unified audit trail. Note that step 7 from v3 ("local worktree cleanup if still present") is no longer needed in the git-side closeout because the worktree is removed during finalize itself.

#### Local-merge variant (acceptable for solo / local-only changes)

If the user falls back to the escape hatch and picks the skill's Option 1 (Merge locally), the skill performs the merge into its confirmed base branch inline and removes the worktree. `openspec-archive-change` then runs on that base branch directly, after which the synced specs and archived change must be committed and pushed explicitly. This inverts the archive/merge order vs. the canonical git-side closeout path. Acceptable for solo or local-only changes where the PR audit trail isn't relevant.

---

## 5. CLI Cheat Sheet

| Scenario | CLI | Skill (Codex) |
|---|---|---|
| New change (interactive, step by step) | `openspec new change <name> --schema superspec` | `$openspec-new-change <name>`, then `$openspec-continue-change` |
| New change (auto-fill all artifacts at once) | — | `$openspec-ff-change <name>` |
| Resume an interrupted change | `openspec status --change <name> --json` + `openspec instructions <artifact> --change <name>` | `$openspec-continue-change <name>` |
| Enter implementation | `openspec instructions apply --change <name> --json` | `$openspec-apply-change <name>` |
| Manual verify | — | `$openspec-verify-change <name>` |
| Archive | `openspec archive <name>` | `$openspec-archive-change <name>` |
| Archive several finished changes | `openspec archive <name> -y` per change | `$openspec-bulk-archive-change` |
| View all project schemas | `openspec schemas` | — |
| View current change progress | `openspec status --change <name> --json` | — |
| List active changes | `openspec list` | — |
| Full project validation | `openspec validate --all --json` | — |

---

## 6. Elegant Design Choices in the Integration (6 Worth Remembering)

### 1. Output redirection

Superpowers' brainstorming normally writes to `docs/superpowers/specs/`, and writing-plans writes to `docs/superpowers/plans/`. Our artifact instructions **override this behavior** by injecting "write to the change directory" directives via prompt context. No superpowers source code is changed, and no OpenSpec CLI changes are needed.

### 2. Schema-level vs prompt-level integration

The integration happens entirely in the `instruction` field (pure prompt); the skills own their behavior. Because those instructions also assert what the skills do (for example, "loads TDD", "presents three options"), review them on each Superpowers release. The schema needs a direct edit when a skill is renamed, removed, or changes its contract; otherwise the review is usually a wording/behavior check rather than a code change.

### 3. Making transitive dependencies explicit

TDD and code-review are originally hidden inside subagent-driven-development (only visible in its SKILL.md). The schema **explicitly lists** these two transitive activations in the apply step 2a instruction, so readers can immediately understand "what exactly happens during the apply phase."

### 4. Honest fallback path labeling

2b (executing-plans) exists but is labeled as a "platforms without subagent support" fallback, citing the official skill's own guidance: "If subagents are available, use subagent-driven-development instead of this skill." We don't invent custom rules like "use 2b for small changes."

### 5. Apply is a real artifact, not a hidden phase (v2)

In schema v1, `verify.requires: [plan]` was a deliberate lie — the comment said "this edge exists only for the graph; actually verify must run after apply." That was unenforceable: agents read the DAG, saw verify reachable as soon as plan was done, and ran verify before apply.

In v2, `apply` is promoted to a real artifact (generating `apply.md`, a minimal receipt) so `verify.requires: [apply]` is honest. The schema graph and the actual sequencing now agree. The top-level `apply:` block is preserved so `openspec-apply-change` continues to surface the canonical worktree+subagent instruction body — the apply artifact's own instruction is a short redirect to keep a single source of truth.

This change also unlocks the documented apply → verify → repeat convergence loop, since `verify.md` outcomes can now feed cleanly back into a re-run of apply with an incremented iteration counter. See `docs/workflow-details.md` for the loop pattern.

### 6. Finalize is a real artifact, not a hidden phase (v3)

In v2, post-verify git closeout (PR creation, worktree cleanup) was reachable only via the apply: block's step 5 prose, which an agent that just ran `openspec-verify-change` typically doesn't re-read. The verify artifact's instruction said "proceed" on PASS without naming the next call site, and verify.md's convergence-loop reminder only covered FAIL paths. As a result, agents (and humans) routinely jumped straight to `openspec-archive-change`, skipping `superpowers:finishing-a-development-branch` and leaving the branch and PR unfinished.

In v3, `finalize` is promoted to a real DAG artifact (`generates: finalize.md`, `requires: [verify]`). `openspec-continue-change` surfaces its instruction after verify completes; that instruction invokes `superpowers:finishing-a-development-branch` and records the outcome. No new command is needed — the existing OpenSpec workflow vocabulary already gives the call site.

This change also moves the recommended retrospective guidance from the apply: block (where it was misplaced — apply ends with verify, not with archive) into finalize's instruction, where it logically belongs as a pre-archive activity.

**v4 addendum — schema owns the git-side closeout's logic.**

Promoting finalize to an artifact (v3) made the call site discoverable but kept the executor delegated to `superpowers:finishing-a-development-branch`. That skill's current 3-option menu doesn't fit Superspec's PR-pre-review workflow: its "Option 2: push and create PR" creates a *new* PR from the worktree branch, leaving the user's pre-existing feature branch (with the artifacts and any open pre-review PR) orphaned, and its Option 1 ("Merge locally") merges into the skill's confirmed base branch instead of the feature branch. Older documentation described four options; the current skill keeps discard off the menu and only honors an explicit user request. In v4, the finalize instruction executes the git-side closeout directly — merge worktree → feature branch, push the branch (which updates the spec pre-review PR if one exists, or creates a remote branch otherwise), and post a code-reviewer comment when a PR is present — and demotes the skill to a manual escape hatch for the truly off-canonical flows (solo merge-to-base-branch, brand-new PR via the skill's Option 2, keep-as-is, explicit discard request). The schema-executed closeout handles both the "PR exists" and "no PR yet" cases cleanly without escape-hatching — the comment subroutine self-skips when there's no PR. The schema borrows two narrow pieces from the skill (worktree-provenance guard, test-verify → merge structural pattern) with explicit attribution and a documented recreation method; everything else lives in the schema.

### Migration from schema v1

If a project pinned to schema v1 has in-flight changes whose `verify.md` was authored before v2 landed but no `apply.md` exists in the change directory, `openspec-verify-change` will report the change as blocked under v2 (missing required artifact `apply`).

Migration: author a minimal `apply.md` by hand from `openspec/schemas/superspec/templates/apply.md` — set `Iteration: 1`, fill the worktree path, branch, commit range, and task counts from the existing implementation, then re-run `openspec-verify-change`. This is a one-time migration cost per in-flight change; no archived changes are affected.

### Migration from schema v2

If a project pinned to schema v2 has in-flight changes that already have `verify.md` but no `finalize.md`, `openspec-continue-change` under v3 will report finalize as the next ready artifact and refuse to advance further. Migration:

1. Author a minimal `finalize.md` by hand from `openspec/schemas/superspec/templates/finalize.md`. Fill the fields from the actual branch state — pick the outcome that matches what was already done (e.g., `pr-created` if a PR exists), copy branch state from `git status` / `gh pr view`, and record current worktree state.
2. Re-run `openspec-continue-change`; it should now advance past finalize, and the change is ready for `openspec-archive-change`.

This is a one-time migration cost per in-flight v2 change; no archived changes are affected.

### Migration from schema v3

In-flight v3 changes that already have `finalize.md` are unaffected — the file exists and `openspec-continue-change` advances past finalize. Re-running finalize on those changes is optional.

For v3 changes mid-flight with no `finalize.md`:

1. `openspec-continue-change` under v4 will surface the new git-side closeout instruction. If your workflow matches the git-side closeout (feature branch + worktree), the schema executes the git-side closeout automatically — no manual finalize.md authoring needed. This works whether or not you opened a spec pre-review PR between plan and apply; when a PR exists it gets updated and the onboarding comment is posted, when no PR exists the push creates the remote branch and the comment subroutine self-skips.
2. If a structural prerequisite is missing (you started on the integration branch, or are in detached HEAD), use the escape hatch documented in the finalize instruction.

If you previously ran the v3 finalize and ended up with the two-branch schism (an orphan branch on remote and a PR from a different branch), the recommended cleanup is:
- Decide which branch is the real PR. Usually that's the worktree-named branch.
- Delete the orphan branch on the remote: `git push origin --delete <orphan>`.
- Re-run finalize under v4 to ensure the receipt and comment are in place. (Or hand-write finalize.md and run only the comment subroutine.)

This is a one-time migration cost per in-flight v3 change with a schism; archived changes are unaffected.

---

## 7. Recommended Snapshot Section for Projects Adopting This Schema

It's recommended that every project adopting `superspec` maintains a snapshot in the following format in the relevant repo document, so new members can see "what this repo currently looks like" at a glance during onboarding:

```markdown
## Project Status (snapshot: YYYY-MM-DD)

- **OpenSpec CLI**: v<version>
- **Schema**: `superspec` v<n>
- **Specs (bounded-context granularity)**: <n> domains exist, <n> domains reserved for lazy backfill
  - Existing: `<capability-a>` / `<capability-b>` / ...
  - Reserved: `<capability-c>` / ...
- **Automation**: <what openspec commands pre-commit / CI runs>
- **Superpowers plugin**: `superpowers@<version>` installed at `<path>`, this integration uses N skills
```

> This snapshot section will become stale over time; for authoritative state, query live with `openspec list` + `openspec schemas`.

---

## 8. The Most Important Takeaway

The core value of the integration is not "chaining many skills together" — it is:

> **Connecting "requirements alignment" (OpenSpec) with "rigorous execution" (Superpowers) so that the entire path from "what we want to do" to "code that has passed TDD + code review" is fully traceable, reproducible, and auditable for a single change.**

The break points in traditional workflows are:

- Requirements live in Slack / conversations → during apply the LLM works from memory → doesn't match the spec
- Or: spec is written in Confluence → code is in the repo → the two drift apart

The two-layer constraint of Superspec solves this problem:

1. **OpenSpec's delta spec governance** → ensures "what to do" doesn't drift
2. **Superpowers' subagent-driven + TDD + review** → ensures "what was done" has quality discipline

Put another way: OpenSpec is responsible for **rescuing requirements from conversations**, and Superpowers is responsible for **rescuing discipline from human willpower**. Only when combined do they form complete spec-driven development.

---

## Related Documents

- [schema.yaml](./schema.yaml) — Machine-readable definition of this schema
- [README.md](./README.md) — Design motivation and high-level overview of the schema
- [templates/](./templates/) — Markdown templates for each artifact
- [OpenSpec Concepts](https://github.com/Fission-AI/OpenSpec/blob/main/docs/concepts.md) — Lightweight-change and spec guidance
- [openspec-conventions spec](https://github.com/Fission-AI/OpenSpec/blob/main/openspec/specs/openspec-conventions/spec.md) — Official OpenSpec conventions
- [obra/superpowers](https://github.com/obra/superpowers) — Superpowers skill source

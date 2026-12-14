# Verification Report

> `openspec-verify-change` is **report-only**: it produces a report and creates
> no files. Record that report here, then add the SuperSpec project gates.
> Verification is advisory. Artifacts intentionally skipped by the schema are
> `Not applicable`; applicable checks with missing or unusable evidence are
> `Not verified`. `Not applicable` is excluded from the archive-readiness
> assessment; `Not verified` never counts as a pass and must be explicitly
> accepted as a known gap.

**Change**: `<change-name>`
**Verified at**: `YYYY-MM-DD HH:mm`
**Iteration**: `<integer; copy from apply.md>`
**Verifier**: `<who / which agent>`

---

## 1. OpenSpec Official Report

### Summary Scorecard

| Dimension | Status |
|---|---|
| Completeness | `<X/Y tasks, N requirements; Not verified (...)>` |
| Correctness | `<M/N requirements covered; Not verified (...)>` |
| Coherence | `<Followed / issues; Not verified (...)>` |

### Issues by Priority

#### CRITICAL

- <list, or "None">

#### WARNING

- <list, or "None">

#### SUGGESTION

- <list, or "None">

### Official Final Assessment

> Quote or faithfully summarize the skill's final assessment. Examples:
>
> - `All checks passed. Ready for archive.`
> - `No critical issues. Y warning(s) to consider. Ready for archive (with noted improvements).`
> - `No critical issues or warnings. Z suggestion(s) to consider. Ready for archive (with noted improvements).`
> - `No critical issues found in the checks that ran. <check(s)> not verified: <reason>.`
> - `X critical issue(s) found. Fix before archiving.`

**Not applicable**: `<checks intentionally skipped by the schema or artifacts>`

**Not verified**: `<applicable checks whose evidence is missing or unusable, with reasons>`

For a removal/rename-only delta, Requirement Implementation Mapping and Scenario
Coverage are `Not applicable`, not `Not verified`.

If only task evidence is available, verify task completion only and mark the
remaining applicable checks `Not verified` with the reason
`Only task evidence available`.

---

## 2. SuperSpec Project Gates

### 2.1 Structural Validation (`openspec validate --all --json`)

- [ ] All items `"valid": true`

```text
<paste openspec validate --all output summary>
```

### 2.2 Task Completion

- [ ] All `- [ ]` in `tasks.md` have been changed to `- [x]`

| Task | Reason incomplete | Blocks archive? |
|---|---|---|
| — | — | — |

### 2.3 Delta Spec Archive Readiness

> Archive performs the sync. Do not require delta specs to be already synced to
> `openspec/specs/`; check that they are parseable and that MODIFIED / RENAMED
> entries can match an existing baseline.

| Capability | Delta sections | Baseline match | Notes |
|---|---|---|---|
| — | ADDED / MODIFIED / REMOVED / RENAMED | ✓ / N/A | — |

### 2.4 Design / Specs Coherence

| Sample item | Design description | Specs counterpart | Gap |
|---|---|---|---|
| — | — | — | — |

**Drift warnings** (non-blocking):

- <list if any; otherwise "None">

### 2.5 Implementation Signal

- [ ] No unstaged files in the implementation workspace
- [ ] All related commits are present on the implementation branch
      (pushing is performed by finalize, not by verify)

**Commit range** (if known): `<from-sha>..<to-sha>`

---

## 3. Decision

| SuperSpec decision | Official assessment it maps to |
|---|---|
| PASS | `All checks passed. Ready for archive.` and no applicable check is `Not verified` |
| PASS WITH WARNINGS | No CRITICAL; warnings / suggestions only; no applicable check is `Not verified` |
| KNOWN GAPS | No CRITICAL, but one or more applicable checks are `Not verified`; user explicitly accepts them |
| FAIL | CRITICAL issues or a SuperSpec project gate failed |

- [ ] ✅ PASS — proceed via `openspec-continue-change` to finalize, then `openspec-archive-change`
- [ ] ⚠️ PASS WITH WARNINGS — proceed; record warnings for review
- [ ] ⚠️ KNOWN GAPS — proceed only with explicit user acceptance; list every gap below
- [ ] ❌ FAIL — return to the failed artifact, fix, then re-run verify

**Accepted known gaps** (required for KNOWN GAPS):

- <check, reason, and who accepted it>

**Next step**:

<describe the next action>

> **Convergence loop reminder**:
> - PASS / PASS WITH WARNINGS → `openspec-continue-change` advances to the finalize
>   artifact, which executes the git-side closeout directly (merges
>   worktree → feature branch, pushes to update an existing PR, posts a
>   code-reviewer onboarding comment when a PR exists). The skill
>   `finishing-a-development-branch` is an escape hatch for non-canonical
>   flows. Then run `openspec-archive-change` once finalize.md exists.
> - KNOWN GAPS → do not claim readiness; only continue after the user
>   explicitly accepts every `Not verified` check.
> - FAIL with items fixable by code change → return to the apply artifact
>   and re-run `openspec-apply-change`, then re-run `openspec-verify-change` — this overwrites
>   both apply.md and verify.md with the next iteration.
> - FAIL with artifact-level items → fix the offending artifact, then
>   re-enter apply.
> - Iteration > 5 → stop the loop and report to the user.

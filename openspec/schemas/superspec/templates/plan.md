# [Feature Name] Implementation Plan

> **For agentic workers:** This plan is executed by the OpenSpec `apply`
> phase. Use `subagent-driven-development` whenever subagent support is
> available (the default); use `executing-plans` only as a fallback when
> the platform has no subagent support. Workspace setup is handled by
> apply (`using-git-worktrees`); do not assume a fixed worktree path.

**Goal:** <!-- One sentence -->

**Architecture:** <!-- 2-3 sentences -->

**Tech Stack:** <!-- Key technologies -->

**Spec:** <!-- Path to the spec/design artifacts this plan implements -->

## Global Constraints

<!-- One line per project-wide requirement, with exact values copied from the spec. -->

---

## Task 1: <!-- Component Name -->

**Files:**
- Create: `exact/path/to/file`
- Modify: `exact/path/to/existing:lines`
- Test: `exact/path/to/test`

**Interfaces:**
- Consumes: <!-- what this task uses from earlier tasks -->
- Produces: <!-- names, signatures, and types later tasks rely on -->

- [ ] **Step 1: Write the failing test**
- [ ] **Step 2: Run it and watch it fail**
- [ ] **Step 3: Write the minimal implementation**
- [ ] **Step 4: Run the test and watch it pass**
- [ ] **Step 5: Commit**

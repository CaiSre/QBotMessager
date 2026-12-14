# Apply Receipt

> Generated at the end of the apply phase to mark code-implementation
> complete and provide verify with the state it needs.
> Overwritten on each apply iteration; iteration counter grows.

**Change**: `<change-name>`
**Iteration**: `1`
**Applied at**: `YYYY-MM-DD HH:mm`
**Executor**: `subagent-driven-development` (default) | `executing-plans` (fallback: no subagent support)

---

## Workspace

- **Worktree**: `<actual path, or "in place">`
- **Branch**: `<branch-name>`
- **Worktree ownership**: `superpowers` | `harness` | `existing`

---

## Commits

- **Range**: `<from-sha>..<to-sha>` (or `none` if nothing committed yet)
- **Count**: `<n>`

---

## Tasks

- **Completed**: `X of Y` checkboxes in tasks.md flipped to `- [x]`
- **Remaining**: `<list ids of unfinished tasks, or "none">`

---

## Next step

`<e.g., "Invoke openspec-verify-change" or "Re-run apply to address <issue>">`

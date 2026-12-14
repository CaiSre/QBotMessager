# Tasks

## 1. Baseline Specs

- [x] 1.1 Capture the six control-plane capability specs under `specs/` and verify each file contains a Purpose plus ADDED Requirements
- [x] 1.2 Cross-check requirement evidence paths against the cited source files and correct stale line references
- [x] 1.3 Run `openspec validate --change baseline-control-plane --json` and confirm every item reports valid
- [x] 1.4 Correct the verified drift in `CLAUDE.md` (31 settings, retry semantics, worker health port, custom plugin auth modes, step-up scope) and confirm the old claims are gone
- [x] 1.5 Spot-check auth, admin, bootstrap, retention and settings scenarios against their integration tests and confirm no scenario contradicts the assertions

## Workflow follow-up

- Archive the change after validation so the delta specs are synced into `openspec/specs/`.
- Verify `openspec list --specs` includes the six control-plane capabilities.

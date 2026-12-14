# Tasks

## 1. Baseline Specs

- [x] 1.1 Capture the five data-plane capability specs under `specs/` and verify each file contains a Purpose plus ADDED Requirements
- [x] 1.2 Cross-check requirement evidence paths against the cited source files and correct stale line references
- [x] 1.3 Run `openspec validate --change baseline-data-plane --json` and confirm every item reports valid
- [x] 1.4 Spot-check webhook, qqbot and retention scenarios against their integration tests and confirm no scenario contradicts the assertions

## Workflow follow-up

- Archive the change after validation so the delta specs are synced into `openspec/specs/`.
- Verify `openspec list --specs` includes the five data-plane capabilities.

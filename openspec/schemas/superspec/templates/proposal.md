## Why

<!--
Explain the motivation for this change. What problem does this solve? Why now?

Hard limits: 50 <= character count <= 1000 (validated by OpenSpec zod schema)
- Too short: returns `Why section must be at least 50 characters` error
- Too long: returns `Why section should not exceed 1000 characters` error

Suggested structure: current pain point -> why address it now -> expected benefit (1-2 sentences each)
-->

## What Changes

<!--
Describe what will change. Be specific about new capabilities, modifications, or removals.

For behavior changes with a clear before/after comparison, use the From/To format (markdown has no inline diff):

**<Section or Behavior Name>**
- From: <current state / requirement>
- To: <future state / requirement>
- Reason: <why this change is needed>
- Impact: <breaking / non-breaking, who's affected>

Repeat this block for multiple changes; for pure additions or removals, a simple list is fine.
-->

## Capabilities

### New Capabilities
<!--
Capabilities being introduced. Replace <capability-path> with the path relative
to specs/. Use kebab-case for each path segment you introduce, and follow the
project's existing layout, e.g. `user-auth` or `identity/user-auth`.
Name a durable system behavior, not the work in this change.
Before listing, run `openspec list --specs --json` and inspect related specs
with `openspec show <spec-id> --type spec --json --no-scenarios`.
Each creates specs/<capability-path>/spec.md
-->
- `<capability-path>`: <brief description of what this capability covers>

### Modified Capabilities
<!--
Existing capabilities whose REQUIREMENTS are changing (not just implementation).
Only list here if spec-level behavior changes. Each needs a delta spec file.
Use the exact existing path from openspec/specs/. Leave empty if no requirement changes.
-->
- `<existing-capability-path>`: <what requirement is changing>

<!--
Pure refactor / tooling / docs with no spec-level behavior change:
set `skip_specs: true` in the change's `.openspec.yaml` instead of
inventing a capability or requirement.
-->

## Impact

<!-- Affected code, APIs, dependencies, systems -->

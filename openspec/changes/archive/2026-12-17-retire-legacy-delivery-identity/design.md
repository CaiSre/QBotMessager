# Design

## Context

See `proposal.md` for motivation and the capability deltas for observable behavior. The current code has two identity implementations:

- Legacy: `bot_profiles`, `qq_bind_sessions`, `channels.bot_profile_id`, `delivery_accounts.legacy_bot_profile_id`, `recipients.legacy_identity_hash`, and `push_logs.bot_profile_id`.
- Delivery-native: `delivery_accounts`, provider accounts, `recipients`, `recipient_bindings`, `recipient_bind_sessions`, and channel destinations/targets.

The existing delivery migration already backfills most legacy data, but it does so after `sqlx::migrate!` and keeps the bridge available on every startup. The deployment is now stable, the user has chosen a one-way architecture, and no old-schema rollback path is required.

Constraints:

- MySQL and MariaDB must both work.
- The initial migration and every historical migration file are immutable; SQLx validates embedded migration checksums. Cleanup must use new migrations.
- Fernet encryption and verification cannot be expressed in pure SQL, so identity mapping needs application code.
- `services/delivery` already owns the delivery domain concepts; HTTP and QQ callback handlers currently reach through it into low-level queries.

## Goals / Non-Goals

**Goals:**

- Make delivery accounts, logical recipients, bindings and provider account lookup one `deep` `module` under `services/delivery`.
- Run one fail-closed legacy identity mapping before any destructive DDL, then remove old identity tables/columns and old entry points.
- Remove `QQ_APPID` / `QQ_APP_SECRET` / `OPENID` bootstrap behavior and old `/api/bot-profiles` / old bind-code paths.
- Correct owner-scoped plugin channel counts by using `channels.owner_user_id`.
- Keep the migration adapter isolated from the steady-state `interface`; it is a migration step, not a runtime compatibility mode.

**Non-Goals:**

- Do not change `push_logs` observation interfaces, retention rules, or `/api/logs` / `/api/stats` read models; only remove `push_logs.bot_profile_id` because it blocks dropping `bot_profiles`.
- Do not retire `parallel` channel mode or its history (Candidate 03).
- Do not close custom plugin path-token compatibility (Candidate 04) or remove the old `PushJob` startup fence (Candidate 05).
- Do not add external dependencies or a separate runtime process.
- Do not provide in-place downgrade or old-schema rollback. A cold backup remains an operational safety step, not an application capability.

## Decisions

### 1. One identity module, thin protocol adapters

Put account, recipient, binding, provider-account lookup and credential lifecycle transitions behind the existing `services/delivery` module. `api/delivery.rs`, `api/admin.rs` (channel/plugin parts) and `api/qqbot.rs` remain protocol adapters: they parse requests, call the module, and map results/errors. Low-level SQL remains in `db/queries.rs` as implementation detail.

Alternative considered: leave SQL in HTTP handlers and only delete legacy branches. Rejected because it preserves the shallow `interface` and keeps ownership, transaction, encryption and binding invariants duplicated across handlers.

### 2. Two migration phases around one fail-closed adapter

Do not mix data mapping and destructive DDL in one SQL migration. Split startup migrations at a version boundary:

1. Apply all migrations below the cleanup boundary (existing schema plus delivery aggregates).
2. Run a dedicated, idempotent Rust identity-migration adapter that detects legacy schema/columns, maps remaining data with the configured Fernet key, and verifies counts/uniqueness.
3. Only after successful commit, apply destructive migrations that drop legacy constraints, columns and tables.

The adapter is a migration step, not a live model. It detects legacy schema presence rather than trusting the old `delivery_legacy_backfill_v1` marker. If mapping or verification detects an unmapped channel, missing destination/target, duplicate/conflicting identity or a pending legacy binding session that cannot be discarded safely, startup aborts before any destructive migration. The old marker is removed after cleanup.

Alternative considered: one SQL migration with `UPDATE` + `DROP`. Rejected because Fernet encryption requires Rust, and SQLx/MySQL/MariaDB DDL auto-commits, so a failed drop could leave partial schema without the application-level verification gate.

### 3. Remove legacy schema, not just legacy callers

New migrations drop:

- `bot_profiles`
- `qq_bind_sessions`
- `channels.bot_profile_id` and its foreign key/index
- `delivery_accounts.legacy_bot_profile_id` and its FK/unique key
- `recipients.legacy_identity_hash` and its unique key
- `push_logs.bot_profile_id` and its FK

Historical migration files remain untouched. `push_logs` itself stays for Candidate 02. `channels.owner_user_id` becomes the owner source for runtime checks and plugin counts; `ChannelRuntimeState` must load `owner_user_id`, and `runner::blocking_context` must compare it directly rather than dereferencing a bot row.

Alternative considered: keep old tables/columns read-only for audit. Rejected by the chosen no-rollback, full-retirement direction; keeping them would preserve the dual schema and query coupling.

### 4. Bootstrap only creates administrators

Remove `qq_appid`, `qq_app_secret`, `openids` and `load_openids` from `Config`, and remove the default-bot import from `bootstrap.rs`. `QQ_APPID`, `QQ_APP_SECRET` and `OPENID` are ignored if present and never create delivery data. `BOOTSTRAP_ADMIN_*` keeps its existing administrator creation/promotion semantics. `QQ_HOST` and runtime QQ settings are not part of this retirement.

Alternative considered: translate environment variables directly into a new `delivery_accounts` row. Rejected by the explicit decision to retire the variables and let administrators create accounts in the console.

### 5. Remove old entry points and old QQ binding fallback

Remove `/api/bot-profiles` routes, old `/api/bot-profiles/{id}/bind-codes` routes, and the `bot_profile_id` field from channel create/update/list payloads. Remove `queries::bots` and the old `qq_bind_sessions` state machine. Keep pure QQ callback security helpers (Ed25519 validation/verification and bind-code parsing), but have callback lookup use enabled `qq_accounts` joined to delivery accounts. Binding completion uses only `recipient_bind_sessions` and `consume_recipient_bind_code`; old pending sessions are discarded during migration.

Alternative considered: return 410 for old routes for one release. Rejected by the explicit request to delete old entry points and remove compatibility code.

### 6. Fix channel counts while removing the join

Change `queries::plugins::channel_counts_for_owner` to count `channels` by `owner_user_id` directly. This removes the `bot_profiles` dependency and fixes the current undercount for channels whose `bot_profile_id` is null.

### 7. Tests follow the new interface

Delete tests that only validate old dual-track behavior: legacy backfill marker cases, `/api/bot-profiles`, old bind-code fallback, and legacy de-identification joins. Keep or add:

- migration adapter success, idempotence, and fail-closed mismatch cases (using temporary database fixtures);
- delivery identity module persistence tests for account/recipient/binding invariants;
- QQ callback signature/validation and recipient bind-code completion using only the new model;
- owner isolation and plugin channel count regression;
- bootstrap with old environment variables set, asserting no delivery rows are created;
- old routes returning the generic `/api/*` 404.

## Risks / Trade-offs

- [Irreversible schema drop] → Verification runs before destructive DDL; destructive migrations are split and startup stops on any failure. Operators should still take a pre-deploy backup for operational reasons, but the application does not support downgrade.
- [Fernet data cannot be mapped in SQL] → Keep one bounded Rust migration adapter with explicit input/output and verification; do not keep it as an online fallback.
- [MySQL/MariaDB DDL auto-commit] → Commit and verify the data phase first, then run small destructive migrations. A failure after a drop leaves startup stopped; it must not be treated as a partial success.
- [Old clients call removed routes or send `bot_profile_id`] → Remove route registrations and channel field handling; tests lock the new contract. This is an intentional breaking change.
- [Old pending QQ bind codes become invalid] → Migration discards `qq_bind_sessions`; users generate a new binding code from the console. Old codes do not silently create bindings.
- [Legacy rows written after the old backfill marker] → Do not trust the old marker. Verify current legacy tables/columns and remap every remaining row before dropping them.
- [Removing `channels.bot_profile_id` weakens the runner ownership check if done naively] → Load `channels.owner_user_id` into `ChannelRuntimeState` and compare it with `delivery.owner_user_id`.

## Migration Plan

1. Take a pre-deploy backup and stop old HTTP write traffic and old workers, following the existing maintenance-window runbook.
2. Deploy the new binary with the pre-cleanup migrations and identity-migration adapter. The adapter maps any remaining legacy bots, default openids, channels and push-log references; it discards old pending bind sessions and verifies the result.
3. If verification fails, stop; do not run destructive migrations or start HTTP/worker. Fix the data and rerun from the same deployment.
4. After the data phase commits, apply the destructive cleanup migrations. There is no in-place rollback; restoring an old binary requires restoring the pre-deploy backup.
5. Start the new binary, verify `/healthz`, `/readyz`, owner-scoped plugin counts, QQ callback/binding and a single test delivery. Existing users create accounts and recipients in the console if they previously relied on environment-variable bootstrap.

## Open Questions

None. The remaining candidates are deliberately outside this change.

# Tasks

## 1. Data Model

- [x] 1.1 Add a per-binding `context_token_send_count` field and migration; verify `cargo test --lib --all-features`.
- [x] 1.2 Reset the counter when a new inbound `context_token` replaces the old one; verify with a focused unit or integration test.
- [x] 1.3 Count recovery confirmation as one successful outbound send and verify the quota counter increments accordingly.
- [x] 1.4 Verify that 3 pending messages consume 3 quota entries and do not send a recovery confirmation, leaving 7 remaining.

## 2. Context Lifecycle

- [x] 2.1 Increment the counter after a successful WeChat outbound send; verify the send path test asserts count changes only on success.
- [x] 2.2 Keep `ret=-2` mapped to `context_expired` and route to the pending-outbox path unchanged; verify the existing WeChat integration suite still passes.

## 3. Reminders

- [x] 3.1 Append the quota reminder to the 9th successful outbound message and verify no WeChat reminder is sent after `ret=-2`.
- [x] 3.2 Keep reminder deduplication tied to `recipient_id + notice_type + token_hash`; verify the dedup test covers both time and quota triggers.

## 4. Verification

- [x] 4.1 Run `cargo fmt --all --check`, `cargo clippy --all-targets --all-features -- -D warnings`, and `cargo test --lib --all-features`.
- [x] 4.2 Run the WeChat integration suite and confirm the quota/window behavior is covered.

## 5. Runtime Settings

- [x] 5.1 Move the send limit and reminder timing into runtime settings with defaults 10 and 9; verify settings validation and accessors.
- [x] 5.2 Render the quota reminder as a bold Markdown quote; verify the reminder text in tests.
- [x] 5.3 Re-run backend quality checks and the WeChat integration suite.

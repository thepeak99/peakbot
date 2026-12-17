# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

### Internal

- **Opt-in turn-end push forwarder (server-side).** `push: true` inside `general.cloud` (default false, boot-only, no Settings UI) forwards one generic, content-free `POST /push/notify` ping per real turn end — timing only: no answer, title, outcome, conversation, timestamp or event id crosses the boundary. Bearer session auth, Active-session only, 5 s whole-send budget, any 2xx, no retry, best-effort (a failure never delays or fails a turn). Independent of the local `general.notifications` SSE feed: the turn-end channel is always built at boot and the feed's 404 gate is the config, not the channel. Off ⇒ zero turn-timing requests, for privacy and bandwidth. Runtime/deploy dependency: the relay's `/push/notify` route lands with PR #526 (still open); the client has no code dependency on it.
- **Relay: push-token registry — groundwork for Android push.** The relay gains account-scoped `POST/DELETE /push/token` routes (bearer session auth) that register up to 10 opaque FCM tokens per account in a new SQLite schema v2 (stepwise v1→v2 migration). Logout removes the revoked session's tokens, account reset clears the account's tokens, and ordinary session expiry keeps them. This slice is internal groundwork only — the user-facing Android notifications arrive in a later slice.
- **Internal groundwork: cloud push-registration client (Android push slice 2).** `peakbot::cloud::push` gains a validated, Debug-redacted `PushToken`, a pure `push_op` decision (no queue, no pending state), and `CloudHandle::push_register` / `push_unregister` — POST/DELETE `{origin}/push/token` with the stored session token as Bearer over the existing CA-pinned relay HTTP (5 s budget, no retries). Internal only for now: the relay's `/push/token` routes landed with PR #524 and the Android caller lands in a later slice, so nothing user-visible ships yet.

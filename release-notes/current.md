# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

### Internal

- **Relay: push-token registry — groundwork for Android push.** The relay gains account-scoped `POST/DELETE /push/token` routes (bearer session auth) that register up to 10 opaque FCM tokens per account in a new SQLite schema v2 (stepwise v1→v2 migration). Logout removes the revoked session's tokens, account reset clears the account's tokens, and ordinary session expiry keeps them. This slice is internal groundwork only — the user-facing Android notifications arrive in a later slice.
- **Internal groundwork: cloud push-registration client (Android push slice 2).** `peakbot::cloud::push` gains a validated, Debug-redacted `PushToken`, a pure `push_op` decision (no queue, no pending state), and `CloudHandle::push_register` / `push_unregister` — POST/DELETE `{origin}/push/token` with the stored session token as Bearer over the existing CA-pinned relay HTTP (5 s budget, no retries). Internal only for now: the relay's `/push/token` routes landed with PR #524 and the Android caller lands in a later slice, so nothing user-visible ships yet.
- **Internal groundwork: Android native FCM registration and toggle (Android push slice 3).** The Android app now registers its FCM token and reconciles it with the relay's `/push/token` routes (launch, foreground/resume, cloud Active transitions, and the mobile Cloud pane's push toggle), with a silent `peakbot_push` notification channel and opt-in permission flow. This is registration/toggle groundwork only: actual turn forwarding and notification delivery depend on the relay sender/forwarder landing in a later slice.

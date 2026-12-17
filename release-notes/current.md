# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

- **Internal groundwork: cloud push-registration client (Android push slice 2).** `peakbot::cloud::push` gains a validated, Debug-redacted `PushToken`, a pure `push_op` decision (no queue, no pending state), and `CloudHandle::push_register` / `push_unregister` — POST/DELETE `{origin}/push/token` with the stored session token as Bearer over the existing CA-pinned relay HTTP (5 s budget, no retries). Internal only for now: the relay's `/push/token` routes land with PR #524 and the Android caller in a later slice, so nothing user-visible ships yet.

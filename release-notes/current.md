# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

### Internal

- **Relay: push-token registry — groundwork for Android push.** The relay gains account-scoped `POST/DELETE /push/token` routes (bearer session auth) that register up to 10 opaque FCM tokens per account in a new SQLite schema v2 (stepwise v1→v2 migration). Logout removes the revoked session's tokens, account reset clears the account's tokens, and ordinary session expiry keeps them. This slice is internal groundwork only — the user-facing Android notifications arrive in a later slice.

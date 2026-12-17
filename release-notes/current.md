# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

### Internal

- **Relay: push-token registry — groundwork for Android push.** The relay gains account-scoped `POST/DELETE /push/token` routes (bearer session auth) that register up to 10 opaque FCM tokens per account in a new SQLite schema v2 (stepwise v1→v2 migration). Logout removes the revoked session's tokens, account reset clears the account's tokens, and ordinary session expiry keeps them. This slice is internal groundwork only — the user-facing Android notifications arrive in a later slice.
- **Relay: optional generic Android push sending.** With an optional one-file FCM service-account credential (`fcm_credentials_file`), the relay exposes `POST /push/notify` (account bearer auth, empty body only, 20 requests per account per minute) and sends one generic "PeakBot / Turn ended" Android notification per current token through FCM HTTP v1 with a cached service-account OAuth token and a 5 s outbound timeout. Unregistered or invalid tokens are deleted; transient errors retain them, and no event log, replay queue or retry is kept. Without credentials the push routes remain 404; this is sending groundwork only (no APNs or rich payloads yet).

# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

### Fixes

- Google Play internal releases: each internal release now uses its own version as the release name instead of retaining a stale prior label.
- Mobile/remote conversation loading: the app now checkpoints the open conversation to its local cache during active turns and when the app is hidden, preserves the newest write per conversation, adopts the resolved remote route, and recovers suffix (delta) sync after full snapshots instead of repeatedly downloading full transcripts. Pre-content load failures show generic UI copy; structured diagnostic details stay in the browser and server logs.
- Mobile remote-outage degradation: the Chats list coalesces its refresh triggers into one request per 500ms burst, and a refused remote route no longer falls back to a fresh chat. The cloud picker settles during an outage — reconnecting copy while connecting, devices-unavailable copy when no machine answers — instead of spinning on the empty state forever. The offline single-machine Chats view shows one inline status with a Retry action (immediate reconnect) instead of stacked error banners, and a cloud-only boot no longer lets the Chats overlay cover the picker.

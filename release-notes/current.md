# Release Notes (Working Draft)

This file is the working draft for the next release. When a version is tagged, this file is renamed to `<version>.md` and a new empty `current.md` is created.

## Changes

### Fixes

- Google Play internal releases: each internal release now uses its own version as the release name instead of retaining a stale prior label.
- Mobile/remote conversation loading: the app now checkpoints the open conversation to its local cache during active turns and when the app is hidden, preserves the newest write per conversation, adopts the resolved remote route, and recovers suffix (delta) sync after full snapshots instead of repeatedly downloading full transcripts. Pre-content load failures show generic UI copy; structured diagnostic details stay in the browser and server logs.

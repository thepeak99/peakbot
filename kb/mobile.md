# Mobile — Tauri Shell, LocalCore, Build

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `mobile/src-tauri/`, `mobile/scripts/`, `mobile/tests/`, `mobile/README.md`, `Dockerfile.mobile-android`, `src/embed.rs`

---

## Summary

The mobile app is a Tauri 2 shell (app id `sh.shifu.mobile`, display name PeakBot) for Android and iOS. It has no separate backend — it embeds the `peakbot::embed::LocalCore` in-process and loads the web UI from loopback. Cloud Mode is attached via a remote profile in the Local config, exactly like desktop, so there is one conversation list. This file owns the LocalCore lifecycle, OS keystore, iOS glue, cloud attach, the exact Local tool set, Android/iOS build and release contracts, and phone UI pointers. The trust model is in `security.md`; remote/cloud mechanics in `remote.md`/`cloud.md`.

---

## App identity

`mobile/src-tauri/tauri.conf.json`:

- `productName: PeakBot`, `identifier: sh.shifu.mobile`, `version: 0.30.0` (pinned in the mobile config, unlike the desktop which derives from the workspace version).
- `frontendDist: ../ui`, `windows: []`, `withGlobalTauri: true`, CSP `null`.
- Deep-link scheme `sh.shifu.mobile` (`appLink: false`).
- `bundle.android.minSdkVersion: 24`; generated Android project sets `compileSdk=37`, `targetSdk=37`, `minSdk=24`, `applicationId="sh.shifu.mobile"`.
- Generated iOS project: `gen/apple`.
- `gen/` is **intentionally tracked** except `gen/schemas`; icon regeneration uses `logo_shifu.png`.

---

## LocalCore (in-process core)

`mobile/src-tauri/src/local.rs` runs `peakbot::embed::LocalCore` on a loopback listener:

- Default port **47823**; busy → an ephemeral port (the only way the app fails to start is if all are busy).
- One per-process `tokio::sync::Mutex` serialises start/restart/heal; `running` is a quick sync field.
- **`ensure()`** — start if not running, or re-serve if the listener died; returns the URL the webview opens.
- **`restart()`** — drop the core, boot a fresh one from `config.yaml` (boot-only settings apply) on the same port; the token rotates so the old core's URL is dead the moment it stops.
- **`resume()`** — iOS may have reclaimed the listener while suspended; re-serve, report the origin change if the port moved.
- **`heal()`** — re-serve the same core on a fresh listener if the current one no longer accepts; called with `lifecycle` held.
- **`start()`** — bind, new token (128 bits from OS RNG), `LocalCore::boot_with_store(token, keystore)`, serve on a tokio task, 5 s readiness poll.
- `should_restart(current_url, local_origin)` is the gate: only a page on the Local origin may restart the core.
- **Token:** never handed to JS; the webview loads `http://127.0.0.1:<port>/?token=…` directly. The URL is internal to the shell.

---

## Keystore

`mobile/src-tauri/src/keystore.rs` stores the cloud seed and session token in the OS's secure storage:

- **Android:** Android Keystore via SharedPreferences (`android-native-keyring-store`), built after the `ndk-context` JavaVM/Context is initialised at app start.
- **iOS:** Keychain (generic passwords), new items `AccessibleAfterFirstUnlockThisDeviceOnly` (readable by a backgrounded app, never migrated off-device).
- Service `sh.shifu.mobile`, accounts `cloud-seed` / `cloud-token`.
- Seed is stored as base64 (64 bytes decoded); **only "not found" is `None`** — any undecodable or wrong-length data is an `Err`, because "no seed" would mint a fresh genesis and orphan the account.
- Secrets are never logged or put in error strings. `zeroize` clears intermediate buffers.

---

## iOS glue

`mobile/src-tauri/src/ios.rs`:

- Enables WKWebView edge-swipe back gestures via `objc2` (`setAllowsBackForwardNavigationGestures: true`).
- Sets `NSURLIsExcludedFromBackupKey` on the data root so pairing tokens and the Local config never ride in an iCloud backup.

---

## Cloud attach

A remote PeakBot is a `remote:` profile in the **Local core's** `config.yaml`; the app relays through it exactly like desktop (`remote.md`). There is one conversation list, no separate native Profiles page, and the same pairing flow:

- **Server:** Settings → General → "Connect a phone or another PeakBot" → pairing link (`?token=…&ca=sha256:…`).
- **Add it:** in the app, Settings → Profiles → "+ Add remote profile" → paste or tap **Scan QR** (phone only).
- **CA:** the link's `ca` pins the server's CA — nothing to install on the phone.
- HTTPS only; plain-HTTP servers are unsupported.

The phone is controller-only (`inbound = None`): it may open outbound sessions but refuses inbound ones (`cloud.md`).

---

## Local tools

The Local edition has exactly eleven built-in tools (`src/config/mod.rs` Local `BUILTIN_TOOL_NAMES`):

- `fetch_url`, `fetch_page`, `web_search` (only when SearXNG is configured), `todo`, `think`
- six file tools: `file_create`, `file_str_replace`, `file_insert`, `file_read`, `pdf_read`, `list_directory`

All file tools are confined to the conversation's upload folder (read attachments, write only into `work/`, never delete). No shell, no MCP, no vector store, no skills. The Local core uses **your own API key** with a consent notice on the provider step; it never runs commands. Your config and data stay on the phone and are excluded from backups.

Settings on Local is gated: Raw YAML stays editable; the MCP and System panes are hidden and General hides its Web-server section.

---

## Building

### Android

- **Toolchain container** (`Dockerfile.mobile-android`): `eclipse-temurin:17-jdk`, JDK 17, SDK platforms 36+37 (compileSdk/targetSdk=37; AGP pulls 36), build-tools 36.0.0, NDK `28.2.13676358` (r28c, 16 KB page alignment by default), cargo-ndk 4.1.2, Node 22, Rust 1.100.0 with the Android targets.
- `make mobile-android` runs `mobile/scripts/build-android.sh` inside the container. `ANDROID_FORMAT=apk` (default) or `aab`; AAB requires the four `ANDROID_KEYSTORE_*` secrets (no debug fallback).
- Release signing: BuildKit secrets → 0700 tmpdir bound to `/run/secrets` → `keystore.properties` → gradle's committed signingConfig. The same volume is mounted for the debug keystore so debug APKs upgrade over each other.
- **Smoke contracts** (`mobile/tests/contracts.sh`, run after every build): package `sh.shifu.mobile`, versionName, minSdk 24, targetSdk 37, arm64-v8a only, `apksigner verify --print-certs`, `zipalign -c -P 16 -v 4`, manifest `networkSecurityConfig` + `allowBackup=false`, NSC `127.0.0.1` domain-config **without** a `src="user"` anchor, size < 40 MB.
- The NSC allows cleartext only for `127.0.0.1` (the Local core); the base is HTTPS with system CAs.

### iOS

- **Host script** (`mobile/scripts/build-ios.sh`), runs on a Mac (Xcode cannot run in a container). Pinned Xcode 26.3 (the upload floor at time of writing). `APPLE_DEVELOPMENT_TEAM` from the human's environment, never the repo.
- `make mobile-ios` produces `output/mobile/PeakBot-Mobile-<v>-ios.ipa`.
- Simulator via `mobile/scripts/ios-sim.sh`. The emulator is driven with `mobile/scripts/cdp.py`.

### JS static contracts

`mobile/tests/contracts.sh` (256 lines) and `mobile/tests/ios-contracts.sh` (345 lines) are pure file-grep contracts (no docker/cargo/network) and the single CI entry point from the `desktop` job. They pin the one-origin shell, the static error page (no IPC), the deleted native profile machinery, `capabilities/loopback.json`, and the NSC.

---

## Releasing to Google Play (internal)

`make release` builds an upload-key-signed Android App Bundle (AAB) and publishes it to the **internal testing** track of `sh.shifu.mobile`. The AAB is Play-only — not one of the 10 release assets.

- **One-time setup (human, trusted workstation):** generate an upload key (SHA-256 fingerprint recorded), create a Google Cloud service account (enable the Google Play Android Developer API), invite it in Play Console for `sh.shifu.mobile` with **View app information** and **Release to testing tracks** only, then set the Gitea secrets `ANDROID_KEYSTORE_B64`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS` (`upload`), `ANDROID_KEY_PASSWORD`, `PLAY_SERVICE_ACCOUNT_JSON`, plus the Gitea **variable** `PLAY_RELEASE_STATUS` (`draft`).
- **First upload is manual:** Play registers the key that signs the first bundle. After that, `make release` handles it via `scripts/play-publish.sh` (service-account JWT, RS256/openssl).
- **versionCode** (`scripts/play-version-code.sh`): `(MAJOR*1e6 + MINOR*1e3 + PATCH)*100 + slot` — stable slot 99, RC slot N (N in 0..98). MAJOR < 21, MINOR/PATCH < 1000, version ≥ 0.1.0.
- Idempotent: a versionCode already on Play is skipped; a new one is uploaded.

---

## Phone UI pointers

- `web/src/useMobileChats.ts` — phone chat list with machine selector.
- `web/src/components/PanelsSheet.tsx` — bottom-sheet panels.
- `web/src/components/phoneUi.ts` — phone-specific layout helpers.
- The phone and desktop share the chat transcript components (`web/src/components/Message.tsx`); backend image results are rewritten to markdown.
- **Offline:** no offline message/upload queue exists at this commit; the app must be online to send messages or uploads. Tracked as #500/#501 (see `project/issues.md` for current status).

---

## Known Behaviour / Constraints

- The webview loads only `http://127.0.0.1:<port>` with the token; the URL is never exposed to JS.
- iOS edge-swipe back is enabled so users can navigate the SPA history natively.
- A busy default port falls back to an ephemeral one; the shell reports the actual origin on restart/resume.
- Real-hardware verification (simulator vs device, install flows) results are not recorded — **OI-03**.
- The mobile app has no notification capability of its own; task completion uses a server-side channel (Telegram/ntfy).

---

## Open Questions

- ❓ **OI-03 — Real-hardware desktop and mobile verification** — DESIGN §9.3–§9.5 / mobile checklists have no recorded results → `project/open-issues.md#oi-03`

---

## Reference Docs

- `mobile/README.md` — user doc (connect, on this phone, building, Play)
- `mobile/src-tauri/tauri.conf.json` — app identity, deep link, minSdk
- `mobile/src-tauri/gen/android/app/build.gradle.kts:19-27` — compile/target 37, arm64
- `mobile/src-tauri/src/local.rs` — LocalCore lifecycle, token rotation, busy-port fallback
- `mobile/src-tauri/src/keystore.rs` — Android Keystore / iOS Keychain
- `mobile/src-tauri/src/ios.rs` — edge-swipe, exclude from backup
- `mobile/src-tauri/gen/android/app/src/main/res/xml/network_security_config.xml` — HTTPS + 127.0.0.1 cleartext
- `Dockerfile.mobile-android` — JDK 17, SDK 36+37, build-tools 36.0.0, NDK r28c, cargo-ndk 4.1.2, Node 22
- `mobile/scripts/build-android.sh`, `mobile/scripts/build-ios.sh` — build entry points
- `mobile/tests/contracts.sh`, `mobile/tests/ios-contracts.sh` — JS static contracts and Android smoke
- `scripts/play-version-code.sh`, `scripts/play-publish.sh` — Play versionCode and upload
- `Makefile` — `mobile-android`, `mobile-ios`, `release`
- `src/embed.rs` — `LocalCore`, cloud attach (controller-only)
- `src/config/mod.rs:872` — Local `BUILTIN_TOOL_NAMES` (11 tools)
- `desktop/DESIGN.md` §9.3–§9.5 — real-hardware checklists (OI-03)
- Gitea #500, #501 — offline queueing tracker items

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — app identity, LocalCore, keystore, iOS glue, cloud attach, 11 Local tools, Android/iOS build/release, JS contracts, offline tracking.

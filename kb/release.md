# Release Pipeline

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `Makefile`, `release-notes/README.md`, `.gitea/workflows/release.yml`, `tests/release.sh`, `desktop/scripts/updater-manifest.sh`, `scripts/play-publish.sh`, `scripts/play-version-code.sh`

---

## Summary

A release is a version bump on a `release/<v>` branch, a required notes file, an annotated tag, and a tag-triggered CI run that builds ten assets plus the Play AAB, signs the updater artifacts, and publishes to Gitea, the shifu bucket, the GitHub mirror, and Google Play. The GitHub tag is pushed manually; the release job waits for it. Publishing is complete-or-absent on Gitea/GitHub, copy-only on shifu, and idempotent on Play. This file owns versioning, the exact asset list, ordering, signing, publishing, the mandatory Discord announcement, and recovery. Build mechanics are in `build.md`; test contracts are in `testing.md`.

---

## Versioning and notes

- The single version source is `[package].version` in the root `Cargo.toml`; `Makefile` reads it into `RELEASE_VERSION`. There is no `.release-version` state file.
- `make release-bump VERSION=X.Y.Z` (or `X.Y.Z-<pre>`) cuts `release/<v>` from `origin/master`; bumps root `Cargo.toml`, `desktop/Cargo.toml` (`[workspace.package]`), `mobile/src-tauri/Cargo.toml`, and `mobile/src-tauri/tauri.conf.json`; updates both lockfiles; promotes notes; commits; and pushes the branch. Stable releases reset `current.md` to a fresh draft; prereleases keep accumulating.
- `make release-tag` requires a clean tree, `HEAD == origin/master`, `release-notes/<v>.md`, and a not-yet-existing tag. It creates an annotated tag whose message is the notes file and pushes the tag.
- `release-check` enforces: `TAG` set and equal to the Cargo version; a valid Play versionCode from `scripts/play-version-code.sh`; desktop/mobile versions in sync via `desktop/scripts/check-version.sh`; `release-notes/<v>.md` present; and `desktop/src-tauri/tauri.conf.json` updater endpoints equal exactly `["<UPDATER_BASE_URL>/latest.json"]`.
- Notes are required. There is no `NOTES=` override and no `Release <v>` fallback. `release-notes/current.md` is the working draft; `release-bump` strips everything before the first `## ` and writes `release-notes/<v>.md`; the tag message and both release bodies use that file.

---

## The ten release assets

| # | Asset | Local path |
|---|---|---|
| 1 | `peakbot-<v>-linux-amd64` | `output/` |
| 2 | `peakbot-<v>-windows-amd64.exe` | `output/` |
| 3 | `peakbot-<v>-macos-universal2` | `output/` |
| 4 | `peakbot-<v>-android-arm64` | `output/` |
| 5 | `PeakBot-Desktop-<v>-linux-x86_64.AppImage` | `output/desktop/` |
| 6 | `PeakBot-Desktop-<v>-macos-universal.zip` | `output/desktop/` |
| 7 | `PeakBot-Desktop-<v>-macos-universal.app.tar.gz` | `output/desktop/` |
| 8 | `PeakBot-Desktop-<v>-windows-x86_64-portable.exe` | `output/desktop/` |
| 9 | `PeakBot-Desktop-<v>-windows-x86_64-setup.exe` | `output/desktop/` |
| 10 | `latest.json` | `output/desktop/` |

The Play upload key AAB is **not** one of the ten assets. `RELEASE_ASSETS` in the `Makefile` is the shared source for Gitea, shifu, and GitHub.

---

## Pipeline order

`make release TAG=<v>` is an explicit sequential recipe. Never run it with `-j`.

1. `release-check`
2. Linux server build + `desktop-linux`
3. `PRUNE=1` builder prune
4. macOS server build + `desktop-macos`
5. prune
6. Windows server build + `desktop-windows`
7. prune
8. Android server build
9. `mobile-android ANDROID_FORMAT=aab`
10. `desktop-updater` (signatures + `latest.json`)
11. `release-publish` (Gitea)
12. `release-publish-shifu`
13. `release-publish-github`
14. `release-publish-play`

`PRUNE=1` produces exactly three builder prunes; without it, none. The per-platform build targets are the single source of the build commands; `release` only calls them.

---

## Publishing

**Gitea (`release-publish`).** Asserts all ten local assets before any HTTP call. Creates a draft release, uploads all ten, then PATCHes `draft:false`. A tag containing `-` is `prerelease:true`; a stable tag is `false`. Any failure deletes the draft, so the result is complete or absent.

**shifu (`release-publish-shifu`).** Uploads the ten assets plus `SHA256SUMS` with `rclone copyto --immutable --checksum` to `peakbot/<v>/`, verifies the public `SHA256SUMS` byte-for-byte and every public `Content-Length`, then moves the mutable `latest.json` pointer for stable tags only. It checks the public `.healthcheck` canary last. There are no deletes and no rollback: a re-run with identical bytes is a no-op; changed bytes fail on the immutable object. Prereleases leave `latest.json` unchanged.

**GitHub mirror (`release-publish-github`).** The Gitea→GitHub push mirror is gone, so a human pushes the tag to GitHub after `make release-tag`. The job waits for the tag (60 tries × 10 s), then: an already-published release with all ten names and matching sizes is a no-op; a leftover draft is deleted; otherwise it creates a draft, uploads the ten assets as raw bodies (`--data-binary`, never multipart), and publishes with `make_latest:"true"` for stable tags and `"false"` for prereleases. Any failure deletes the draft. A published release is never auto-deleted; a name/size mismatch is a manual fix.

**Google Play (`release-publish-play`).** Uses `scripts/play-publish.sh` with a service-account JWT and the upload-key-signed AAB at `output/mobile/PeakBot-Mobile-<v>-android-arm64.aab`. It publishes to the **internal** track; `PLAY_RELEASE_STATUS` is `draft` (default) or `completed`. `versionCode = (major × 1,000,000 + minor × 1,000 + patch) × 100 + slot`, where stable uses slot 99 and `-rc.N` uses N. Re-running with the same versionCode skips the upload. The AAB is not in `RELEASE_ASSETS`.

---

## Updater signing

`desktop-updater` signs the AppImage, Windows `setup.exe`, and macOS `.app.tar.gz` with `tauri signer sign --app-version <v>`, verifies each `.sig` with minisign against the pubkey in `tauri.conf.json`, and builds `latest.json`. The manifest platform keys are exactly `linux-x86_64`, `windows-x86_64`, `darwin-x86_64`, and `darwin-aarch64`; the two Darwin keys share one universal tarball and signature. The private key and password cross the build boundary only as BuildKit secrets; they never enter a layer or a log. Portable Windows and development builds are outside the updater set.

---

## Discord announcement

After a release is verified, post exactly one Discord announcement:

1. Gitea has all ten assets.
2. `https://shifu.patchnotes.com/peakbot/<v>/SHA256SUMS` returns 200.
3. For a stable tag, GitHub `releases/latest` reports `tag_name == <v>`.

The payload is a single embed with `content: "@everyone"` and `allowed_mentions: {"parse":["everyone"]}`; RC tags use the orange title/colour and prerelease wording. Keep field values ≤1024 characters, the description ≤4096, and the whole embed ≤6000. The contract is documentation-only — no repo automation and no test asserts delivery. See OI-07.

---

## CI release workflow

`.gitea/workflows/release.yml` triggers on `push: tags: ['*']`, runs on the `dind` host (no job container) with a 300-minute timeout, checks required tools/secrets, and runs `make release TAG="$GITHUB_REF_NAME" PRUNE=1 CONTAINER_BUILDER=docker GITEA_URL=… OWNER=… REPO=…`. `RELEASE_TOKEN` is mapped to `GITEA_TOKEN`; GitHub, updater, perma-crypto, shifu, Android keystore, and Play service-account credentials ride in the environment. The checkout is pure git, so the Makefile's `origin`-derived values are passed explicitly.

---

## Recovery

- **shifu failed:** re-run `make release-publish-shifu TAG=<v>` with the assets still in `output/`. It is idempotent; a stale public `latest.json` fails loudly and is re-uploaded on the stable path.
- **Gitea published, GitHub failed:** re-run `make release-publish-github TAG=<v>` after pushing the tag to GitHub if it never arrived. Verify `GET https://api.github.com/repos/thepeak99/peakbot/releases/latest` afterwards.
- **Play failed:** re-run `make release-publish-play TAG=<v>`; an already-uploaded versionCode is skipped.
- **Gitea failed:** the draft was deleted; fix the cause and re-run the full pipeline (or the remaining publish step) from the same assets.

---

## Known Behaviour / Constraints

- Publishing steps assert local assets before network calls. Gitea/GitHub are complete-or-absent; shifu is copy-only and never deletes; Play is idempotent by versionCode.
- `make release` is sequential by design; `-j` breaks ordering and asset availability.
- Stable and prerelease differ only by the `-` in the tag: `prerelease`, `make_latest`, and the shifu `latest.json` pointer.
- `release-check` reads the updater endpoint from `tauri.conf.json`; changing the host without changing that file fails the gate.
- The Discord post is manual and unverified by code; a failed webhook does not fail the release pipeline.
- Release notes are never generated from `current.md` at tag time; the promoted `release-notes/<v>.md` is the only body.

---

## Open Questions

- ❓ **OI-07 — Release announcement delivery** — no test or script verifies the Discord webhook permissions or delivery; the 0.30.0 attempt returned 403/1010 → `project/open-issues.md#oi-07`

---

## Reference Docs

- `Makefile` — `RELEASE_VERSION`, `RELEASE_ASSETS`, `release-check`, `release`, `release-bump`, `release-tag`, all publish targets
- `release-notes/README.md` — notes convention and required-file rule
- `release-notes/current.md`, `release-notes/0.30.0.md` — working draft and shipped example
- `.gitea/workflows/release.yml` — tag trigger, timeout, secrets, release command
- `tests/release.sh` — ~100 contract assertions (T01–T86)
- `desktop/scripts/updater-manifest.sh`, `desktop/scripts/test-updater-manifest.sh`, `desktop/scripts/test-assemble-app-tarball.sh` — manifest and tarball contracts
- `scripts/play-publish.sh`, `scripts/play-version-code.sh` — Play Edits API and versionCode formula
- `desktop/scripts/check-version.sh` — root/desktop/mobile version sync
- `desktop/src-tauri/tauri.conf.json` — updater endpoint and pubkey
- `desktop/DESIGN.md` §14 — updater signing design
- `mobile/README.md` — Play release details

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — versioning, notes, ten assets, sequential pipeline, Gitea/shifu/GitHub/Play publishing, updater signing, Discord contract, recovery, OI-07.

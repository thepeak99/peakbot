# Repositories and Artifact Hosts

**last_updated:** 2026-12-01
**confidence:** verified (API checks, URLs)
**source_of_truth:** Gitea/GitHub API, `Cargo.toml` workspace, `.gitea/workflows/`, `Makefile`

---

## Summary

This file records where the code, issues, artifacts, and related repos live. All URLs are public. The Gitea token is read from the environment at write time; no token value is recorded.

---

## Repositories

| Repo | URL | Default branch | Private | Purpose |
|---|---|---|---|---|
| `ai-bots/peakbot` | https://git.patchnotes.com/ai-bots/peakbot | `master` | No | Primary repo: server binary, web UI, core crates, release pipeline |
| `thepeak99/peakbot` | https://github.com/thepeak99/peakbot | `master` | No | GitHub mirror for public download links; tag pushed manually after `release-tag` |
| `ai-bots/skills-peakbot-ops` | https://git.patchnotes.com/ai-bots/skills-peakbot-ops | `main` | Yes | Self-awareness ops skill; not part of this KB |

The GitHub mirror is a bridge, not an automatic sync: the Gitea push-mirror was deleted, and tags must be pushed to GitHub manually after `make release-tag`. The mirror's `releases/latest` API is used for post-release verification.

---

## In-repo workspaces (same repo, separate Cargo workspaces)

| Workspace | `Cargo.toml` | Build target | Purpose |
|---|---|---|---|
| Root | `Cargo.toml` (`default-members=["."]`) | `peakbot` binary and library | Server core, tools, frontends, installer |
| Cloud crate | `crates/cloud/Cargo.toml` | Library `peakbot-cloud` | Pure Cloud Mode protocol (framing, handshake, chain, letters, SAS); no I/O |
| Relay crate | `crates/relay/Cargo.toml` | Binary `peakbot-relay` | Cloud relay server (OIDC login, device auth, chain/letter storage, Pipe forwarding) |
| Mobile shell | `mobile/src-tauri/Cargo.toml` | Library `peakbot-mobile` | Phone Tauri app embedding `LocalCore` in-process |
| Desktop shell | `desktop/Cargo.toml` (separate workspace) | Binary `peakbot-desktop` | Desktop Tauri app supervising the `peakbot` sidecar |

`desktop/` is deliberately a separate Cargo workspace; `cargo test --locked` at the root tests only the root crate (default-members), not the desktop build. The `desktop` CI job uses `--manifest-path desktop/Cargo.toml --workspace` explicitly.

---

## Artifact hosts

| Host | URL | What is served | Notes |
|---|---|---|---|
| Gitea releases | https://git.patchnotes.com/ai-bots/peakbot/releases | All 10 release assets | DRAFT release, uploaded, then published; failure deletes draft |
| Shifu bucket (MinIO) | https://shifu.patchnotes.com | Same 10 assets + `SHA256SUMS` under `peakbot/<v>/`; mutable `peakbot/latest.json` | Immutable versioned objects, mutable `latest.json` pointer; stable tags only |
| Google Play (internal) | App Store link for `sh.shifu.mobile` | Play-only signed AAB | Internal track, versionCode formula; idempotent upload |

---

## CI runner and workflows

CI runs on runner `shinpachi` (label `dind` — Alpine host driving the host docker daemon). Workflows:

| Workflow | Trigger | What it does |
|---|---|---|
| `ci.yml` | `pull_request → master` | `ci` job (release contract, fmt, clippy, tests, cloud/relay crates, Local edition), `desktop` job (Tauri workspace tests, static contracts), `local-android` job (`cargo ndk check`) |
| `mobile.yml` | `workflow_dispatch` | Build Android APK for manual testing |
| `release.yml` | `push: tags: ['*']` | Full release pipeline (build all platforms, publish to Gitea/shifu/GitHub/Play) |

---

## KB location

The KB lives at `kb/` in this repo (`ai-bots/peakbot`). No separate KB repo exists. The `desktop/` and `mobile/` workspaces are not separate repos, so the knowledge-base skill's cross-repo pointer-file rule does not apply.

---

## Access

The Gitea token is in the shell environment at write time (`$GITEA_URL`, `$GITEA_TOKEN`). All API calls for KB research are GET-only. The token is never printed or recorded in the KB.

---

## Reference Docs

- Gitea API: `GET /api/v1/repos/ai-bots/peakbot` (verified 2026-12-01: public, master branch, open_issues_count 52)
- `Cargo.toml` (workspace members)
- `.gitea/workflows/ci.yml`, `mobile.yml`, `release.yml`
- `Makefile` (release-publish targets)
- `desktop/DESIGN.md` §14 (updater endpoints)
- `mobile/README.md` (Play publishing)

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — repos, workspaces, artifact hosts, CI runner/workflows, access.

# Testing and CI Gates

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `.gitea/workflows/ci.yml`, `tests/`, `tests/harness/`, `tests/repl_tests.rs`, `desktop/scripts/test-*.sh`, `mobile/tests/contracts.sh`, `web/package.json`

---

## Summary

PeakBot's proof lives in a large Rust integration harness, inline unit tests, a Vitest frontend suite, and hermetic shell contract suites for packaging and release. CI runs three jobs in `ci.yml` (`ci`, `desktop`, `local-android`) plus `mobile.yml` (manual APK build) and `release.yml` (tag push). This file records where the tests live, the exact local commands that mirror CI, the snapshot discipline, and the static contracts that guard release mechanics. It does not claim a current pass status — that is a CI observation, not a KB fact.

---

## Test layout

| Location | What it contains |
|---|---|
| `tests/*.rs` | ~115 integration test files (79 top-level files) covering boot, config, state, tools, web/API, cloud, remote, vectors, install, and system surfaces |
| `tests/harness/` | `TestHarness` + `MockCompletionModel` + `InMemoryStorage` for agent-driven scenarios |
| `tests/scenarios/` | 25 scenario modules: bash/bg, compaction, context, pipeline, stop, tool-error recovery, reasoning persistence, attachments, cross-agent bg visibility |
| `tests/storage/`, `tests/fixtures/`, `tests/cloud_common/` | Storage fakes, YAML/config fixtures, cloud test support |
| `tests/snapshots/` | `insta` golden files (57 currently), mostly from `tests/repl_tests.rs` |
| `src/**/*.rs` | Inline `#[cfg(test)]` unit tests for pure logic and modules |
| `web/src/*.test.*` | Vitest tests for the SPA (delta sync, cache, adapters, components) |
| `desktop/scripts/test-*.sh` | Hermetic Windows packaging, updater manifest, and macOS tarball contracts |
| `mobile/tests/*.sh` | Android APK/AAB contracts and iOS contracts |
| `crates/cloud/tests/`, `crates/relay/tests/` | Protocol, framing, handshake, SAS, store, privacy, and relay tests |

---

## High-value suites

| Area | Suite |
|---|---|
| Turn-boundary persistence | `tests/turn_boundary_persistence.rs`, `tests/scenarios/persistence_tests.rs`, `tests/persist_*.rs` |
| Config, migration, reload, settings | `tests/config_v2_parse.rs`, `tests/config_v2_runtime.rs`, `tests/config_v2_boot.rs`, `tests/settings_api_tests.rs` |
| Compaction, context, prompts | `tests/scenarios/compaction_tests.rs`, `tests/scenarios/context_tests.rs`, `tests/agent_prompt_tests.rs`, `tests/prompt_persona_tests.rs`, `tests/persona_round_trip_tests.rs` |
| Tools, shell, background processes | `tests/scenarios/bash*`, `tests/scenarios/bg*`, `tests/scenarios/tool_error_recovery*`, `tests/scenarios/unknown_tool_call_recovery*` |
| Delegation and isolation | `tests/scenarios/pipeline_tests.rs`, `tests/scenarios/reasoning_preservation.rs` |
| Attachments, uploads, vision | `tests/attachments_tests.rs`, `tests/uploads_http_tests.rs`, `tests/uploads_config_tests.rs`, `tests/scenarios/attachment_turn_tests.rs` |
| Vector store and reconcile | `tests/vector_*.rs` |
| Web, WS, remote, cloud | `tests/settings_api_tests.rs`, `tests/cloud_api_tests.rs`, `tests/cloud_e2e.rs`, `tests/cloud_first_run.rs` |
| Install/service/system | `tests/install_render_tests.rs`, `tests/system_service_tests.rs`, `tests/paths_roots.rs` |
| Release/packaging | `tests/release.sh`, `desktop/scripts/test-*.sh`, `mobile/tests/*.sh` |

---

## The test harness

```rust
let harness = TestHarness::new()
    .with_text_response("Hello!")
    .build();
let (output, _) = harness.run_prompt("Say hello");
assert!(output.contains("Hello!"));
```

`TestHarness` builds an agent with `MockCompletionModel` (pre-configured text, tool-call, or streamed responses) and `InMemoryStorage`, so scenarios run without API calls or disk state.

---

## Commands (mirror CI locally)

```bash
#-- Root crate: fmt, clippy, tests (default-members = ["."])
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo test --test integration        # integration harness only

#-- Workspace crates not covered by the root default member
cargo clippy --locked -p peakbot-cloud -p peakbot-relay --all-targets -- -D warnings
cargo test --locked -p peakbot-cloud
cargo test --locked -p peakbot-relay

#-- Local edition (phone embed)
cargo clippy --locked --lib --no-default-features -- -D warnings
cargo test --locked --lib --no-default-features
cargo test --locked --lib --no-default-features local_edition_canary -- --exact

#-- Desktop workspace (separate Cargo workspace)
cargo fmt --manifest-path desktop/Cargo.toml --all -- --check
cargo clippy --locked --manifest-path desktop/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --locked --manifest-path desktop/Cargo.toml --workspace
make desktop-test

#-- Frontend gate
cd web && npm ci && npm run lint && npm run typecheck && npm test && npm run build

#-- Hermetic static contract suites
sh tests/release.sh
sh desktop/scripts/test-build-desktop-windows.sh
sh desktop/scripts/test-updater-manifest.sh
sh desktop/scripts/test-assemble-app-tarball.sh
sh mobile/tests/contracts.sh
sh mobile/tests/ios-contracts.sh
```

The pre-commit gate in root `agents.md` is `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`; the CI commands above are stricter in places (`--locked`, workspace crates, Local edition).

---

## CI jobs and workflows

| Workflow | Trigger | Jobs / behaviour |
|---|---|---|
| `ci.yml` | `pull_request` → `master` | `ci` (30 min): release contract tests → Node 22 frontend gate → fmt → clippy `-D warnings` → `cargo test --locked` → cloud/relay crates → Local edition + `local_edition_canary`; `desktop` (45 min): webkit/gtk deps + placeholder sidecar → desktop workspace fmt/clippy/test → mobile crate + contracts → Windows static tests → updater + macOS tarball tests; `local-android` (60 min): builds the mobile toolchain image and runs `cargo ndk -t arm64-v8a check --locked -p peakbot --lib --no-default-features` |
| `mobile.yml` | `workflow_dispatch` | Builds the Android APK via `make mobile-android`; prints each APK's size + sha256 because the Alpine runner has no `node` for upload-artifact |
| `release.yml` | tag push | Runs `make release TAG=… PRUNE=1` on the Alpine `dind` host (300 min); see `release.md` |

The `ci` job uses a `rust:1.100.0` container and a pure-git checkout. The `local-android` and `release` jobs run on the host because they drive Docker. There is no JavaScript action in the workflows; steps are shell commands.

---

## Snapshots

`tests/repl_tests.rs` uses `insta`; 57 `.snap` files live in `tests/snapshots/`. Inspect changes with `cargo insta review` (or `cargo insta accept` after review). Never commit `.snap.new` files. A deliberate UI change or version bump is the normal reason a snapshot changes; an unexpected diff is a regression.

---

## Ignored tests

Tests that need a host facility are `#[ignore = "reason"]`:

| Test | Why ignored / how to run |
|---|---|
| `desktop/core/tests/fontconfig_host.rs` | Needs host fontconfig; `make desktop-fonttest` fetches the font and runs `--ignored` |
| `tests/memory_incident_comparison.rs` | Manual incident harness; set `PEAKBOT_INCIDENT_TRANSCRIPT` |
| `tests/scenarios/chat_render_tests.rs` performance probe | Run with `--release --ignored --nocapture` |
| `tests/scenarios/stop_tests.rs` two-stage stop | Awaits a public mid-turn stop seam; covered at lib level |
| `tests/arena_cap.rs` child fixture | Spawned out-of-process by the non-ignored parents |
| Windows Task Scheduler service test | Requires Windows; no Windows CI runner |

CI rule: a test that needs network access or an external binary must be ignored rather than made flaky. Run ignored tests locally with `cargo test -- --ignored` when the facility exists.

---

## Known Behaviour / Constraints

- The root workspace has `default-members = ["."]`; `cargo test --locked` at the root does **not** test `crates/cloud`, `crates/relay`, or `mobile/src-tauri`. Use the explicit `-p` commands. `desktop/` is a separate workspace and needs `--manifest-path desktop/Cargo.toml`.
- The static suites are hermetic: no Docker build, no cargo build, no network. `tests/release.sh` makes ~100 shell assertions (T01–T86) over the Makefile and workflows.
- A node-free `cargo build` gets the `build.rs` stub SPA; the real frontend is built by the Node stage or `make web`. CI runs the frontend gate before Rust so `web/dist` is populated.
- The release contract suite sets its own git identity in throwaway clones; it does not mutate the worktree.
- A missing `cargo-insta` binary means `cargo insta review` is unavailable; read `.snap.new` diffs manually and move only eyeballed files.
- This KB records test locations and commands, not a green/red status. Re-run the gate before relying on it.

---

## Reference Docs

- `.gitea/workflows/ci.yml` — three jobs, exact steps, runner/container
- `.gitea/workflows/mobile.yml`, `.gitea/workflows/release.yml` — manual APK build and tag-triggered release
- `tests/harness/test_harness.rs`, `tests/harness/mod.rs` — harness and mock model
- `tests/repl_tests.rs`, `tests/snapshots/` — insta snapshots
- `tests/turn_boundary_persistence.rs` — persistence boundary proof
- `tests/release.sh` — release pipeline contract assertions
- `desktop/scripts/test-build-desktop-windows.sh`, `desktop/scripts/test-updater-manifest.sh`, `desktop/scripts/test-assemble-app-tarball.sh` — static desktop contracts
- `mobile/tests/contracts.sh`, `mobile/tests/ios-contracts.sh` — mobile contracts
- `web/package.json` — frontend scripts and Vitest
- `Makefile` — `desktop-test`, `desktop-test-windows`, `desktop-fonttest`
- `agents.md` — pre-commit gate and testing section (verify against this file)

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — test layout, high-value suites, local/CI commands, three jobs and three workflows, snapshots, ignored tests, static contracts.

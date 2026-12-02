# Reference — Canonical Sources, Glossary, Env and Flags

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `Cargo.toml`, `src/config/mod.rs`, `src/config/resolve.rs`, `src/tools/env.rs`, `src/ui/ui_trait.rs`, `src/ui/wire.rs`, `crates/cloud/src/constants.rs`, `Makefile`

---

## Summary

This is the lookup file: the one place to find the canonical source for a volatile table, the meaning of a term, an environment variable, a CLI flag, or a known documentation-versus-code conflict. It does not restate the contracts owned by the domain files; it points at the owner or the exact symbol. The snapshot is PeakBot `0.30.0` at `019720f5aee8f8d26b64640b2241714d5d4f4d00` (2026-12-01). If code and this KB disagree, code wins — fix the KB.

---

## Canonical source map

| If you need… | Read |
|---|---|
| Exact built-in tool names | `BUILTIN_TOOL_NAMES` in `src/config/mod.rs` (18 host / 11 Local) |
| Registration order and filters | `builtin_tool_names` in `src/tools/env.rs`; `add_builtin_tools` in `src/providers/mod.rs` |
| Slash commands | `builtin_commands()` in `src/ui/ui_trait.rs` |
| Boot-only config keys | `boot_only_diff` in `src/config/resolve.rs` (7 keys) |
| Config defaults and schema | `src/config/file.rs` + `src/config/mod.rs`; validation in `src/config/resolve.rs` |
| Web routes | routers in `src/ui/web/` (`mod.rs`, `settings.rs`, `uploads.rs`, `conversations.rs`, `notify.rs`, `cloud_api.rs`, `remote/`) |
| Wire protocol version | `PROTOCOL_VERSION` in `src/ui/wire.rs` (1) |
| Cloud protocol constants | `crates/cloud/src/constants.rs` (`PROTOCOL_VERSION` 1, `PIPE_VERSION` 3) |
| Cloud-first config bytes | `CLOUD_FIRST_CONFIG` in `src/boot.rs` |
| Release asset names | `RELEASE_ASSETS` in `Makefile` (10) |
| CI workflow truth | `.gitea/workflows/ci.yml`, `.gitea/workflows/mobile.yml`, `.gitea/workflows/release.yml` |
| Vector store contract | `docs/vector-db.md` + `src/vector/mod.rs` |
| Desktop design | `desktop/DESIGN.md` + amendments §11–§16 |
| Mobile build and LocalCore | `mobile/README.md`, `mobile/src-tauri/src/local.rs`, `src/embed.rs` |
| Install/service/paths | `src/install/`, `src/paths.rs`, `src/main.rs` |
| Conversation state and persistence | `src/state/state_manager.rs`, `src/storage/file_storage.rs` |
| Turn loop and prompts | `src/lib.rs`, `src/hooks/`, `src/context_manager.rs`, `src/system_prompt_*.txt` |
| Provider/alias/vision/cost | `src/providers/`, `src/config/model_registry.rs`, `src/vision.rs` |

---

## Environment variables

| Variable | Effect |
|---|---|
| `PEAKBOT_WEB_TOKEN` | Web token fallback; precedence `--token` > env > `general.web.token` |
| `PEAKBOT_SHELL` | Overrides shell auto-detection for `bash`/`bash_bg` or `powershell`/`powershell_bg` |
| `PEAKBOT_SNIFF` | Arms the wire-truth JSONL capture; the value is the output path |
| `PEAKBOT_NO_OPEN` | Suppresses opening a browser (set by the service unit and `make dev`) |
| `MALLOC_ARENA_MAX` | Any non-empty value skips PeakBot's `M_ARENA_MAX=2` cap; unset/empty applies the cap |
| `RUST_LOG` | `tracing` filter directives; unset defaults are mode-specific |
| `PERMA_CRYPTO_TOKEN` | Read-only token for the private `perma-crypto` git dependency; BuildKit secret only |
| `GITEA_TOKEN` / `RELEASE_TOKEN` | Gitea release API token (`RELEASE_TOKEN` maps to `GITEA_TOKEN` in CI) |
| `GH_RELEASE_TOKEN` | GitHub mirror release token |
| `TAURI_SIGNING_PRIVATE_KEY`, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | Updater signing key and password; BuildKit secrets only |
| `SHIFU_S3_ENDPOINT`, `SHIFU_S3_ACCESS_KEY`, `SHIFU_S3_SECRET_KEY` | shifu/MinIO upload target and credentials |
| `ANDROID_KEYSTORE_B64`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, `ANDROID_KEY_PASSWORD` | Android release signing; needed for `ANDROID_FORMAT=aab` |
| `PLAY_SERVICE_ACCOUNT_JSON` | Google Play Edits API service-account JSON |
| `PLAY_RELEASE_STATUS` | Play track status: `draft` (default) or `completed` |
| `APPLE_DEVELOPMENT_TEAM` | iOS host build team identifier |

Make-level variables: `CONTAINER_BUILDER` (podman then docker), `PRUNE`, `TAG`, `VERSION`, `ANDROID_FORMAT`, `OUTPUT_DIR`, `GITEA_URL`, `OWNER`, `REPO`, `GH_MIRROR_REPO`.

---

## CLI flags and subcommands

| Form | Meaning |
|---|---|
| `peakbot` | Web UI (default) |
| `peakbot --tui` | Terminal UI; conflicts with stdio and web flags |
| `peakbot --stdio` | NDJSON stdio frontend; stdout is protocol-only |
| `--bind <addr>` | Web bind; non-loopback requires a token; conflicts with `--tui`/`--stdio` |
| `--token <secret>` | Web token; guards every route |
| `--tls` / `--tls-name <NAME>` | HTTPS with the built-in CA; `--tls-name` repeatable and requires `--tls` |
| `--profile <name>` | Pins a global profile; repo profiles ignored; `/profile` refused |
| `peakbot install` | Copy the running binary to the per-user install target |
| `peakbot service install|uninstall|status` | Manage the login service; `install` accepts `--bind`, `--token`, `--tls`, `--tls-name` |
| `peakbot vectors merge-driver <O> <A> <B> <P>` | Git merge driver for the vector DB |

`peakbot --tui install` is a clap error by design; subcommands dispatch before `Config::load()`.

---

## Documentation-versus-code conflict ledger

Code and tracked tests at the pinned commit win. The stale claim is recorded here; the current behavior is stated in the owner file.

| Stale document claim | Current truth | Owner |
|---|---|---|
| `README.md` badge says `0.5.0`, “terminal-first”, “11 Built-in Tools”, providers omit Anthropic, no desktop/mobile/cloud/relay | `0.30.0`; web UI is the default; 18 host built-ins (11 Local); five provider types; desktop/mobile/cloud/relay are first-class | `architecture.md`, `providers.md` |
| Root `agents.md` says `Dockerfile.android` uses NDK r28c | `Dockerfile.android` uses r27c; the **mobile** toolchain uses r28c (`28.2.13676358`) | `build.md`, `mobile.md` |
| Root `agents.md` omits `mobile.yml`, the `local-android` job, and `crates/relay` | Three workflows and three `ci.yml` jobs exist; the relay crate is implemented and tested | `testing.md`, `cloud-relay.md` |
| Root `agents.md` has older bash-truncation wording, an incomplete REPL table, a short bg-kill list, and a fixed MCP callback port (9999) | Truncation is a line-based head/tail window (`src/tools/bash.rs`); `builtin_commands()` has 21 entries; `/cd` and the other reset/swap verbs call `reset_conversation_state`, which clears bg; MCP binds an ephemeral loopback port and prints it | `tools.md`, `frontends.md`, `mcp.md` |
| `release-notes/README.md` example says “all 8 assets” | The pipeline publishes 10 assets plus a Play-only AAB | `release.md` |
| `crates/relay/Cargo.toml` header says “SKELETON (TDD)” and `todo!()` bodies | Pass A + B implemented; tested in CI; no `todo!` in relay/cloud sources | `cloud-relay.md` |
| `crates/relay/src/lib.rs` cites an out-of-tree relay design document | The document is not tracked in this repo; use the crate source and `cloud-relay.md` | `cloud-relay.md` |
| `desktop/DESIGN.md` §2 file list is a historical snapshot | §11–§16 amendments are the current contract; §12 carries an explicit superseded banner | `desktop.md` |
| `docs/memory-optimization-tracker.md` links `memory-optimization-plan.md` | The plan file is not tracked; the link is dangling. Current persistence behavior is turn-boundary | `state.md` |
| `docs/tool-time-budget-design.md` is sometimes cited as the budget design | Not tracked at this commit (`git ls-files docs` has only `vector-db.md` and `memory-optimization-tracker.md`); the implementation is `src/tools/time_budget.rs` | `tools.md` |
| Gitea #374 is closed, so the HTTPS readiness gap is fixed | The probe is still a bare TCP connect for `https://`; closed is not implemented | `desktop.md`, OI-02 |

---

## Glossary

| Term | Meaning |
|---|---|
| Agent / orchestrator | The agent a conversation talks to; runs the turn loop and may delegate |
| Subagent | A role run by `delegate` on a fresh context; returns one string; no nested delegation |
| Profile | A named working setup: tools/MCPs/env/memory/vector/UI and an ordered agent list |
| Selection | The `(profile, agent)` pair bound to a conversation; locked after the first turn |
| Edition | `host` (default, full tools/CLI/TUI) or Local (`--no-default-features`, phone embed) |
| Turn | One prompt through tool dispatch to a final reply and `TurnEnd` |
| Lane | Message source used to filter wire history: orchestrator, subagent, or background |
| Sticky session | A web session bound to `?convo=`; survives socket loss and re-attaches |
| `history_epoch` | 53-bit generation stamp bumped on compaction, replacement, or clear; delta lineage |
| Vector store v2 | Fingerprint + manifest; repo-contained (relative IDs, reconcile) or local (absolute IDs) |
| Reconcile | Automatic re-index on the pending marker, HEAD change, DB stamp, or before doc tools |
| Merge driver | `peakbot vectors merge-driver`, invoked by git for the vector DB |
| MCP | Model Context Protocol server; process-wide, filtered per profile |
| Remote profile | Another PeakBot server used as a profile through the local relay |
| Cloud Mode | Relay-account device linking and cloud-first boot; configured by `general.cloud` |
| Relay | Server that authenticates devices and forwards opaque Pipe traffic |
| Chain | Append-only device history in the relay store |
| SAS | Six-word short authentication string shown during enrollment |
| Seed | Device identity secret held by a `SeedStore` (OS keyring or 0600 file) |
| Pipe v3 | Duplex, role-namespaced stream framing version |
| Purpose | The one-line tool input injected by PurposeGate |
| Time budget | The per-tool wall-clock wrapper; timeout/panic return as normal tool results |
| Boot-only | A setting read once at boot; a change needs a restart |
| `INTERRUPTED` | The sanitized tool result for a call with no recorded result |
| `response_id` | Grouping key for orchestrator rows in the wire history |

---

## High-value questions and owners

| Question | File |
|---|---|
| How does it boot? host vs Local? | `architecture.md` |
| When is a conversation saved? | `state.md` |
| Which config key / why did my edit not apply? | `config.md` |
| Which tools does an agent have? | `tools.md` |
| Profiles, agents, subagents, isolation? | `delegation.md` |
| Vector, skills, memory feature? | `knowledge.md` |
| Web routes, WS, SPA, TUI, slash commands? | `frontends.md` |
| Cloud sign-in / enrollment / relay? | `cloud.md`, `cloud-relay.md` |
| Another PeakBot as a profile? | `remote.md` |
| Tokens, TLS/CA, confinement, IPC? | `security.md` |
| Desktop or mobile shell? | `desktop.md`, `mobile.md` |
| Build / tests / release / operations? | `build.md`, `testing.md`, `release.md`, `operations.md` |
| Full task routing | `agents.md` §Task routing |
| Runnable profiles/agents/subagents examples | `examples/agent-team/`, `examples/agent-dev-team/` |
| Current unknowns | `project/open-issues.md`; tracker state in `project/issues.md` |

---

## Known Behaviour / Constraints

- This file is the only place a stale-doc claim may be quoted; do not copy ledger text into a domain file as current behavior.
- The snapshot is a point in time: re-verify a volatile table against its canonical source before relying on it after the commit moves.
- No token values, real CA pins, webhook URLs, chat IDs, or signing passwords appear here; names are placeholders.

---

## Reference Docs

- `Cargo.toml` — version, workspace members, features
- `src/config/mod.rs` — `BUILTIN_TOOL_NAMES`, defaults, config save
- `src/config/resolve.rs` — `Config::parse`, `boot_only_diff`
- `src/tools/env.rs` — `builtin_tool_names`
- `src/ui/ui_trait.rs` — `builtin_commands`
- `src/ui/wire.rs` — `PROTOCOL_VERSION`
- `crates/cloud/src/constants.rs` — cloud protocol/pipe constants
- `src/tools/time_budget.rs` — tool budget implementation
- `Makefile` — `RELEASE_ASSETS` and Make variables
- `.gitea/workflows/ci.yml`, `.gitea/workflows/mobile.yml`, `.gitea/workflows/release.yml` — workflows
- `docs/vector-db.md`, `docs/memory-optimization-tracker.md` — tracked docs and the dangling-link example
- `desktop/DESIGN.md`, `mobile/README.md` — authoritative shell docs
- `README.md` — stale marketing page (see the ledger)

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — canonical source map, env/flags, documentation-versus-code ledger, glossary, task routing.

# Architecture — System Map

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `Cargo.toml`, `src/main.rs`, `src/boot.rs`, `src/session.rs`, `src/embed.rs`, `src/paths.rs`

---

## Summary

PeakBot is a single Rust binary that ships three frontends (web UI by default, TUI via `--tui`, NDJSON stdio via `--stdio`) and can be embedded in-process in the mobile app. The binary is one Cargo workspace member (the root crate); `crates/cloud` (pure protocol) and `crates/relay` (relay server) are sibling crates in the same repo. `desktop/` is a separate Tauri workspace that supervises the `peakbot` binary as a sidecar. The binary has two editions: **host** (default, full feature set) and **Local** (phone embed, reduced tools). The boot sequence is identical for all frontends except for policy decisions (where config comes from, what a broken config means).

---

## Workspace and crates

| Crate | Path | Type | Role |
|---|---|---|---|
| Root `peakbot` | `Cargo.toml` (member `.`) | Binary + library | Agent core, tools, web server, TUI, stdio, installer |
| `crates/cloud` | `crates/cloud/` | Library (`peakbot-cloud`) | Pure Cloud Mode protocol: framing, handshake, chain, letters, SAS. No I/O, no tokio. |
| `crates/relay` | `crates/relay/` | Binary (`peakbot-relay`) | Cloud relay server: OIDC login, device WebSocket auth, chain/letter storage in SQLite, Pipe forwarding |
| `mobile/src-tauri` | `mobile/src-tauri/` | Library (`peakbot-mobile`) | Tauri phone shell embedding `peakbot::embed::LocalCore` in-process |
| `desktop/` | `desktop/` (separate workspace) | Binary (`peakbot-desktop`) | Tauri desktop shell supervising the `peakbot` sidecar |

`default-members = ["."]` means `cargo test --locked` at the root tests only the root crate. The `desktop` CI job uses `--manifest-path desktop/Cargo.toml --workspace`.

---

## Host vs Local edition

- **Host edition** (default, `--features host`): full feature set — shell tools (`bash`, `bash_bg`), MCP servers, vector DB, TUI (`ratatui`), CLI (`clap`), `open`, keyring, systemd/dbus integration.
- **Local edition** (`--no-default-features`): the phone embed. Exactly 11 built-ins: six file tools (confined to the conversation's upload folder) + `fetch_url`, `fetch_page`, `think`, `todo`, `web_search` (only if `general.search` is set). No shell, no MCP, no vector DB, no TUI/CLI, no skills discovered. Uses separate system prompts (`src/system_prompt_persona_local.txt`, `src/system_prompt_core_local.txt`). File paths resolve through `Workspace::Confined`, which reads anywhere in the conversation's upload folder and writes only under `work/`.

The Local edition is built for embedding in `mobile/src-tauri/src/local.rs`, which runs a `LocalCore` on a loopback listener (`PORT: u16 = 47823`) and serves the webview only on `http://127.0.0.1:<port>`. The embedder calls `init_roots()` to relocate every PeakBot path under its own sandbox.

Parse rejections on the Local edition are literal: non-empty `mcps:` → `"MCP servers are not available in PeakBot on this phone"`; `vector_db:` → `"vector databases are not available in PeakBot on this phone"`; a host-only tool name → ``"`{tool}` isn't available in PeakBot on this phone. Available tools: {}."``.

---

## Boot sequence (`run()` in `src/main.rs`)

1. Sniff subsystem from env (`PEAKBOT_SNIFF`)
2. Resolve config dir + global/repo paths
3. **Step 0 migration** for every mode (legacy 0.23 → 0.24), before any config read
4. Load skills for the boot cwd
5. `Config::load` (global + repo), with cloud-first bootstrap if global config is missing (web mode, not pinned, no repo config). A **missing** global config therefore boots Ready with a cloud-only `CLOUD_FIRST_CONFIG` — `needs_setup` remains only for an **invalid** config or a failed write. TUI/stdio, `--profile` pins, and a repo `.peakbot/config.yaml` never trigger creation.
6. Relay-only refusal for TUI/stdio + `--profile` validation
7. Publish HTTP timeouts (`http::init_timeouts`) — boot-only
8. Detect shell (`ShellKind::detect` from `$SHELL`/`%COMSPEC%`)
9. Load MCP servers once (process-wide)
10. Build `SessionDeps` (config, skill registry, MCP handles, storage, shell kind, upload store, turn-end channel)
11. Dispatch: `run_web` (default) or one `create_session` for TUI/stdio

---

## Session model: `SessionDeps` vs `Session`

`SessionDeps` is built once at boot and shared: config, skill registry, MCP handles, boot notices, shell kind, shared storage, profile pin, upload store, turn-end channel.

`create_session` builds a fresh `Session` per conversation: a new `StateManager`, resolved cwd/selection/model, built agent, initialized conversation. On the web UI, there is one session per conversation (built on demand from the shared `SessionDeps`). TUI/stdio build exactly one session total.

Teardown is by channel close: dropping `Session` drops `action_sender`; `run_loop` observes the closed channel, aborts the agent loop, answers any in-flight tool call as `INTERRUPTED`, kills that session's PTY children, and flushes the conversation if anything is in-flight.

---

## Process-wide singletons (set at boot, never mid-run)

| Singleton | Module | Note |
|---|---|---|
| HTTP timeouts (`connect_timeout_secs`, `read_timeout_secs`) | `src/http.rs` | Published once; `read_timeout_secs` is a generation ceiling for non-streaming completions |
| Vector DB handle registry | `src/vector/mod.rs` | One DB per resolved `db_path`, shared across profiles/reloads |
| Cloud boot handle | `src/cloud/mod.rs` (`BOOT_HANDLE`) | One `CloudLink` actor owns the relay socket and identity |
| Paths roots | `src/paths.rs` | `init_roots()` lets an embedder relocate every path under its sandbox |
| Turn-end broadcast channel | `src/notify.rs` | One channel per process, built by `boot::session_deps` |

---

## Frontends

| Frontend | Flag/Build | Entry | Session model |
|---|---|---|---|
| Web UI | default | `src/ui/web/` | One session per conversation (sticky by `?convo=<uuid>`) |
| TUI | `--tui` | `src/ui/repl/` | One session total (ratatui) |
| Stdio | `--stdio` | `src/ui/stdio/` | One session total (NDJSON) |
| Desktop shell | separate `desktop/` workspace | `desktop/src-tauri/` | Supervises sidecar; connects via loopback web |
| Mobile shell | `mobile/src-tauri/` | `mobile/src-tauri/src/` | Embeds `LocalCore` in-process |

---

## Platform paths (unset = platform defaults)

| Path | Unset | Set via `init_roots()` |
|---|---|---|
| Config | `~/.config/peakbot` (Linux) / `%APPDATA%\peakbot` (Windows) / `~/Library/Application Support/com.peakbot.peakbot` (macOS) | `<config>/config.yaml` |
| Data (conversations, uploads, global skills) | `<data_local>/peakbot` | `<data>/conversations`, `<data>/uploads`, `<data>/skills` |
| Cache (TLS CA, MCP OAuth) | `~/.cache/peakbot` | `<cache>/tls`, `<cache>/mcp-auth` |
| Uploads (per conversation) | `<uploads>/<convo>/<id>/<name>` | same relative structure under `<data>/uploads` |

---

## Logging defaults

- `RUST_LOG` wins when set
- Otherwise: web/stdio = `error,peakbot=warn`; TUI = `error` (its logs share the stdout ratatui draws on)
- `log_internal_errors(false)` avoids panics on dead stderr
- Recommendation for a service install: `RUST_LOG=peakbot=info` (systemd: `[Service] Environment=RUST_LOG=peakbot=info`)

Transient-retry warnings (main agent and sub-agent) are recorded by default in web/stdio mode; TUI hides them unless `RUST_LOG` is overridden.

---

## Key environment and CLI knobs

| Variable/Flag | Effect |
|---|---|
| `PEAKBOT_WEB_TOKEN` | Web token precedence: `--token` > `$PEAKBOT_WEB_TOKEN` > `general.web.token` |
| `PEAKBOT_SHELL` | Override shell detection for tool invocation |
| `PEAKBOT_SNIFF` | Subsystem sniffing (internal) |
| `PEAKBOT_NO_OPEN` | Suppress opening the browser at boot |
| `MALLOC_ARENA_MAX` | Cap glibc thread cache (applied at boot by `src/arena_cap.rs`) |
| `RUST_LOG` | Logging verbosity |
| `--tui` / `--stdio` / `--bind` / `--token` / `--tls` / `--tls-name` / `--profile` | CLI flags (see `reference.md`) |

---

## Known Behaviour / Constraints

- **One binary, three frontends, one boot:** all frontends share `boot::session_deps`; only policy differs (config source, broken-config handling).
- **No cross-session state sharing:** each web conversation gets its own `StateManager`; TUI/stdio have one.
- **Process-wide singletons are boot-only:** HTTP timeouts, paths roots, vector handle registry, CloudLink, and the turn-end channel are fixed before any session.
- **The Local edition is a distinct build:** it is not a runtime toggle; `--no-default-features` changes the tool set, prompts, and parse rejections.

---

## Reference Docs

- `Cargo.toml` — workspace members
- `src/main.rs` — `run()` boot sequence, CLI args
- `src/boot.rs` — `session_deps`, `web_boot`, `cloud_first_allowed`
- `src/session.rs` — `create_session`, teardown
- `src/embed.rs` — `LocalCore` for the phone embed
- `src/paths.rs` — platform path roots
- `src/arena_cap.rs` — malloc arena cap
- `src/http.rs` — HTTP timeouts
- `src/notify.rs` — turn-end channel
- `tests/paths_roots.rs`, `tests/local_core.rs`, `tests/config_v2_boot.rs`

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — workspace map, host vs Local edition, boot sequence, session model, process-wide singletons, frontends, platform paths, logging, env/CLI knobs.

# Configuration and Validation

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/config/`, `src/ui/web/settings.rs`, `tests/config_v2_*.rs`

---

## Summary

`config.yaml` is the operator's single interface to PeakBot. Exactly four top-level blocks: `providers` (models), `mcps` (MCP servers), `profiles` (named working setups), and `general` (everything else). `Config::parse` is the one boundary — it does no I/O and collects all semantic errors. A per-repo `.peakbot/config.yaml` may contain only `profiles:`. Live reload happens on session verbs, never by filesystem watcher.

---

## The four top-level blocks

Every struct is `#[serde(deny_unknown_fields)]`. Unknown keys anywhere are a load error.

| Block | Content |
|---|---|
| `providers:` | List of `ProviderEntry` (name, type, api_key, base_url, models) |
| `mcps:` | List of `McpServerConfig` (name, transport type, command/args or url, auth) |
| `profiles:` | Ordered map of profile names → `ProfileDef` (tools, mcps, fetch_url, env, memory, vector_db, agents) |
| `general:` | All cross-cutting settings (web, search, context, conversation, timeouts, http, uploads, notifications, cloud) |

**Global vs repo precedence:** repo profiles override global ones with the same name (replaced entirely, not merged). The repo file may contain only `profiles:`. `--profile <name>` pins a global profile: every conversation runs under it, `/profile` is refused, repo files are ignored.

---

## Defaults (verified)

| Key | Default | Source |
|---|---|---|
| `general.web.bind` | `127.0.0.1:7823` | `src/ui/web/mod.rs` |
| `general.web.token` | none | `src/config/file.rs` |
| `general.web.tls` | false | `src/config/file.rs` |
| `general.web.session_ttl_secs` | 600 | `src/config/file.rs` |
| `general.web.reaper_tick_secs` | 60 | `src/config/file.rs` |
| `general.search` | absent (off) | `src/config/file.rs` |
| `general.context.threshold` | 0.8 | `src/config/mod.rs` |
| `general.context.keep_recent` | 5 | `src/config/mod.rs` |
| `general.context.enabled` | true | `src/config/mod.rs` |
| `general.context.compaction_model` | absent (use current model) | `src/config/mod.rs` |
| `general.conversation.auto_save` | true (hand-rolled) | `src/config/file.rs` |
| `general.agent_max_turns` | 50 | `src/config/file.rs` |
| `general.cost_tracking` | true | `src/config/file.rs` |
| `general.retry.max_retries` | 3 | `src/config/mod.rs` |
| `general.retry.initial_delay_ms` | 1000 | `src/config/mod.rs` |
| `general.retry.max_delay_ms` | 30000 | `src/config/mod.rs` |
| `general.retry.backoff_factor` | 2.0 | `src/config/mod.rs` |
| `general.timeouts.tool_secs` | 1800 | `src/config/mod.rs` |
| `general.timeouts.delegate_secs` | 7200 | `src/config/mod.rs` |
| `general.http.connect_timeout_secs` | 30 | `src/config/mod.rs` |
| `general.http.read_timeout_secs` | 1800 | `src/config/mod.rs` |
| `general.uploads.max_file_mb` | 50 | `src/config/mod.rs` |
| `general.uploads.max_files` | 10 | `src/config/mod.rs` |
| `general.notifications.enabled` | true | `src/config/file.rs` |
| `general.cloud` | absent (off) | `src/config/file.rs` |
| provider `max_tokens` | 4096 | `src/config/mod.rs` |
| memory `threshold_bytes` | 51,200 | `src/config/mod.rs` |
| image cap (attachments) | 10 MiB | `src/vision.rs` |
| Anthropic inline image cap | 5 MiB base64 | `src/config/mod.rs` |

Positional defaults: first **local** profile is the default (first remote when no local profile exists); first agent inside a profile is the default.

---

## Validation rules (high-value)

| Rule | Details | Error |
|---|---|---|
| Names | `^[A-Za-z0-9_ .-]{1,64}$`, trimmed, no duplicates; `orchestrator` reserved for subagent name | E3 / S1 |
| Agent `model` | Required, must resolve; unknown alias error names declared aliases | agent resolution |
| `core_guidance: false` | Requires a non-blank `persona` | `src/config/resolve.rs:1153` |
| Subagent `persona` | Error: "subagents have no persona — the prompt is the subagent's whole persona" | `src/config/resolve.rs:849` |
| Subagent `prompt` | Required and non-blank | — |
| Subagent model inheritance | If alias equals the agent's, inherits the orchestrator's effective model | `src/config/resolve.rs:480-493` |
| `NameFilter` | `enabled: false` allows nothing; non-empty `only` is allowlist; otherwise `disabled` is blocklist; both lists set is error | — |
| `delegate` not filterable | Naming it in `tools:` is a dedicated error | F3 |
| Unknown tool/MCP/tab names | Errors (unknown **skill** names are warnings) | — |
| `vector_db` presence = on | Same resolved `db_path` with different embeddings in two profiles is error | — |
| Timeouts | `tool_secs` and `delegate_secs` must be `1..=86400` | `src/config/mod.rs:467-472` |
| Zero profiles | Legal iff `general.cloud` is set (phone cloud-controller mode, P5) | E2 |
| Remote profiles | Global-only; only `remote` + `ui.color`; https or loopback http; exact `sha256:` pin required for https; `.`/`..` names refused; unique `(origin, target profile)` | RP rules |

---

## Migration (0.23 → 0.24)

- **Boot step 0** migrates a legacy global file in every mode, plus the boot cwd's repo file (unless `--profile` pins)
- The original is kept create-only as `config.yaml.pre-0.24` (mode 0600), never overwritten
- The new file gets a header comment with the migration notes
- Legacy `web-token` file → `general.web.token` (renamed `web-token.bak`)
- Failed global migration stops boot (windowed web shows the reason in first-run)
- **Reload never migrates:** a legacy repo file is reported and ignored; the warning tells the user to restart

Config writes use a locked sequence: backup to `config.yaml.bak` (0600) → write `config.yaml.tmp` (0600) → `sync_all` → rename. Comments are not preserved; the save notice says so.

---

## Live reload

**Trigger:** every session verb (`/new`, `/model`, `/cd`, `/load`) re-reads both config files, re-scans skills for the target cwd, and re-resolves/rebuilds the agent. A parse error keeps the previous config. There is no filesystem watcher.

**Boot-only keys (re-read but ignored at runtime):** `boot_only_diff` returns changes to `mcps`, `general.web`, `general.http`, `general.uploads`, `general.conversation`, `general.notifications`, `general.cloud`. Each is reported as `⚠ <key> change ignored — restart to apply.`.

The fresh config **is adopted** (`ctx.config = Arc::new(fresh)`) even for boot-only keys; the already-built subsystems (web listener/TLS, HTTP client factory, upload store, storage, notification channel, MCP subprocesses, CloudLink) keep their boot values. The warning describes the subsystem, not the config object.

**`/cd` rebinding:** `/cd` reloads for the target tree, applies "repo profiles win", keeps the active model when the `(profile, agent)` pair is unchanged, otherwise uses the new agent's starting model, and rolls back on failure.

---

## Settings API

| Endpoint | Method | Description |
|---|---|---|
| `/api/settings` | GET | Current config (hash) + boot-only restart-required list + `edition` (full/local) + `cloud_only` (true if `general.cloud` set and no home profile) |
| `/api/settings` | PUT | Save new config (validated server-side by `Config::parse`) |
| `/api/settings/migrate` | POST | Manual migration (boot-only) |

In repo scope, only `profiles:` is editable; other panes show global values read-only. Under `--profile` pin, the settings API returns 403.

---

## Known Behaviour / Constraints

- **Unknown keys are hard errors:** every struct is `deny_unknown_fields`; a typo fails the load, not silently ignored.
- **Boot-only keys adopt the new config object but keep the old subsystem:** the warning describes the subsystem, not the config.
- **Reload never migrates:** a legacy repo file is reported and ignored; restart to migrate.
- **Comments are not preserved on save:** the atomic writer serializes the parsed config.
- **Zero profiles only with `general.cloud`:** a relay-only config is legal; a profile-less local config is not.

---

## Reference Docs

- `src/config/resolve.rs` — `Config::parse`, validation rules, `boot_only_diff`
- `src/config/file.rs` — raw serde shapes, defaults
- `src/config/named.rs` — name validation
- `src/config/model_registry.rs` — provider/model parsing, alias rules
- `src/config/remote.rs` — remote profile parsing
- `src/config/migrate.rs` — 0.23 → 0.24 migration
- `src/ui/web/settings.rs` — settings API, `edition`, `cloud_only`
- `tests/config_v2_*.rs` — parse, runtime, migrate, boot, file tests

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — schema, defaults table, validation rules, migration, live reload, boot-only nuance, settings API.

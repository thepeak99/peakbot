# Operations — Install, Service, Paths, Troubleshooting

**last_updated:** 2026-12-01
**confidence:** verified (mechanisms); inferred (operational heuristics marked inline)
**source_of_truth:** `src/install/`, `src/paths.rs`, `src/main.rs`, `src/ui/web/tls.rs`, `desktop/core/src/paths.rs`

---

## Summary

PeakBot installs as a per-user binary, optionally registers a login service, and runs the web UI on a loopback bind by default. This file covers `peakbot install`, `peakbot service install|uninstall|status`, the paths an operator needs during diagnosis, logging defaults, upgrades/backups, and a source-grounded troubleshooting matrix. The full paths seam and logging defaults are owned by `architecture.md`; this file points there rather than duplicating the tables.

---

## Install and service

### `peakbot install`

- Copies the running binary to a stable per-user location: Linux/macOS `~/.local/bin/peakbot`; Windows `%LOCALAPPDATA%\Programs\peakbot\peakbot.exe`.
- Creates the parent directory, writes through a same-directory temp file, sets mode `0755` on Unix, `sync_all`, then renames. On Windows the existing target is renamed to `.old` before the new file lands; a surviving `.old` is reported in the notes.
- Prints `Action: already_current|installed|replaced`, then a PATH verdict: `on PATH`, `shadowed by <path>`, or `not on PATH` with the platform's exact hint. Re-running with the same binary writes nothing.
- Runs before `Config::load()`; it needs no configuration and works on a fresh machine. A running PeakBot keeps the old binary until it restarts.

### `peakbot service install | uninstall | status`

- `ServicePlan` rejects a non-loopback bind unless a non-empty token is supplied. The service argv is `<exe> [--bind <addr>] [--tls [--tls-name <name>]…]`; the token is never written into the unit/plist/task. `service install --token <secret>` writes it to `general.web.token` in `config.yaml` (comments are not preserved).
- **Linux:** `systemd --user` unit at `~/.config/systemd/user/peakbot.service`; `Type=simple`, `Environment=PEAKBOT_NO_OPEN=1`, `Restart=on-failure`, `RestartSec=5`, `WantedBy=default.target`; runs `daemon-reload` then `enable --now`. Linger is reported, never enabled for you: `loginctl enable-linger $USER`.
- **macOS:** LaunchAgent at `~/Library/LaunchAgents/com.peakbot.agent.plist`; modern `launchctl bootstrap`/`bootout`. LaunchAgents stop at logout; there is no per-user linger.
- **Windows:** Task Scheduler logon task named `PeakBot` (root folder), created from UTF-16LE XML with a BOM. PeakBot is a console-subsystem binary, so a console window stays open; `service status` may report `unknown` because the only readable state is localised.
- `service status` prints `Manager`, `Name`, `Artifact`, `Installed`, `Exec`, `State`, `TLS`, `Survives logout`, `Commands`, and `Notes`. `TLS` is parsed from the installed artifact's argv, so it is correct while the service is stopped.
- The desktop app's service integration is detection + removal only for the old background-service migration; the desktop never installs a service.

---

## Paths an operator needs

| Item | Default (no embedder roots) |
|---|---|
| Config dir | platform `ProjectDirs(com, peakbot, peakbot).config_dir()` |
| Config file | `<config dir>/config.yaml` (+ single-slot `config.yaml.bak`, `config.yaml.pre-0.24` once) |
| Data dir (Settings) | `<data_dir>/peakbot` |
| Data-local dir | `dirs::data_local_dir()` |
| Cache dir | `dirs::cache_dir()` |
| Uploads | `<data_local>/peakbot/uploads` |
| Conversations | `<data_local>/peakbot/conversations` |
| Global skills | `~/.agents/skills` |
| TLS CA/cache | `<cache>/peakbot/tls` |
| MCP auth tokens | `<cache>/peakbot/mcp-auth` |
| Install target | `~/.local/bin/peakbot` (Windows `%LOCALAPPDATA%\Programs\peakbot\peakbot.exe`) |
| Desktop sidecar pid | app data dir `sidecar.pid` |
| Desktop session log | app log dir `peakbot-session.log` |
| Desktop CA PEM | `<cache>/peakbot/tls/ca-cert.pem` |

An embedder (the phone `LocalCore`) sets `Roots {config,data,cache}` at boot; every path above is then relative to those roots and `home_dir()` is `None` (Android has no HOME). The full roots seam and per-platform variation are in `architecture.md`.

---

## Logging

- `RUST_LOG` is used verbatim when set. Unset: web/stdio use `error,peakbot=warn`; the TUI uses errors only because its logs share the stdout ratatui draws on. `log_internal_errors(false)` means a failed log write is dropped, never a panic.
- For a long-running service, set `RUST_LOG=peakbot=info` (systemd: `systemctl --user edit peakbot` → `[Service]` → `Environment=RUST_LOG=peakbot=info`).
- Desktop: the sidecar's log is the desktop session log; `SessionExited` includes the exit code and the last 20 lines. Use that tail before asking for application logs.
- Logging defaults are owned by `architecture.md`; this section records the operational recommendation.

---

## Upgrades and backups

- Config saves take a single-slot `.bak` of the previous bytes, write `config.yaml.tmp` with mode `0600` on Unix, sync, then rename. The first write has no backup. The previous 0.23 layout is preserved create-only as `config.yaml.pre-0.24`.
- Editing `config.yaml` or skills applies on the next session verb (`/new`, `/model`, `/cd`, `/load`); boot-only keys warn `⚠ <key> change ignored — restart to apply.`
- Desktop upgrades use the in-app updater (`latest.json`, minisign); the AppImage/setup replacements take effect on restart. Mobile upgrades are app installs from the store or a supplied APK/AAB; `versionCode` is idempotent on Play.
- A service upgrade: `peakbot install` replaces the binary, then restart the service (`systemctl --user restart peakbot`, log out/in on macOS, or restart the `PeakBot` task on Windows). A running process keeps the old image until then.

---

## Troubleshooting matrix

| Symptom | Check / action |
|---|---|
| Boot asks for setup | In the web UI (desktop/mobile/browser), a missing global config is cloud-first; an invalid config or failed write shows setup. TUI/stdio do not take the cloud-first path. Fix `config.yaml`, restart. |
| Legacy-layout hard error | Migration is boot-only and failed; the message names the file. Fix the YAML or restore `config.yaml.bak`; reload never migrates. |
| A config edit “did nothing” | Run a session verb to reload; if the key is boot-only, restart. Check the warning text. |
| `/model <alias>` fails | Alias unknown or no longer resolves; `/model` lists aliases. An agent's `model:` is only its starting model. |
| A tool is missing | Profile `tools:` filter, per-shell name (`bash_bg` vs `powershell_bg`), Local edition, or the condition that registers it (`web_search` needs search config; vector tools need `vector_db`; `view_image` needs Anthropic). |
| A tool result says “purpose” | PurposeGate added a soft reminder; the call ran. The field is required by schema but never blocks. |
| A tool result starts `⏱ TIMEOUT` or `💥 PANIC` | The tool hit its time budget or panicked; the turn continues. Inspect the tool and retry with a narrower task. |
| A turn seems wedged | Completions are non-streaming; `general.http.read_timeout_secs` is a ceiling on one generation. Stop cancels the token; the wrapper read may take a moment to unwind. |
| Stop did not kill everything | Stop is two-press: graceful then immediate; background processes are spared by design. Use `/bg` and stop them explicitly. |
| Cost stays `$0` | Cost tracking is effective only on OpenRouter; other providers do not report prices. |
| Compaction never runs | Check `general.context.enabled`, the 0.8 threshold, and that usage is on the main agent lane. `/compact` forces it. |
| Web socket reconnects or a second tab re-attaches | Sticky sessions bind to `?convo=`; the session survives socket loss. The reaper only reaps fully idle sessions after `session_ttl_secs`. |
| Remote profile errors | `E-VERSION` (protocol mismatch), `E-CHAIN` (chained remote), `E-AUTH`, `E-TLS-PIN`. A down remote gives a bounded error; a local agent never answers it. |
| Upload returns 413/415 | 413 = file/count limit; 415 = wrong `Content-Type` (must be `application/octet-stream`). Limits are `general.uploads.*`, boot-only. |
| `[img:data:…]` fails | Inline `data:` images are rejected by grammar; attach the file or use an `http(s)` URL. |
| Vector search errors or writes fail | A stale store refuses reads; a populated v1 store is read-only and writes return `MigrationRequired` (no in-place migration at this commit). Check the embeddings fingerprint. |
| Skills are not loaded | Bad/malformed skills are skipped; Local discovers none. Check global vs cwd `.agents/skills`, then run a session verb. |
| MCP tools are missing | Servers are boot-only; check `mcps:` and the profile `mcps:` filter. OAuth needs a browser (or an SSH-forwarded callback) and a cached token. |
| Settings changes are refused (403) | A `--profile` pin disables the settings API, or the profile's `ui.tabs` hides `settings`. |
| A non-loopback bind refuses to start | Binding beyond loopback requires a token (`--token`, `PEAKBOT_WEB_TOKEN`, or `general.web.token`). |
| A phone cannot trust the certificate | Install `https://<host>:<port>/peakbot-ca.crt`; iOS also needs Certificate Trust Settings. Pairing links carry the CA pin. |
| Desktop never becomes Ready | The HTTPS probe is a bare TCP connect (OI-02); a wrong certificate or 401/403 may not be detected. Read the 20-line session log tail. |
| AppImage shared-library shadowing | Tracked issue #502 (open); do not treat a user-side `LD_LIBRARY_PATH` workaround as a product contract. See `project/issues.md`. |

---

## Known Behaviour / Constraints

- `install` and `service` run before config load; `peakbot --tui install` is a clap error by design.
- The service artifact never contains a token; token precedence is `--token` > `PEAKBOT_WEB_TOKEN` > `general.web.token`.
- A systemd user bus is required on Linux; without it the service verb explains the unsupported host. The desktop never installs a service.
- Windows service status is `unknown` rather than a guess; the console window is expected.
- Path relocation is an embedder capability (`src/paths.rs`); a user cannot move the standard roots without that seam.
- The troubleshooting matrix mixes code-backed mechanisms with operational heuristics; entries marked “may” or “user-side” are not contracts.

---

## Open Questions

- ❓ **OI-01 — Production relay topology and deployment** — nothing tracked proves what runs at the production relay origin or at which commit → `project/open-issues.md#oi-01`

---

## Reference Docs

- `src/install/mod.rs` — install target, copy engine, `PathState`, `ServicePlan`, report formatting
- `src/install/linux.rs`, `src/install/macos.rs`, `src/install/windows.rs` — per-OS service artifacts
- `src/main.rs` — subcommand dispatch, install output, logging filter
- `src/paths.rs` — roots seam and per-item default paths
- `src/config/mod.rs` — atomic config save, `.bak`, migration notes
- `src/ui/web/tls.rs` — CA location and leaf issuance
- `desktop/core/src/paths.rs`, `desktop/core/src/consts.rs`, `desktop/core/src/ready.rs` — desktop pid/log paths, 30 s readiness, 20-line tail
- `tests/install_render_tests.rs`, `tests/system_service_tests.rs`, `tests/paths_roots.rs` — install/service/path proofs
- `README.md` §Install & Service — user-facing wording (verify against code)
- `project/issues.md` — issue #502 and other tracker state

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — install/service contracts, path table, logging recommendation, upgrades/backups, troubleshooting matrix, OI-01.

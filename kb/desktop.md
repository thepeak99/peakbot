# Desktop — Tauri Shell and Sidecar

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `desktop/DESIGN.md` (§11–§16 current), `desktop/README.md`, `desktop/core/src/`, `desktop/src-tauri/`

---

## Summary

The desktop app is a Tauri 2 shell that supervises a bundled PeakBot server (the sidecar) and loads the ordinary web UI from it in a system webview. It adds native packaging, OS certificate trust, a tray, an auto-updater, OS notifications, and a four-command IPC bridge — nothing else. `desktop/` is a separate Cargo workspace (`core` with no Tauri dependency, `src-tauri` with the thin glue). This file owns the sidecar lifecycle, IPC allowlist, packaging, updater, notifications, and tray/quit. Design details live in `desktop/DESIGN.md`; TLS internals in `security.md`; release artifacts in the release pipeline domain.

---

## Workspace layout

| Path | Contents |
|---|---|
| `desktop/core/src/` | `controller`, `session`, `ready`, `sys`, `paths`, `consts`, `env`, `ca_trust`, `update`, `notify`, `fontconfig`, `service`, `version`, `testing` |
| `desktop/src-tauri/src/` | `main`, `tray`, `menu`, `window`, `bridge`, `commands`, `notifier`, `updater`, `tls_trust`, `sidecar_payload` |
| `desktop/ui/` | Bundled status/theme pages (`frontendDist`, no build step) |
| `desktop/macos/` | `Info.plist.in`, `assemble-app.sh` |
| `desktop/scripts/` | build/smoke/version/updater/tarball scripts |

`desktop/DESIGN.md` is "LOCKED"; §2 is a **historical snapshot** of the module list, and the amendments (§11–§16) describe the current state. `desktop/README.md` is the user doc.

---

## Sidecar

- **Args:** `session_args()` is **empty** (`desktop/core/src/session.rs:8`) — the child reads `general.web` (bind/TLS/token) from `config.yaml` itself. No `--bind`/`--tls`/`--token`.
- **Env:** `session_env()` removes inherited `PEAKBOT_WEB_TOKEN` and normalizes `PEAKBOT_NO_OPEN=1` exactly once; a pre-existing value is replaced.
- **Path:** `current_exe().parent()/peakbot[.exe]` (`desktop/core/src/paths.rs:21`).
- **Pid file:** `<data>/sidecar.pid` = `pid=<u32>\nexe=<path>\n`; `is_our_sidecar` matches the recorded exe in the live cmdline, so a hand-started `peakbot` or the service binary is not mistaken for it.
- **Startup machine:** stale-pid reaper (SIGINT → 3 s `STOP_GRACE` → SIGKILL; pidfile always removed) → `peakbot service status` probe (an old background service is offered for removal; skipped on Windows) → `<sidecar> --version` (identity; missing ⇒ `SidecarMissing`, bad ⇒ `SidecarBroken`) → spawn → `wait_ready` (`READY_TIMEOUT` 30 s, `POLL_INTERVAL` 150 ms, `PROBE_TIMEOUT` 1 s) → CA trust on macOS/Windows → `Ready`.
- **Constants** (`desktop/core/src/consts.rs`): `TICK` 500 ms, `RUN_TIMEOUT` 60 s, `LOG_TAIL_LINES` 20, `NOTIFY_CONNECT_TIMEOUT` 5 s, `NOTIFY_READ_TIMEOUT` 45 s, `NOTIFY_RETRY_MAX` 30 s.

### Readiness caveat

For an `https://` URL the probe is a bare TCP connect: `Probe::Listening` counts as `Ready` because `core`'s `ureq` has no TLS (`desktop/core/src/sys.rs:238`, `desktop/core/src/ready.rs:42`). It cannot distinguish TLS from a wrong certificate, a 401, or a 403. Tracker #374 is closed but the CA-verified GET was never implemented — **OI-02**.

### Error states

- `TokenRejected` — the probe saw 401/403.
- `SessionExited { code, log_tail }` — the sidecar died; the last 20 log lines are kept for the error dialog.
- `SidecarMissing` / `SidecarBroken` / `Timeout` / `Cancelled` round out the start outcomes.

---

## IPC

Two capabilities, both listed in `tauri.conf.json`:

- **`local-pages.json`** — bundled local pages, window `main` only: `status`, `act`, `theme_get`.
- **`remote-web.json`** — `local: false`, remote URLs exactly `http(s)://127.0.0.1:7823/*` and `http(s)://localhost:7823/*`: **exactly four** commands — `theme_set`, `update_status`, `update_install`, `clipboard_image_png`. Nothing else is granted, and a fifth command does not exist.

`clipboard_image_png` is the Linux paste fallback (WebKit Bug 218519, WebKitGTK ≤ 2.50): synchronous on the GTK main thread, capped at 50 MiB; an empty body means no image. The old native settings page and `settings_get`/`toggle_background`/`desktop-pane` were removed; Settings is web-only.

---

## Packaging

`desktop/src-tauri/tauri.conf.json`:

- `productName: PeakBot Desktop`, `mainBinaryName: peakbot-desktop`, `identifier: com.peakbot.desktop`, `frontendDist: ../ui`, `withGlobalTauri: true`.
- CSP: `default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:`.
- `bundle.targets: ["appimage"]`, `externalBin: ["binaries/peakbot"]`, macOS `minimumSystemVersion: 11.0`, Windows `webviewInstallMode: downloadBootstrapper` + `nsis.installMode: currentUser`.
- No `version` key: the workspace version is the single source.

Platform quirks:

- **Windows** ships a single portable exe: the sidecar is embedded as a zstd frame (`build.rs` packs it; `sidecar_payload.rs` uses `ID = "<pkg-version>-<sha12>"` and `write_to` via `ruzstd`). A `peakbot.exe` next to the desktop exe is intentionally ignored.
- **macOS** `.app` is hand-assembled on Linux by `desktop/macos/assemble-app.sh` (the Tauri CLI cannot bundle `.app` on Linux), ad-hoc signed, then zipped.
- **Font isolation (AppImage):** `main()` writes a pid-scoped `peakbot-desktop-fonts-<pid>.conf` into `$XDG_RUNTIME_DIR` (else temp) pointing at the bundled CBDT emoji font and rejecting every COLRv0/COLRv1/SVG font; a user's `FONTCONFIG_FILE` always wins.
- `sanitize_env` strips AppImage plumbing (`APPDIR`, `APPIMAGE`, `ARGV0`, `OWD`, `$APPDIR` path entries, a `peakbot-desktop-fonts-*` `FONTCONFIG_FILE`) from every sidecar invocation.
- Linux sets `WEBKIT_DISABLE_DMABUF_RENDERER=1` as the first statement of `main()`.

---

## OS certificate trust

`desktop/core/src/ca_trust.rs` parses the **first** PEM cert and SHA-1s the DER to a 40-hex thumbprint:

- **Linux:** no-op — the webview trusts the CA itself.
- **macOS:** `security verify-cert` / `add-trusted-cert`.
- **Windows:** `certutil -user -store Root <thumbprint>` / `certutil -user -addstore Root <ca>`.

The OS prompt runs **only after a failed check**. The server leaf is minted `now-1d .. now+365d` for Apple HT210176.

---

## Updater

`tauri-plugin-updater 2.14.1` (`rustls-tls`, `system-proxy`), endpoint `https://shifu.patchnotes.com/peakbot/latest.json`, minisign public key embedded, `windows.installMode: passive`.

- Supported bundles: Linux AppImage, Windows NSIS `setup.exe`, macOS `.app`. **Portable exe and dev builds are excluded** (they cannot be replaced in place).
- State machine: `Idle → Checking → Available → Downloading → Installing`, with `Failed(version)` retryable and `Gone` the only success shape. `due()` is 24 hours; a **backwards clock counts as due**.
- Single-flight; all blocking work runs on one dedicated updater thread; `restart()` is **never** called on the main thread (single-instance lock).
- `on_before_exit` replaces the plugin hook, so it calls `shutdown()` + `cleanup_before_exit()` itself.
- UI: web banner (`web/src/components/UpdateBanner.tsx`, polls `update_status` every 30 s) + a tray/macOS menu item (check-only).
- 0.26.2 was the **bridge** release: older builds looked only at the GitHub mirror; 0.26.2's `latest.json` points downloads at shifu.

---

## Notifications and tray

- `desktop/src-tauri/src/notifier.rs` follows the controller phase: `Ready(target)` starts the SSE listener, anything else aborts it. Client is `no_proxy`, 5 s connect, 45 s read (three 15 s keepalives), pins PeakBot's CA; reconnect backs off 1→30 s.
- An OS notification is shown only when the window is **not visible and not focused** (read at event time).
- A click is an `eval` of `window.peakbotOpenConvo?.("<uuid>")`, never a navigation, so drafts survive. The id is parsed as a `Uuid` from parse to eval; injection is unrepresentable.
- **No `notification:*` capability** (Rust-only) and no fifth IPC command.
- Closing the window keeps PeakBot running in the tray; **Quit** stops it. `RunEvent::Exit` sets `quitting`, sends `Shutdown(ack)`, waits at most 6 s (`SHUTDOWN_ACK_TIMEOUT`), then exits. SIGINT/SIGTERM use a C handler + self-pipe.

---

## Known Behaviour / Constraints

- The sidecar is the version source (`--version`); a missing/broken sidecar is a start error, not a silent fallback.
- The app never installs as a background service; a pre-existing service is offered for removal.
- Real-hardware results for AppImage runtime, the Windows installer, and macOS notarization are not recorded in the repo — **OI-03**.
- Relayed remote/cloud conversations do not reach the local notifier — **OI-04**.
- The desktop readiness probe is TLS-free by design — **OI-02**.

---

## Open Questions

- ❓ **OI-02 — Desktop HTTPS readiness probe is still bare TCP** — listening counts as Ready; 401/403 undetected → `project/open-issues.md#oi-02`
- ❓ **OI-03 — Real-hardware desktop and mobile verification** — DESIGN §9.3–§9.5 procedures have no recorded results → `project/open-issues.md#oi-03`
- ❓ **OI-04 — Relayed remote/cloud turn-end events do not reach the local desktop notifier** → `project/open-issues.md#oi-04`

---

## Reference Docs

- `desktop/DESIGN.md` — locked design; §2 historical, §11–§16 current amendments
- `desktop/README.md` — user doc (tray/quit, updates)
- `desktop/core/src/session.rs:8` — `session_args` (empty), `session_env`, pid record, `is_our_sidecar`
- `desktop/core/src/consts.rs` — startup/readiness/notify constants
- `desktop/core/src/ready.rs:42` — `Probe::Listening` ⇒ Ready for https
- `desktop/core/src/sys.rs:238` — bare-TCP probe rationale
- `desktop/core/src/ca_trust.rs` — SHA-1 thumbprint, macOS/Windows/Linux trust
- `desktop/core/src/update.rs` — state machine, `due()`, single-flight
- `desktop/src-tauri/tauri.conf.json` — packaging, CSP, updater endpoint, externalBin
- `desktop/src-tauri/capabilities/local-pages.json`, `desktop/src-tauri/capabilities/remote-web.json` — IPC allowlist
- `desktop/src-tauri/src/commands.rs` — `theme_set`/`theme_get`/`update_status`/`update_install`/`clipboard_image_png`
- `desktop/src-tauri/src/notifier.rs` — SSE listener, UUID eval, visibility gate
- `desktop/src-tauri/src/main.rs` — tray, shutdown ack, signal self-pipe
- `desktop/macos/assemble-app.sh` — hand-assembled `.app`
- `desktop/scripts/` — build/smoke/updater/tarball contracts
- `Makefile`, `Dockerfile.desktop-linux`, `Dockerfile.desktop-macos`, `Dockerfile.desktop-windows`, `Dockerfile.desktop-updater` — desktop build targets

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — workspace, sidecar lifecycle, readiness caveat, IPC, packaging, OS trust, updater, notifications, tray/quit.

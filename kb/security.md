# Security — Trust Boundaries and Secrets

**last_updated:** 2026-12-01
**confidence:** verified
**source_of_truth:** `src/ui/web/mod.rs`, `src/ui/web/tls.rs`, `src/ui/web/cloud_api.rs`, `src/ui/web/remote/`, `src/tools/workspace.rs`, `src/attachments.rs`, `src/cloud/keyring.rs`, `mobile/src-tauri/src/keystore.rs`, `crates/relay/src/`

---

## Summary

PeakBot's security model is a single-operator shared secret over an optional TLS channel, plus per-feature boundaries: a confined filesystem in the Local edition, token-gated uploads, cookie-only remote credentials, OS-backed cloud seeds, an opaque relay, and a four-command desktop IPC allowlist. This file is the invariant list an agent must not break when touching auth, TLS, files, uploads, IPC, or secrets. Route tables live in `frontends.md`; the relay protocol in `cloud-relay.md`; remote/cloud specifics in `remote.md`/`cloud.md`.

---

## Web auth

- **One shared secret, one operator.** The token guards every route (and the `/ws` upgrade) except the public CA download. There is no user system.
- **Precedence:** `--token` > `PEAKBOT_WEB_TOKEN` > `general.web.token`; empty/whitespace candidates are skipped and the winner is trimmed (`resolve_token`). The token is percent-encoded on emit and leniently decoded on compare; comparison is constant-time.
- **Presentation:** the token may arrive as `?token=…`; the middleware then sets `peakbot_token=<encoded>; Path=/; HttpOnly; SameSite=Strict` (no `Secure` — the default server is plain HTTP). Later requests authenticate by cookie. `HttpOnly` keeps JS away; `SameSite=Strict` blocks cross-site carriage.
- **Non-loopback requires a token.** `main` refuses to bind a non-loopback address without one (`src/main.rs:796`); `ServicePlan::new` enforces the same at plan time (`src/install/mod.rs:184`). `0.0.0.0` is non-loopback.
- **`--profile` pin** disables the settings API (and `/profile`), removing a remote administration surface.

---

## TLS and CA

- `--tls` or `general.web.tls: true` uses a self-signed, long-lived **CA** and a fresh **leaf** every boot.
- CA material lives in `<cache_dir>/peakbot/tls/`: `ca-cert.pem` public, `ca-key.pem` written `0600`. The issuer is rebuilt from the persisted key so the certificate the phone trusts stays stable. Deleting the directory is the only rotation; there is no silent regeneration.
- The leaf is minted each boot for SANs: `localhost`, `127.0.0.1`, `::1`, `<hostname>.local`, the primary LAN IP, a concrete bind IP, and any `--tls-name` extras. Validity is `now-1d .. now+365d` (Apple HT210176).
- `GET /peakbot-ca.crt` serves the **public** CA tokenless — it is not a secret, and a phone needs it before it can trust anything. It is merged after the token layer; every other route is gated.
- The startup banner prints `🔑 CA fingerprint: sha256:…`; pairing links embed it (`remote.md`). TLS complements the token, never replaces it.

---

## Remote profiles

- `RemoteToken` is Debug/Display-redacted; only the remote client reads the raw value to build the `peakbot_token` cookie. The remote token never appears in a URL.
- **The local web token never leaves the local server**; every request to a remote is built from the `RemoteProfile`.
- **CA pinning has no fallback:** the remote CA is fetched once, fingerprint-checked against `ca`, and only that CA becomes a root. A mismatch is a hard `E-TLS-PIN` naming both fingerprints. `ca: system` is an explicit opt-in.
- The `/r/` proxy forwards only an allowlisted header set (never `Set-Cookie`/CSP/ACAO) and rebuilds the upload query from parsed parts, dropping any browser-supplied token.

---

## Cloud and relay secrets

- `SeedStore` (`src/cloud/keyring.rs`): OS keyring first, `0600` JSON file fallback, `MemSeedStore` in tests; probed once at boot. The file store refuses a mode looser than `0600` and names `chmod 600`.
- `Seed`/`SessionToken` are `!Clone` and Debug-redacted; secret bytes never reach a log or an error string. Logout wipes the seed, token, pin, and chain cache.
- The phone uses the Android Keystore / iOS Keychain (`mobile/src-tauri/src/keystore.rs`): service `sh.shifu.mobile`, accounts `cloud-seed`/`cloud-token`, seed base64 → 64 bytes; **only "not found" is `None`** — undecodable/wrong-length data is an error, because "no seed" would mint a fresh genesis and orphan the account.
- The relay stores session tokens as a **32-byte hash only**. Chain entries are opaque bytes; letters are sealed blobs ≤8192 B. `crates/relay/tests/privacy.rs` proves a `PBMARK` sent through a Pipe never appears in any SQLite file; tungstenite logging is forced off because it logs whole frames at TRACE.

---

## Local edition confinement

The Local build (phone core) has no shell, no MCP, no vector store, no skills, and exactly 11 tools. Every path resolves through `Workspace::Confined` (`src/tools/workspace.rs`):

- **Read boundary:** `<uploads_root>/<convo>/` (the conversation's upload folder).
- **Write boundary:** only `<convo>/work/`, and relative paths land there.
- Every call canonicalizes the boundary and the target; a target that escapes the boundary (including `..`) is refused, and a boundary that does not exist refuses. File tools never delete.

The host build is `Workspace::Open` — tools operate on the real filesystem. PR #354 (file sandbox) is open and could change this; **OI-06** tracks it.

---

## Uploads and vision

- Kinds: **Image** — `png`/`jpeg`/`gif`/`webp`, ≤10 MiB, magic-bytes-checked; **File** — anything else. Limits default 50 MB/file, 10/message (boot-only).
- Names are sanitized to a basename; writes stage then atomically rename; size and magic are sniffed **before** publishing, so a failure leaves nothing. Too many attachments is rejected before copying.
- Serving is token-gated: `POST /api/uploads`, `GET /api/uploads/{convo}/{id}` (413/415 on limit/type).
- `[img:data:…]` is rejected; only file paths and http(s) URLs are accepted. Image rendering is limited to `png`/`jpg`/`jpeg`/`gif`/`webp` ≤10 MiB.

---

## Desktop IPC

The Tauri desktop grants the smallest possible surface (`desktop/src-tauri/capabilities/`):

- `local-pages.json` — the bundled status page, window `main` only: `status`, `act`, `theme_get`.
- `remote-web.json` — `local: false`, exactly four URLs `http(s)://127.0.0.1:7823/*` and `http(s)://localhost:7823/*`: exactly four commands — `theme_set`, `update_status`, `update_install`, `clipboard_image_png`. There is no fifth command.
- `clipboard_image_png` is Linux-only, synchronous on the GTK main thread, capped at 50 MiB; an empty body means no image.
- Notifications have **no** `notification:*` capability: the notifier is Rust-only. A click is an `eval` of `window.peakbotOpenConvo?.("<uuid>")`, with the id parsed as a `Uuid` from parse to eval, so injection is unrepresentable.

---

## OIDC and service exposure

- The relay's OIDC flow fetches discovery/JWKS fresh per login, does not follow redirects, uses a 10 s per-request timeout, and requires the configured issuer URL to equal the ID token `iss` byte-for-byte (`cloud-relay.md`).
- Relay limits (14-day idle sessions, 30 posts/min, 32 sockets/account, 4096 global) bound abuse.
- The production relay is plain HTTP behind a TLS reverse proxy; the app pins the public CA (`cloud-relay.md`, OI-01).

---

## KB secret policy

Never record token values, webhook URLs, chat IDs, private keys, CA private keys, real CA pins, API keys, or signing passwords. Use `…`, `sha256:<64 hex>`, or `?token=…`. This file and every KB file are scanned for secret-shaped strings before commit (see the KB validation runbook).

---

## Known Behaviour / Constraints

- No `Secure` cookie attribute: the default server is plain HTTP; TLS is opt-in.
- A non-loopback bind without a token is refused at boot and at service-plan time — the footgun is unrepresentable.
- The CA private key is `0600`; rotate by deleting the TLS directory (never by regenerating silently).
- `ca: system` is the only public-trust opt-in for a remote/relay; there is no opportunistic fallback.
- The desktop readiness probe for `https://` is a bare TCP connect: it cannot distinguish TLS from a wrong cert, 401, or 403 — **OI-02**.
- The host edition has no filesystem sandbox; only Local confines (`Workspace::Confined`) — **OI-06** tracks PR #354.
- Relay tokens are hash-only; Pipe plaintext never touches SQLite; the log filter suppresses frame-level tracing.

---

## Open Questions

- ❓ **OI-02 — Desktop HTTPS readiness probe is still bare TCP** — a listening socket counts as Ready for `https://`; 401/403 are not detected → `project/open-issues.md#oi-02`
- ❓ **OI-06 — Open PR #354 file sandbox could change "no sandbox" claims** — the host edition has no profile-aware file policy at this commit → `project/open-issues.md#oi-06`

---

## Reference Docs

- `src/ui/web/mod.rs:670` — `require_token`; query→cookie, `HttpOnly; SameSite=Strict`
- `src/config/mod.rs:1127` — `resolve_token` precedence, empty/whitespace skip, trim
- `src/main.rs:796` — non-loopback bind requires a token
- `src/install/mod.rs:184` — `ServicePlan::new` loopback/token invariant
- `src/ui/web/tls.rs` — CA/leaf lifecycle, `local_sans`, `leaf_validity`, `0600` key
- `src/ui/web/remote/proxy.rs:172` — response header allowlist
- `src/config/remote.rs` — `RemoteToken` redaction, `parse_endpoint`, CA pinning
- `src/cloud/keyring.rs` — `SeedStore`, keyring/file fallback, `0600` refusal
- `mobile/src-tauri/src/keystore.rs` — Android Keystore / iOS Keychain
- `mobile/src-tauri/src/ios.rs` — `NSURLIsExcludedFromBackupKey`
- `crates/relay/src/store.rs:130` — 32-byte token hash, opaque chain, sealed letters
- `crates/relay/tests/privacy.rs` — no-Pipe-plaintext contract
- `crates/relay/src/oidc.rs` — no-redirect, issuer-exact OIDC
- `src/tools/workspace.rs` — `Workspace::Open` vs `Confined`, canonicalization
- `src/attachments.rs` — sanitize, staging, size/magic sniff, 10 MiB image cap
- `src/vision.rs` — `MAX_IMAGE_BYTES`, image formats
- `desktop/src-tauri/capabilities/remote-web.json`, `local-pages.json` — IPC allowlist
- `desktop/src-tauri/src/notifier.rs` — UUID parse-to-eval, no notification capability

---

## Changelog

- 2026-12-01: Initial creation, verified at `019720f5aee8f8d26b64640b2241714d5d4f4d00` — auth, TLS/CA, remote credentials, cloud/relay secrets, Local confinement, uploads, desktop IPC, OIDC, KB secret policy.

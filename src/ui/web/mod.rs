//! `peakbot --web` — the Web `Ui` implementation.
//!
//! Serves the embedded `web/dist/` SPA via axum (with an SPA fallback:
//! unknown routes → `index.html`) and a `GET /ws` WebSocket endpoint that
//! drives a **fresh, independent agent session per connection** (Option C,
//! `webui.md` §10). A browser tab = its own transcript, todo, stats, and
//! context; closing the tab tears its session down.
//!
//! `WebUi::run` blocks on the axum server's graceful-shutdown future
//! (Ctrl+C). Each WebSocket connection builds a session via
//! [`crate::create_session`] from the shared [`crate::SessionDeps`].
//!
//! ## Concurrency per socket
//!
//! Each connection has four concurrent jobs, with strict ownership to keep
//! frames whole and the memory bound a property of the type:
//!
//! | part                | owns                                                                                              |
//! |---------------------|---------------------------------------------------------------------------------------------------|
//! | writer task         | the WS sink (`writer_loop`) — the *only* thing that writes frames                                  |
//! | reader task         | the WS stream — parses inbound frames into `UiAction`s / off-band replies                          |
//! | state forwarder     | subscribes to `StateManager`, pushes snapshots into the coalescing slot (`forward_state`)         |
//! | shared channel      | bounded FIFO of 32 for ordered control frames + 1-deep coalescing `watch` slot for `state` (`src/ui/outbound.rs`) |
//!
//! The writer has a 120 s `WRITE_TIMEOUT` (tear-down, never retry — a
//! timed-out `send` may have written a partial frame into the TLS stream)
//! and a 30 s keepalive `PING_INTERVAL` so the timeout can observe a dead
//! idle peer. The forwarder's `select!` arms on writer completion too —
//! that's the bit the inline version was missing, and is what keeps a
//! torn-down socket from pinning `attached > 0` against the idle-TTL reaper.
//!
//! The forwarder also emits an app-level `heartbeat` text frame every 20 s
//! (`HEARTBEAT_INTERVAL`) so the SPA can tell a dead upstream from a quiet
//! one; a relayed socket gets the remote's beat forwarded, never its own.
//!
//! On close the session **detaches** — it survives for other sockets and
//! for reconnect, and only expires via the reaper or a kill.
//!
//! ## Static handler — why hand-rolled
//!
//! `axum-embed` 0.1.0 is axum-0.7-only and unmaintained. We use the
//! first-party `axum` feature of `rust-embed` 8.x plus a small
//! hand-rolled `IntoResponse` for `EmbeddedFile` to get the right
//! `Content-Type` (mime_guess) and SPA fallback. ETag/304 + compression
//! are intentionally omitted: the single-operator remote case (Phase 4)
//! loads the bundle once over a fast link, so the hand-rolled negotiation
//! they'd require isn't worth the complexity.
//!
//! ## Remote access (Phase 4)
//!
//! `--bind` may listen beyond loopback; then a shared secret (`--token` /
//! `PEAKBOT_WEB_TOKEN`) is mandatory (enforced in `main`). When a token is
//! set, [`require_token`] gates *every* route: the browser presents it once
//! as `?token=…`, the middleware sets a `peakbot_token` cookie, and all
//! later asset / `/commands` / `/ws` requests authenticate via that cookie —
//! so the frontend needs no token-threading code.

use crate::session::SessionDeps;
use crate::ui::AppState;
use crate::ui::Ui;
use crate::ui::app_state::MessageRole;
use crate::ui::delta::{AttachCursor, RejectReason, slice_from_messages, validate_cursor};
use crate::ui::outbound::{OutboundRx, OutboundTx, outbound_channel};
use crate::ui::ui_trait::builtin_commands;
#[cfg(feature = "host")]
use crate::ui::wire::build_dir_listing;
use crate::ui::wire::{InboundMessage, ModelInfo, OutboundMessage, build_recent_dirs};
use crate::{StateManager, UiAction};
use anyhow::Result;
use axum::{
    Router,
    body::Body,
    extract::State,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    http::{Request, StatusCode, header},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use futures::{Sink, SinkExt, StreamExt};
use registry::SessionRegistry;
use rust_embed::RustEmbed;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::time::MissedTickBehavior;
use uuid::Uuid;

mod conversations;
// Cloud Mode inbound seam (p3-design §E): host-only — the phone is
// controller-only (edition table, §A). PR-A: types + signatures only.
#[cfg(feature = "host")]
mod cloud_serve;
// /api/cloud/* (p3-design §H): both editions, merged inside the token
// layer by WebUi::router (B7/B8).
pub mod cloud_api;
/// PR-C: the controller's transport types, public for the e2e harness and
/// the Local embed (the `remote` module itself stays private).
pub mod remote_types {
    pub use super::remote::{
        Client, Directory, GetTarget, RemoteError, RemoteName, Upstream, WsStream, from_cloud,
    };
}
mod images;
mod notify;
pub mod registry;
mod remote;
pub mod settings;
pub mod system;
// Remote-profile E2E: `remote:` profiles parse in every edition.
#[cfg(test)]
mod t4_tests;
// P3 PR-A: PIN tests for Principal::Token (E.5) — green now, must stay green.
#[cfg(test)]
mod t11_tests;
pub mod tls;
pub mod uploads;

/// Port the web UI listens on. Fixed for now (`--port` flag is Phase 4).
/// See `webui.md` §3 decision 1.
pub const DEFAULT_WEB_ADDR: &str = "127.0.0.1:7823";

/// Reply text when a kill is refused because a turn is running.
pub(crate) const KILL_RUNNING_MSG: &str = "Can't kill a running conversation — press Stop first.";

/// Hard constant. The writer reaper for any single frame: a stalled
/// `sink.send` past this is treated as a half-open peer (kernel/TLS write
/// buffers full, no FIN/RST) and the connection is torn down. Generous
/// because per-socket memory is already bounded by the coalescing slot
/// (`src/ui/outbound.rs`), so this is a reaper, not a memory limit — it
/// must comfortably exceed the time to push one worst-case snapshot
/// (~8 MiB, see #250) over a slow mobile link. See design §6 risk 1.
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);

/// Keepalive cadence. The writer always has *something* to write so the
/// `WRITE_TIMEOUT` and the kernel's retransmission give-up can observe a
/// dead idle peer; we do not track pongs (browsers auto-pong; the reader
/// already ignores ping/pong, `:549-550`).
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// Cadence of the app-level `heartbeat` frame the SPA's watchdog listens for;
/// its stale window (`web/src/liveness.ts`) must stay above 2× this.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);

fn windowed_from(ssh: bool, display: bool, wayland: bool, os: &str) -> bool {
    if ssh {
        return false;
    }
    matches!(os, "macos" | "windows") || display || wayland
}

/// True when this process is attached to a local graphical session.
pub fn windowed_session() -> bool {
    windowed_from(
        std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some(),
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()),
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
        std::env::consts::OS,
    )
}

/// Self-explaining page served when `web/dist/index.html` is missing from
/// the embedded bundle (i.e. the binary was built without `make web`).
/// Compiled in so the runtime never serves a blank page; CI/release
/// builds run the Node stage first, so this never ships.
const STUB_INDEX_HTML: &str = include_str!("../../../build/stub_index.html");

/// Embedded web UI bundle. `release` builds inline the bytes; `cargo run`
/// (debug) reads from disk so UI tweaks don't need a Rust rebuild.
#[derive(RustEmbed)]
#[folder = "web/dist/"]
struct Assets;

/// Shared state handed to every WebSocket connection: the session registry
/// (sticky sessions keyed by conversation id) plus the one-shot model-picker
/// snapshot. `deps` lives inside the registry.
#[derive(Clone)]
struct WsState {
    /// `None` in needs_setup mode (spec §6.9): the `/ws` route is the 503
    /// setup guard, so `handle_socket` (and with it the registry) is only
    /// reachable when this is `Some`.
    registry: Option<SessionRegistry>,
    models: Arc<Vec<ModelInfo>>,
    active_alias: Arc<str>,
    /// Idle-session TTL for the reaper (from `config.web`).
    session_ttl: Duration,
    /// The upload store, cloned from `SessionDeps` at boot. Serves the
    /// `/api/uploads` routes merged into the main router.
    uploads: crate::attachments::UploadStore,
    /// Per-core `profile@device` + remote-profile resolution (PR-C, §F.5):
    /// one per `WebUi`, so two cores in one process (the e2e) each resolve
    /// against their own cloud handle.
    directory: std::sync::Arc<remote::Directory>,
}

/// A Cloud Mode paired device's identity. PR-A placeholder for the
/// `peakbot-cloud` crate's `DeviceId`; PR-B swaps in the crate type
/// (p3-design §E.1) without touching `Principal`'s shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // the CloudServe caller lands in PR-C
pub(crate) struct DeviceId([u8; 32]);

impl DeviceId {
    /// Fixture constructor; chain-derived ids arrive with PR-B.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

/// Who is on the other end of a served socket (p3-design §E.1). The token
/// holder is trusted like the machine owner; a cloud peer reaches us over
/// the E2E tunnel, so the SERVER decides: `relayed` is forced on (no
/// chaining, no home-remote shortcut) and `shutdown` is refused
/// server-side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Principal {
    /// Presented the `peakbot_token` (axum `/ws`).
    Token,
    /// A paired controller over the cloud tunnel.
    CloudPeer(DeviceId),
}

/// `peakbot --web` — serves the embedded SPA and a `/ws` endpoint. `run`
/// blocks on the axum server until Ctrl+C triggers graceful shutdown. When
/// `token` is set, every route is gated by [`require_token`].
pub struct WebUi {
    addr: SocketAddr,
    /// The session deps — `None` ⇔ needs_setup mode (spec §6.9): the
    /// server boots without a `Config` (missing global file, or a failed
    /// global auto-migration in a windowed web session) and serves the SPA,
    /// settings and system routes only. Fixed at boot; never filled in
    /// later (no late deps build).
    deps: Option<Arc<SessionDeps>>,
    ws_state: WsState,
    /// Shared secret guarding every route. `None` = open (loopback default).
    token: Option<Arc<str>>,
    /// Serve over HTTPS with PeakBot's built-in CA when true.
    tls: bool,
    /// Extra SAN names/IPs to add to the TLS leaf (from `--tls-name`), on top
    /// of the auto-discovered loopback, LAN IP, and `<hostname>.local`.
    extra_sans: Vec<String>,
    /// How often the reaper scans for expired sessions.
    reaper_tick: Duration,
    /// Boot-time facts for the settings surface (spec §6.9/§8.2).
    settings: settings::SettingsBoot,
    /// The process-wide Cloud Mode handle (`general.cloud`); `None` until
    /// boot wiring spawns it, so `/api/cloud/*` answers `cloud_disabled`.
    cloud: Option<crate::cloud::CloudHandle>,
}

impl WebUi {
    #[allow(clippy::too_many_arguments)] // boot constructor: each arg is a distinct boot fact
    pub fn new(
        addr: SocketAddr,
        deps: Option<Arc<SessionDeps>>,
        models: Vec<ModelInfo>,
        active_alias: String,
        token: Option<String>,
        tls: bool,
        extra_sans: Vec<String>,
        settings: settings::SettingsBoot,
    ) -> Self {
        // needs_setup mode has no config: the `general.web` reaper/TTL
        // fields fall back to their defaults (the reaper never runs then —
        // there are no sessions to reap).
        let web = deps
            .as_ref()
            .map(|d| d.config.general.web.clone())
            .unwrap_or_default();
        // `SessionRegistry::new` consumes `deps`, so clone the store out
        // first (it is `Clone`-cheap: a PathBuf + a Copy config).
        let uploads = match deps.as_ref() {
            Some(d) => d.uploads.clone(),
            None => crate::attachments::UploadStore::new(
                crate::attachments::UploadStore::default_root(),
                crate::config::UploadsConfig::default(),
            ),
        };
        // `SessionRegistry::new` takes an `Arc<SessionDeps>`, so build the
        // registry from a clone before `deps` moves into the struct.
        let registry = deps.as_ref().map(|d| SessionRegistry::new(d.clone()));
        Self {
            addr,
            deps,
            ws_state: WsState {
                registry,
                models: Arc::new(models),
                active_alias: active_alias.into(),
                session_ttl: Duration::from_secs(web.session_ttl_secs),
                uploads,
                directory: std::sync::Arc::new(remote::Directory::new()),
            },
            token: token.map(Into::into),
            tls,
            extra_sans,
            reaper_tick: Duration::from_secs(web.reaper_tick_secs),
            settings,
            cloud: None,
        }
    }

    /// Attach the Cloud Mode handle (boot wiring, B8). The core's
    /// `Directory` is rebuilt over it so `profile@device` resolves.
    pub fn with_cloud(mut self, cloud: Option<crate::cloud::CloudHandle>) -> Self {
        self.ws_state.directory =
            std::sync::Arc::new(remote::Directory::new().with_cloud(cloud.clone()));
        self.cloud = cloud;
        self
    }

    /// Per-core remote `Directory` (PR-C test/embed seam): the remote
    /// attach, list, kill and `/r/` proxy routes resolve through it, so
    /// two cores in ONE process keep separate cloud handles (the default
    /// is the process-global `DIRECTORY`).
    pub fn with_directory(mut self, directory: std::sync::Arc<remote::Directory>) -> Self {
        self.ws_state.directory = directory;
        self
    }

    /// The CloudServe inbound hook (p3-design §E): boot wiring passes it to
    /// `cloud::spawn`. Host only — the Local edition has no CloudServe
    /// (a phone answers every inbound with `Close{PROTOCOL}`, B8).
    #[cfg(feature = "host")]
    pub fn cloud_inbound(&self) -> Option<crate::cloud::InboundHook> {
        let state = self.ws_state.clone();
        Some(std::sync::Arc::new(move |peer, op, stream| {
            cloud_serve::CloudServe::accept(state.clone(), peer, op, stream)
        }))
    }

    /// H.3: the cloud mutations are gated by the same predicate as the
    /// settings tab — visible for the boot-bound (pinned) profile. No deps
    /// (needs_setup) means no profile filter applies.
    fn settings_tab_visible(&self) -> bool {
        let Some(deps) = &self.deps else {
            return true;
        };
        match deps.config.catalog.start_bound(deps.profile_pin.as_deref()) {
            Ok(b) => b.profile.tabs.contains(&"settings"),
            // A relay-only config binds no local profile: nothing filters it.
            Err(_) => true,
        }
    }

    /// The URL a browser should open. When a token is set it rides as a
    /// `?token=…` query so the first request establishes the auth cookie.
    fn entry_url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        match &self.token {
            Some(t) => format!("{scheme}://{}/?token={}", self.addr, encode_token(t)),
            None => format!("{scheme}://{}/", self.addr),
        }
    }

    /// Auto-open the browser only for a local, interactive session: a
    /// loopback bind with no SSH context. Remote / SSH sessions just get the
    /// printed URL (opening would target the wrong machine — same heuristic
    /// as the MCP OAuth flow). `PEAKBOT_NO_OPEN` suppresses it entirely — set
    /// by `make dev`, where Vite (:5173) owns the browser, not the backend.
    fn maybe_open_browser(&self, url: &str) {
        if std::env::var_os("PEAKBOT_NO_OPEN").is_some() {
            return;
        }
        let local = self.addr.ip().is_loopback() && windowed_session();
        if local {
            // Detached because waiting on xdg-open can stall the runtime before
            // axum starts serving the already-bound port.
            #[cfg(feature = "host")]
            let _ = open::that_detached(url);
            // The Local edition's embedder owns the WebView: no browser to open.
            #[cfg(not(feature = "host"))]
            let _ = url;
        }
    }
}

impl Ui for WebUi {
    async fn init(&mut self) -> Result<()> {
        // The axum server runs in `run`. Nothing to do here.
        Ok(())
    }

    async fn run(&mut self) -> Result<()> {
        let app = self.router();
        // Detached: the reaper lives as long as the process.
        let _ = self.spawn_reaper();
        if self.tls {
            self.serve_tls(app).await
        } else {
            self.serve_plain(app).await
        }
    }

    async fn shutdown(&mut self) -> Result<()> {
        Ok(())
    }
}

impl WebUi {
    /// The full route table — SPA, `/ws` (or its needs_setup guard), the
    /// settings/system/upload/conversation/proxy APIs — behind the token
    /// gate. No listener, TLS or banner: `run` adds those for the CLI, and
    /// an embedder serves this on its own listener (`embed::LocalCore`).
    /// State lives behind `Arc`s, so every clone serves the same sessions.
    pub fn router(&self) -> Router {
        let mut app: Router = Router::new()
            .route("/commands", get(commands_handler))
            // Registered before `.fallback` (the SPA catch-all) and before
            // the token layer below, so it is routed AND token-gated — the
            // opposite of `/peakbot-ca.crt`, which merges after the layer.
            .route("/images/{id}", get(images::image_handler))
            .with_state(self.ws_state.clone())
            .fallback(static_handler);

        // `/ws`: the real WebSocket upgrade — or, in needs_setup mode
        // (deps None, spec §6.9), the 503 setup guard in its place. The SPA
        // reads `GET /api/settings` first and never opens the socket then.
        app = app.merge(match &self.deps {
            Some(_) => Router::new()
                .route("/ws", get(ws_handler))
                .with_state(self.ws_state.clone()),
            None => Router::new().route("/ws", get(ws_setup_guard)),
        });

        // Mount the system routes (spec §8.2): the setup wizard's
        // install/service surface, moved verbatim to `/api/system/*`. The
        // router is merged BEFORE the token layer so every `/api/system/*`
        // route is gated by the same `require_token` as `/ws` and
        // `/commands`. The seams point at the real install / service
        // dispatchers; tests inject their own fakes via `SystemState`,
        // production never sees `default_for_tests()`.
        // The Local edition installs nothing, so it has no system routes.
        #[cfg(feature = "host")]
        {
            let system_state = system::SystemState {
                install: system::InstallFn(system::install_op_adapter),
                service: system::ServiceFn(system::service_op_adapter),
            };
            app = app.merge(system::router(system_state));
        }

        // The old `/api/setup*` surface is gone: tombstone 404s where the
        // SPA fallback would otherwise serve index.html.
        app = app.merge(system::setup_removed());

        // The settings surface (spec §8.2): merged BEFORE the token layer
        // like the system routes, so every `/api/settings` / `/api/config*`
        // route is gated by the same `require_token`. The router carries its
        // own `/api/*` catch-all, so unknown /api routes answer 404 JSON and
        // never reach the SPA fallback (T14 follow-up).
        let settings_state = settings::SettingsState {
            deps: self.deps.clone(),
            registry: self.ws_state.registry.clone(),
            config_dir: self.settings.config_dir.clone(),
            boot_cwd: self.settings.boot_cwd.clone(),
            migrate_error: self.settings.migrate_error.clone(),
            boot_web: settings::BootWeb {
                bind: self.addr,
                token_source: self.settings.token_source,
                tls: self.tls,
                // The `GET /api/pairing` facts (design §8.4): the effective
                // token, the --tls-name extras and the cert dir. A
                // `default_tls_dir` failure with TLS on (no usable home
                // dir) means pairing reports no fingerprint to offer, and
                // `serve_tls` still refuses to boot with the real error.
                token: self.token.as_ref().map(|t| t.to_string()),
                extra_sans: self.extra_sans.clone(),
                tls_dir: self.tls.then(|| tls::default_tls_dir().ok()).flatten(),
            },
        };
        app = app.merge(settings::router(settings_state));

        // Upload routes (file-uploads design §5.2). Merged BEFORE the
        // token layer, so both `/api/uploads` routes are gated by the same
        // `require_token` as `/ws`, `/commands` and `/images/{id}`.
        app = app.merge(uploads::router(self.ws_state.uploads.clone()));

        // Conversation list/kill for relaying servers (remote-profiles §6.2).
        // Before the token layer, so token-gated. Skipped in needs_setup mode
        // (no registry): the settings `/api/*` catch-all answers 404 there.
        if self.deps.is_some() {
            app = app.merge(conversations::router(self.ws_state.clone()));
        }

        // The turn-end feed (PR-B §6.1): token-gated; the GATE is
        // `general.notifications.enabled`, not the channel — boot always
        // builds the channel (the push forwarder consumes it
        // independently), so the merge keys off the config. Absent (→ the
        // `/api/*` 404) when notifications are off or in needs_setup mode.
        if let Some(deps) = self.deps.as_ref()
            && deps.config.general.notifications.enabled
        {
            app = app.merge(notify::router(deps.turn_ends.clone()));
        }

        // The Cloud Mode API (p3-design §H): inside the token layer, in both
        // editions. Without a handle every route answers `cloud_disabled`.
        app = app.merge(cloud_api::router(cloud_api::CloudApiState {
            handle: self.cloud.clone(),
            settings_enabled: self.settings_tab_visible(),
        }));

        // The `/r/` proxy (remote-profiles §6.2): the three allowlisted
        // routes plus a catch-all 404 for everything else under `/r/`.
        // Before the token layer, so token-gated like `/api/uploads`.
        app = app.merge(remote::proxy::router(self.ws_state.directory.clone()));

        // Gate every route behind the shared secret when one is configured.
        // Open by default (loopback); `main` guarantees a token exists before
        // a non-loopback bind ever reaches here.
        if let Some(token) = &self.token {
            app = app.layer(from_fn_with_state(token.clone(), require_token));
        }

        // The CA download is merged AFTER the token layer, so it stays
        // reachable without a token — a CA *public* cert is not a secret, and
        // the phone needs it before it can trust anything.
        if self.tls {
            app = app.merge(Router::new().route("/peakbot-ca.crt", get(ca_cert_handler)));
        }
        app
    }

    /// Reaper: periodically expire sessions idle (no sockets) past the TTL.
    /// The registry it holds is the one every connection shares. needs_setup
    /// mode has no registry (no sessions), so no reaper (`None`).
    pub fn spawn_reaper(&self) -> Option<tokio::task::JoinHandle<()>> {
        let registry = self.ws_state.registry.clone()?;
        let ttl = self.ws_state.session_ttl;
        let tick = self.reaper_tick;
        Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(tick);
            loop {
                interval.tick().await;
                registry.reap(ttl);
            }
        }))
    }
}

/// Format a human-readable error message for `AddrInUse` (plan §E.14 #10, task I7).
fn format_addr_in_use(addr: SocketAddr) -> String {
    format!(
        "{addr} is already in use — a PeakBot service may already be running.\n         Check with: peakbot service status\n         To use a different port, start with: peakbot --bind 127.0.0.1:<port>"
    )
}

/// How long a Ctrl+C drains in-flight connections before the server is
/// dropped. `serve_plain` and `serve_tls` share it: an open
/// `/api/notify/stream` never finishes on its own (PR-B §7.4), so an
/// unbounded graceful drain would hang Ctrl+C on plain HTTP.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

impl WebUi {
    /// Serve plain HTTP with a Ctrl+C graceful shutdown. The drain is
    /// bounded by `SHUTDOWN_GRACE`: an open `/api/notify/stream` body never
    /// ends on its own, so without the bound `with_graceful_shutdown` would
    /// wait for it forever (PR-B §7.4).
    async fn serve_plain(&self, app: Router) -> Result<()> {
        let listener = match tokio::net::TcpListener::bind(self.addr).await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                anyhow::bail!("{}", format_addr_in_use(self.addr));
            }
            Err(e) => return Err(e.into()),
        };
        let url = self.entry_url();
        eprintln!("🌐 Shifu web UI: {url}  (Ctrl+C to quit)");
        self.maybe_open_browser(&url);

        let shutdown = tokio_util::sync::CancellationToken::new();
        tokio::spawn({
            let s = shutdown.clone();
            async move {
                let _ = tokio::signal::ctrl_c().await;
                s.cancel();
            }
        });
        let server =
            axum::serve(listener, app).with_graceful_shutdown(shutdown.clone().cancelled_owned());
        tokio::select! {
            r = server => r?,
            // Same bound as serve_tls: an open /api/notify/stream never
            // finishes on its own, so the drain must be capped.
            _ = async {
                shutdown.cancelled().await;
                tokio::time::sleep(SHUTDOWN_GRACE).await;
            } => {}
        }
        Ok(())
    }

    /// Serve HTTPS with PeakBot's built-in CA. Mints a leaf for this machine's
    /// SANs, prints the CA-install URL, and drains gracefully on Ctrl+C.
    async fn serve_tls(&self, app: Router) -> Result<()> {
        let tls_dir = tls::default_tls_dir()?;
        let sans = tls::local_sans(self.addr, &self.extra_sans);
        let server_config = tls::server_config(&tls_dir, &sans)?;

        let url = self.entry_url();
        eprintln!("🔒 Shifu web UI (HTTPS): {url}  (Ctrl+C to quit)");
        let host = tls::primary_lan_host(self.addr);
        eprintln!(
            "📲 Install the CA on your phone once: https://{host}:{}/peakbot-ca.crt",
            self.addr.port()
        );
        eprintln!(
            "   iOS: after installing, enable it under Settings → General → About → Certificate Trust Settings."
        );
        eprintln!("   CA stored at {}", tls_dir.display());
        eprintln!("🔑 CA fingerprint: {}", tls::ca_fingerprint(&tls_dir)?);
        self.maybe_open_browser(&url);

        let handle = axum_server::Handle::new();
        let shutdown = handle.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown.graceful_shutdown(Some(SHUTDOWN_GRACE));
        });

        let rustls_cfg =
            axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(server_config));
        match axum_server::bind_rustls(self.addr, rustls_cfg)
            .handle(handle)
            .serve(app.into_make_service())
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                anyhow::bail!("{}", format_addr_in_use(self.addr));
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// Serves the CA public certificate at `/peakbot-ca.crt` — tokenless on
/// purpose. The correct MIME + attachment disposition makes phones offer to
/// install it directly. A CA public cert carries no secret; only its private
/// key (never served, `0600` on disk) can sign.
async fn ca_cert_handler() -> Response {
    match tls::default_tls_dir().and_then(|dir| tls::ca_cert_pem(&dir)) {
        Ok(pem) => (
            [
                (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"peakbot-ca.crt\"",
                ),
            ],
            pem,
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("CA certificate unavailable: {e}"),
        )
            .into_response(),
    }
}

/// Name of the cookie the browser carries after the first token-bearing
/// request, so subsequent asset / `/commands` / `/ws` requests authenticate
/// without the token in the URL.
const TOKEN_COOKIE: &str = "peakbot_token";

/// Gate every route behind the shared secret. Installed only when a token is
/// configured. Accepts the token from the `?token=…` query (browser first
/// load) or the `peakbot_token` cookie (every request after). A query-borne
/// match sets the cookie so the token leaves the URL after one hop.
pub async fn require_token(
    State(token): State<Arc<str>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let via_query = token_from_query(req.uri().query()).is_some_and(|t| {
        // Raw first (older clients send it verbatim), then percent-decoded,
        // then form-decoded (`+` → space, what `url::Url` clients emit).
        let form = t.replace('+', " ");
        ct_eq_any(
            &[Some(t.into()), decode_lenient(t), decode_lenient(&form)],
            &token,
        )
    });
    let ok = via_query
        || token_from_cookie(&req)
            .is_some_and(|t| ct_eq_any(&[Some(t.into()), decode_lenient(t)], &token));

    if !ok {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }

    let mut resp = next.run(req).await;
    if via_query {
        // `HttpOnly` keeps JS from reading it; `SameSite=Strict` blocks
        // cross-site carriage. No `Secure` — the server is plain HTTP.
        let token = encode_token(&token);
        let cookie = format!("{TOKEN_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict");
        if let Ok(v) = header::HeaderValue::from_str(&cookie) {
            resp.headers_mut().insert(header::SET_COOKIE, v);
        }
    }
    resp
}

/// Everything but RFC 3986 unreserved characters gets percent-encoded.
const TOKEN_ENCODE: percent_encoding::AsciiSet = percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Percent-encode a token for a cookie value or a query value. The raw secret
/// breaks both: `;` ends a cookie early, `&`/`%`/`+` corrupt a query. Clients
/// (the desktop app, browsers) encode, so the gate must decode — see
/// [`require_token`] — and everything we emit must be encoded.
pub(super) fn encode_token(token: &str) -> String {
    percent_encoding::utf8_percent_encode(token, &TOKEN_ENCODE).to_string()
}

/// Percent-decode leniently: an invalid escape (`%zz`) stays literal, and
/// bytes that aren't UTF-8 yield `None` (no match, no panic).
fn decode_lenient(s: &str) -> Option<std::borrow::Cow<'_, str>> {
    percent_encoding::percent_decode_str(s).decode_utf8().ok()
}

/// True if any candidate equals the secret. Every candidate is compared (no
/// early exit) so timing doesn't reveal which form matched.
fn ct_eq_any(candidates: &[Option<std::borrow::Cow<'_, str>>], secret: &str) -> bool {
    candidates
        .iter()
        .flatten()
        .fold(false, |hit, c| ct_eq(c, secret) | hit)
}

/// Extract the `token` value from a URL query string, if present.
fn token_from_query(query: Option<&str>) -> Option<&str> {
    query?.split('&').find_map(|kv| kv.strip_prefix("token="))
}

/// Extract the `peakbot_token` value from the request's `Cookie` header.
fn token_from_cookie(req: &Request<Body>) -> Option<&str> {
    req.headers()
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|c| c.trim().strip_prefix(&format!("{TOKEN_COOKIE}=")))
}

/// Constant-time byte comparison. Length is allowed to leak (a token's length
/// is not the secret); the byte contents are compared in constant time so a
/// network timing side-channel can't recover the secret one byte at a time.
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The `/ws` route while `WebUi.deps` is None (spec §6.9, T19): the
/// needs_setup server has no sessions to attach to, so the upgrade is
/// refused with 503 and the exact JSON body `{"error":"setup required"}`.
/// The SPA reads `GET /api/settings` first and never opens the socket.
pub async fn ws_setup_guard() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::json!({ "error": "setup required" }).to_string(),
    )
        .into_response()
}

/// `GET /ws` — upgrade to a WebSocket, then run one independent session
/// for the connection's lifetime.
async fn ws_handler(ws: WebSocketUpgrade, State(state): State<WsState>) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

/// `GET /commands` — the slash-command list as JSON, the single source of
/// truth [`builtin_commands`]. Read-only; the frontend fetches it once to
/// populate the composer's slash palette. Not a WS frame, so `stdio` (which
/// doesn't render a palette) is untouched. Hand-rolled (like `serve_asset`)
/// to avoid pulling axum's `json` feature into all four platform builds.
async fn commands_handler() -> Response {
    match serde_json::to_vec(&builtin_commands()) {
        Ok(bytes) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(bytes),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to serialise commands: {e}"),
        )
            .into_response(),
    }
}

/// Sole owner of the WS sink. Generic over the sink so tests can inject a
/// stalled/recording/gated sink — a half-open peer is otherwise untestable.
/// Serialises every frame as JSON text, wraps with `WRITE_TIMEOUT` so a
/// stalled `send` tears the connection down (a timed-out send may have
/// written a partial frame into the TLS stream, so we never retry), and
/// interleaves `PING_INTERVAL` keepalives so the timeout can observe a
/// dead *idle* peer (see design §2.4).
pub(crate) async fn writer_loop<S>(mut sink: S, mut rx: OutboundRx)
where
    S: Sink<Message> + Unpin,
{
    let mut ping =
        tokio::time::interval_at(tokio::time::Instant::now() + PING_INTERVAL, PING_INTERVAL);
    // If we're slow on a frame, do *not* back-to-back ping on recovery —
    // an unconditional 2-byte ping is cheaper than tracking the state.
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let frame = tokio::select! {
            msg = rx.next() => match msg {
                Some(m) => match serde_json::to_string(&m) {
                    Ok(s) => Message::Text(s.into()),
                    Err(e) => {
                        tracing::error!("failed to serialise outbound message: {e:?}");
                        continue;
                    }
                },
                None => break, // all producers gone
            },
            _ = ping.tick() => Message::Ping(Bytes::new()),
        };
        // A timed-out `send` may have written a partial frame into the TLS
        // stream, so the sink is unusable afterwards: NEVER retry, always
        // tear down.
        match tokio::time::timeout(WRITE_TIMEOUT, sink.send(frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => break, // socket closed
            Err(_) => {
                tracing::warn!("closing socket: write stalled >{WRITE_TIMEOUT:?} (half-open peer)");
                break;
            }
        }
    }
    let _ = sink.close().await;
}

/// Which task ended the forward loop. Encoded as a type so teardown cannot
/// re-await a `JoinHandle` that already completed (which panics).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForwardExit {
    ReaderGone,
    WriterGone,
    StateEnded,
}

/// The SPA reads `tool_args` only for file paths, todo replay, and delegate
/// `role`/`parent_task_id` (adapt.ts); display uses `content`. ToolResult rows
/// duplicate the call's args (6.5 MB here), so the projection nulls them.
const WIRE_TOOL_ARGS: &[(&str, &[&str])] = &[
    ("file_create", &["path"]),
    ("file_str_replace", &["path"]),
    ("file_insert", &["path"]),
    ("file_read", &["path"]),
    ("delegate", &["role", "parent_task_id"]),
    ("todo", &[]), // verbatim passthrough
];

fn project_tool_args(tool: &str, args: &str) -> Option<String> {
    let fields = WIRE_TOOL_ARGS
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|f| f.1);
    let fields = fields?;
    if fields.is_empty() {
        return Some(args.to_string());
    }
    let obj: serde_json::Value = serde_json::from_str(args).ok()?;
    let obj = obj.as_object()?;
    let mut out = serde_json::Map::new();
    for field in fields {
        if let Some(val) = obj.get(*field) {
            out.insert(field.to_string(), val.clone());
        }
    }
    serde_json::to_string(&serde_json::Value::Object(out)).ok()
}

fn project_state_for_client(mut state: AppState) -> AppState {
    for m in &mut state.chat.messages {
        match m.role {
            MessageRole::ToolCall => {
                if let (Some(tool), Some(args)) = (&m.tool_name, &m.tool_args) {
                    m.tool_args = project_tool_args(tool, args);
                }
            }
            MessageRole::ToolResult => {
                m.tool_args = None;
                m.tool_result = None;
            }
            _ => {}
        }
    }
    state
}

/// Per-socket delta base: the SINGLE representation is `Option<AttachCursor>`.
/// `Some` = suffix frames against that cursor; `None` = full frames. There is
/// no "full forever" latch — a lineage break drops the base, but any later
/// cursor validated against the live projected history restores suffixes on
/// the SAME socket.
#[derive(Clone, Default)]
pub(crate) struct SocketDelta {
    inner: Arc<Mutex<Option<AttachCursor>>>,
}

impl SocketDelta {
    /// Attach-time construction. A valid cursor is the client's proof that it
    /// holds the prefix and understands `messages_from`; anything else sends
    /// full frames until a validated `sync_anchor` rebase restores the base.
    fn at_attach(since: Option<AttachCursor>, sm: &StateManager) -> Self {
        let base = match &since {
            Some(cursor) => match validate_cursor_logged(cursor, sm, "attach") {
                Ok(_) => Some(cursor.clone()),
                Err(_) => None,
            },
            None => None,
        };
        Self {
            inner: Arc::new(Mutex::new(base)),
        }
    }

    /// The prefix length this frame is relative to, or `None` for a full
    /// frame. An anchored prefix that no longer exists in the snapshot
    /// (compaction, clear, replacement) invalidates the base — the socket
    /// goes full until a validated rebase restores it.
    fn suffix_base(&self, state: &AppState) -> Option<usize> {
        let mut anchor = self.inner.lock().unwrap();
        let base = anchor.as_ref()?;
        if state.history_epoch != base.epoch || base.n > state.chat.messages.len() {
            tracing::debug!(
                n = base.n,
                epoch = base.epoch,
                server_epoch = state.history_epoch,
                rows = state.chat.messages.len(),
                "delta base invalidated — full frame until a validated rebase"
            );
            *anchor = None;
            return None;
        }
        Some(base.n)
    }

    /// Move the base after the client applied enough rows. The same cursor
    /// contract as attach. A cursorless rebase leaves a healthy base
    /// unchanged; a rejected rebase clears it (full frames until a later
    /// valid rebase — there is no permanent latch).
    fn rebase(&self, since: Option<AttachCursor>, sm: &StateManager) {
        let Some(cursor) = since else {
            tracing::debug!("cursorless rebase: base unchanged");
            return;
        };
        let base = match validate_cursor_logged(&cursor, sm, "rebase") {
            Ok(_) => Some(cursor),
            Err(_) => None,
        };
        *self.inner.lock().unwrap() = base;
    }
}

/// Validate against the live projected rows without cloning the transcript,
/// logging the outcome (why + counts only — never bodies or timestamps).
fn validate_cursor_logged(
    cursor: &AttachCursor,
    sm: &StateManager,
    at: &str,
) -> Result<usize, RejectReason> {
    let state = sm.state_arc();
    let guard = state.read().unwrap();
    match validate_cursor(cursor, &guard.chat.messages, guard.history_epoch) {
        Ok(n) => {
            tracing::debug!(at, n, epoch = cursor.epoch, "delta cursor accepted");
            Ok(n)
        }
        Err(reason) => {
            // A rejected cursor is a normal cold miss, not an error.
            tracing::info!(
                at,
                reason = reason.as_str(),
                n = cursor.n,
                epoch = cursor.epoch,
                server_epoch = guard.history_epoch,
                rows = guard.chat.messages.len(),
                "delta cursor rejected"
            );
            Err(reason)
        }
    }
}

/// Pump `StateManager` snapshots into the connection's coalescing slot
/// until any leg of the connection dies. The `writer` arm is what turns
/// "the writer noticed the peer is dead" into "the socket detaches from
/// the registry" — without it a half-open socket would keep
/// `AttachState.attached > 0` forever and block the idle-TTL reaper.
pub(crate) async fn forward_state(
    state_rx: &mut mpsc::Receiver<AppState>,
    out: &OutboundTx,
    sm: &StateManager,
    reader: &mut tokio::task::JoinHandle<()>,
    writer: &mut tokio::task::JoinHandle<()>,
    delta: &SocketDelta,
) -> ForwardExit {
    // One memo per connection (not per message): its resolve cache survives
    // across snapshots, and each snapshot is already a clone.
    let mut images = images::ImageLinks::default();
    // Only the server that owns the session beats: a relayed socket never runs
    // this loop, so the remote's beat is forwarded end to end and a dead upstream
    // goes quiet for the client.
    let mut beat = tokio::time::interval_at(
        tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
        HEARTBEAT_INTERVAL,
    );
    beat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            maybe_state = state_rx.recv() => {
                let Some(mut app_state) = maybe_state else { return ForwardExit::StateEnded };
                let exit = app_state.exit_requested;
                // Delta frames carry current metadata + only the suffix, so the
                // cached prefix is never re-sent (including during a running
                // turn). Slice first: the client already holds the projected
                // prefix, so image projection only needs the new rows.
                let messages_from = delta.suffix_base(&app_state);
                if let Some(n) = messages_from {
                    app_state.chat.messages = slice_from_messages(&app_state.chat.messages, n);
                }
                // Rewrite the already-cloned snapshot (not the shared state): /images/ links
                // must never leak to disk, and stdio's separate publish path has no server.
                let app_state = project_state_for_client(images.rewrite(app_state, &sm.session_cwd()));
                let published = match messages_from {
                    Some(n) => out.publish_state_delta(Arc::new(app_state), n),
                    None => out.publish_state(Arc::new(app_state)),
                };
                if published.is_err() {
                    return ForwardExit::WriterGone;
                }
                if exit { return ForwardExit::StateEnded }
            }
            _ = beat.tick() => {
                if out.send(OutboundMessage::Heartbeat).is_err() {
                    return ForwardExit::WriterGone;
                }
            }
            _ = &mut *reader => return ForwardExit::ReaderGone,
            _ = &mut *writer => return ForwardExit::WriterGone,
        }
    }
}

/// Drive one browser connection. The first frame must be `Attach`, which
/// binds the socket to a session in the registry (sharing an active one,
/// resuming a persisted one, or minting fresh). The socket then runs the
/// `StdioUi` three-task shape (writer sink, state broadcast, inbound reader)
/// over WS frames. On close it **detaches** — the session survives for other
/// sockets and for reconnect, and only expires via the reaper or a kill.
async fn handle_socket(socket: WebSocket, state: WsState) {
    let (ws_sink, ws_stream) = socket.split();
    serve_socket(ws_sink, ws_stream, state, Principal::Token).await;
}

/// The catalog row for a `profile@device` cloud target (machine = the bare
/// device slug, the cloud `MachineId`); the relay fills its agents. The
/// colour is the HOST's, so every profile on one device shares it.
pub fn cloud_target_info(name: &str) -> crate::config::resolve::ProfileInfo {
    let slug = name.rsplit_once('@').map_or("", |(_, d)| d);
    crate::config::resolve::ProfileInfo {
        name: name.to_string(),
        origin: "remote".to_string(),
        overrides_global: false,
        agents: Vec::new(),
        color: crate::config::file::TabColor::derived(slug),
        machine: Some(slug.to_string()),
    }
}

/// [`handle_socket`] over any transport that speaks axum WS `Message`s
/// (p3-design §E.1): the axum path passes the split socket; CloudServe
/// (PR-C) adapts its `Frame(String)` stream to `Message::Text`. The
/// `principal` is the server-side boundary: a `CloudPeer` has `relayed`
/// forced on (no chaining) and its `shutdown` refused (§E.1).
async fn serve_socket<Si, St, E>(
    ws_sink: Si,
    mut ws_stream: St,
    state: WsState,
    principal: Principal,
) where
    Si: Sink<Message> + Unpin + Send + 'static,
    St: futures::Stream<Item = Result<Message, E>> + Unpin + Send + 'static,
{
    // Bounded FIFO (32) for ordered frames + a 1-deep coalescing `watch`
    // slot for `state` snapshots. Per-socket memory is ~3 payload-sized
    // allocations regardless of peer behaviour — see `src/ui/outbound.rs`
    // for the two-class delivery contract.
    let (out_tx, out_rx) = outbound_channel();
    let mut writer_task = tokio::spawn(writer_loop(ws_sink, out_rx));

    // Read the handshake frame. The client always sends `Attach` first; a
    // non-attach first frame attaches fresh and is then processed normally so
    // nothing is silently dropped. A socket that closes before any frame just
    // unwinds (writer drops on scope exit).
    let (convo, profile, agent, relayed, since, leftover) =
        match read_first_frame(&mut ws_stream).await {
            Some(text) => match serde_json::from_str::<InboundMessage>(&text) {
                Ok(InboundMessage::Attach {
                    convo,
                    profile,
                    agent,
                    relayed,
                    since,
                }) => (convo, profile, agent, relayed, since, None),
                _ => (None, None, None, false, None, Some(text)),
            },
            None => return,
        };
    // §E.1: the server decides — a cloud peer is always a relay, whatever
    // the frame claims (the client flag stays a hint for the token path).
    let relayed = relayed || matches!(principal, Principal::CloudPeer(_));

    // Bind to a session. On failure, send one error frame and drop the socket.
    // The `/ws` upgrade is only mounted when deps exist (needs_setup mode
    // replaces it with the 503 guard), so the registry is always present here.
    let registry = state
        .registry
        .clone()
        .expect("ws_handler is mounted only with deps; the needs_setup guard replaces it");

    // §F.5: a `profile@device` name resolves against the verified chain
    // (this core's Directory) — never the config's remote profiles, and
    // never a local session.
    if let Some(p) = profile.as_deref() {
        let name = remote::RemoteName::parse(p);
        if let remote::RemoteName::Cloud {
            profile: target, ..
        } = &name
        {
            match state.directory.resolve(&name).await {
                Ok(client) => {
                    let view = remote::relay::LocalView {
                        name: p.to_string(),
                        target_profile: target.clone(),
                        target_agent: None,
                        // One stub row so `relay::rewrite` keeps the target in
                        // the chip's catalog (and fills its agents).
                        catalog: vec![cloud_target_info(p)],
                    };
                    remote::relay::run(
                        ws_stream,
                        out_tx,
                        writer_task,
                        registry,
                        std::sync::Arc::new(client),
                        state.directory.clone(),
                        view,
                        convo,
                        agent,
                        since,
                    )
                    .await;
                }
                Err(e) => refuse(out_tx, writer_task, e.to_string()).await,
            }
            return;
        }
    }

    // §5.11 (freshness): the remote decision — is L a remote profile *right
    // now*, its target P and agent pin, and the relay's catalogue — comes
    // from ONE fresh global-config parse, never the boot catalogue: a
    // remote added or edited after boot must route on the NEXT attach.
    // Only an attach naming a profile that is not LOCAL in the boot
    // catalogue pays for the parse (a name has one kind per config; local
    // freshness is the session's own reload's job), as does an unpinned
    // attach on a relay-only boot catalogue.
    let home_attach =
        profile.is_none() && !relayed && registry.boot_catalog().default_bound().is_none();
    let fresh = match profile
        .as_deref()
        .filter(|p| !boot_has_local(registry.boot_catalog(), p))
    {
        Some(p) => Some(remote::fresh_attach(p)),
        // A relay-only config has no local session to mint, so an unpinned
        // attach takes the home remote's path. A relayed attach never does:
        // it keeps the E-CHAIN / local behaviour.
        None if home_attach => Some(remote::fresh_home_attach()),
        None => None,
    };
    let (remote_profile, fresh_catalog) = match fresh {
        Some(Ok(found)) => found,
        // E-CONFIG: exactly one locked error frame, then close. A
        // broken global config disables remote attaches — it never
        // falls back to a local session.
        Some(Err(e)) => {
            refuse(out_tx, writer_task, e.to_string()).await;
            return;
        }
        None => (None, Vec::new()),
    };

    // Zero-local config (no local profile, no home remote): nothing to attach
    // to. Tell the client with one typed frame and close — no session, no
    // "failed to start session" error. Web unpinned, non-relayed attach only.
    if home_attach && remote_profile.is_none() && fresh_catalog.iter().all(|i| i.origin == "remote")
    {
        let _ = out_tx.send(OutboundMessage::NoLocalProfile);
        drop(out_tx);
        let _ = writer_task.await;
        return;
    }

    // E-CHAIN (design §5.9): a relay may not reach through a remote profile.
    // Checked before `attach` so a refused chain never mints a session.
    if relayed && let Some(remote) = remote_profile.as_ref() {
        refuse(
            out_tx,
            writer_task,
            format!(
                "profile '{}' on this server is itself a remote profile — \
                 chaining remote profiles isn't supported",
                remote.name
            ),
        )
        .await;
        return;
    }

    // Remote(L) (design §5.1): relay and RETURN — no path from here reaches
    // `registry.attach`, so a failed remote never falls back to a local session.
    if let Some(remote) = remote_profile {
        if let Some(pin) = registry.profile_pin() {
            refuse(out_tx, writer_task, pinned_message(pin)).await;
            return;
        }
        // Resolve through this core's Directory (PR-C): the per-core
        // override for the e2e, the process-global one in production.
        let client = match state.directory.client(&remote.name).await {
            Ok(c) => c,
            Err(e) => {
                refuse(out_tx, writer_task, e.to_string()).await;
                return;
            }
        };
        let view = remote::relay::LocalView {
            name: remote.name.clone(),
            target_profile: remote.target.profile.clone(),
            target_agent: remote.target.agent.clone(),
            catalog: fresh_catalog,
        };
        remote::relay::run(
            ws_stream,
            out_tx,
            writer_task,
            registry,
            client,
            state.directory.clone(),
            view,
            convo,
            agent,
            since,
        )
        .await;
        return;
    }

    let want = convo.and_then(|s| Uuid::parse_str(&s).ok());
    let registered = match registry.attach(want) {
        Ok(r) => r,
        Err(e) => {
            let _ = out_tx.send(OutboundMessage::Error {
                message: format!("failed to start session: {e}"),
            });
            drop(out_tx);
            let _ = writer_task.await;
            return;
        }
    };
    // Stable detach handle (the session's creation id, which never changes
    // even when `/model` moves the session to a new conversation).
    let session_key = registered.session.conversation_id;
    // The conversation the socket actually bound to — the live id (equals the
    // creation id on a fresh attach; the current id on a reused session).
    let convo_id = registered
        .live_convo()
        .unwrap_or(registered.session.conversation_id);
    // The cursor is validated only after the session is bound (a resume/load
    // must be in place first). A valid cursor enables suffix frames on this
    // socket; absence or failure keeps the full-frame path.
    let delta = SocketDelta::at_attach(since, &registered.session.state_manager);

    // Attach-time profile selection ("ensure"). Refused before any handshake
    // frame so the client sees only the error; detach so the minted session
    // can idle out instead of pinning `attached`.
    if let Some(p) = profile.as_deref()
        && let Err(message) = ensure_selection(
            &registered.session,
            registry.profile_pin(),
            p,
            agent.as_deref(),
        )
    {
        registry.detach(session_key);
        refuse(out_tx, writer_task, message).await;
        return;
    }

    // Report the real id (may differ from `want` on a resume→fresh fallback),
    // then the usual handshake: `attached` → `ready` → `models_available`.
    let _ = out_tx.send(OutboundMessage::Attached {
        convo: convo_id.to_string(),
    });
    let _ = out_tx.send(OutboundMessage::Ready {
        v: crate::ui::wire::PROTOCOL_VERSION,
    });
    if !state.models.is_empty() {
        let _ = out_tx.send(OutboundMessage::ModelsAvailable {
            active: state.active_alias.to_string(),
            models: state.models.as_ref().clone(),
        });
    }

    let action_sender = registered.session.action_sender.clone();
    let sm_for_reader = registered.session.state_manager.clone();
    let registry_for_reader = registry.clone();
    let directory_for_reader = state.directory.clone();
    let reader_tx = out_tx.clone();
    let delta_for_reader = delta.clone();

    // Process a non-attach handshake frame before the reader loop starts.
    if let Some(frame) = leftover.filter(|f| !refused_for(principal, f, &out_tx)) {
        dispatch_inbound(
            &frame,
            &action_sender,
            &reader_tx,
            &sm_for_reader,
            &registry_for_reader,
            &directory_for_reader,
        );
    }

    // Inbound reader: parse WS frames → UiAction / off-band replies.
    let mut reader_task = tokio::spawn(async move {
        while let Some(frame) = ws_stream.next().await {
            let text = match frame {
                Ok(Message::Text(t)) => t.to_string(),
                Ok(Message::Close(_)) | Err(_) => break,
                // Ignore binary/ping/pong — the protocol is text-only.
                Ok(_) => continue,
            };
            let trimmed = text.trim();
            if trimmed.is_empty() || refused_for(principal, trimmed, &reader_tx) {
                continue;
            }
            // The anchor move is per-socket state, not a UiAction: handle it
            // here so the reader never queues it behind an agent turn.
            if let Ok(InboundMessage::SyncAnchor { since }) =
                serde_json::from_str::<InboundMessage>(trimmed)
            {
                delta_for_reader.rebase(since, &sm_for_reader);
                continue;
            }
            if !dispatch_inbound(
                trimmed,
                &action_sender,
                &reader_tx,
                &sm_for_reader,
                &registry_for_reader,
                &directory_for_reader,
            ) {
                break;
            }
        }
    });

    // State broadcast: push every AppState snapshot to the client's
    // coalescing slot until any leg of the connection dies. The
    // `writer_task` arm is the missing one the inline version never had —
    // without it, a writer torn down by `WRITE_TIMEOUT` would never wake
    // this loop and the socket would leak `attached > 0` in the registry,
    // blocking the idle-TTL reaper.
    let mut state_rx = registered.session.state_manager.subscribe();
    let _exit = forward_state(
        &mut state_rx,
        &out_tx,
        &registered.session.state_manager,
        &mut reader_task,
        &mut writer_task,
        &delta,
    )
    .await;

    // Teardown: stop the reader, drain the writer exactly once (the
    // forwarder already observed WriterGone if the writer died first;
    // awaiting again panics). The session stays alive in the registry for
    // other sockets / reconnect; it only ends via the reaper (idle TTL) or
    // an explicit kill.
    reader_task.abort();
    drop(out_tx);
    if !matches!(_exit, ForwardExit::WriterGone) {
        let _ = writer_task.await;
    }
    registry.detach(session_key);
}

/// A cloud peer may not stop the host: its `shutdown` is answered with the
/// locked error frame and DROPPED — the session keeps serving (§E.1).
/// The token-holder path is unchanged.
fn refused_for(principal: Principal, frame: &str, out_tx: &OutboundTx) -> bool {
    let refused = matches!(principal, Principal::CloudPeer(_))
        && matches!(
            serde_json::from_str::<InboundMessage>(frame),
            Ok(InboundMessage::Shutdown)
        );
    if refused {
        let _ = out_tx.send(OutboundMessage::Error {
            message: "shutdown is not allowed over Cloud Mode".into(),
        });
    }
    refused
}

/// Send one `error` frame, then close: dropping the last sender lets the
/// writer drain the frame and close the sink.
async fn refuse(out_tx: OutboundTx, writer_task: tokio::task::JoinHandle<()>, message: String) {
    let _ = out_tx.send(OutboundMessage::Error { message });
    drop(out_tx);
    let _ = writer_task.await;
}

/// Attach-time "ensure" (design §5.1): bind a conversation with no turns to
/// `(profile, agent)`. A conversation with turns keeps its persisted selection
/// (silently — no 🔒 line). A profile-only attach on the current profile keeps
/// the chosen agent, so a reconnect never resets a chip choice. The `Err`
/// strings are the locked E-UNKNOWN-PROFILE / E-PINNED texts; the lock, pin and
/// remote refusals are still enforced by `resolve_selection_choice` when the
/// `Select` runs.
fn ensure_selection(
    session: &crate::session::Session,
    pin: Option<&str>,
    profile: &str,
    agent: Option<&str>,
) -> Result<(), String> {
    let sm = &session.state_manager;
    if sm.conversation_has_turns() {
        return Ok(());
    }
    let state = sm.get_state();
    // The session's own (fresh, cwd-aware) catalogue. A remote name can't
    // get here: attach routing (remote-profiles §5.11) relays it — or
    // refuses with E-CONFIG — before `registry.attach` runs, and repo
    // files never define remotes.
    let Some(info) = state.catalog.iter().find(|p| p.name == profile) else {
        return Err(format!("Unknown profile '{profile}'."));
    };
    if let Some(pin) = pin
        && pin != profile
    {
        return Err(pinned_message(pin));
    }
    let cur = &state.selection;
    let agent = match agent {
        Some(a) => a,
        None if cur.profile == profile => cur.agent.as_str(),
        None => info.agents.first().map_or("", |a| a.name.as_str()),
    };
    if !info.agents.iter().any(|a| a.name == agent) {
        return Err(format!("Unknown agent '{agent}' in profile '{profile}'."));
    }
    if cur.profile == profile && cur.agent == agent {
        return Ok(());
    }
    let _ = session.action_sender.send(UiAction::Select {
        selection: crate::config::resolve::Selection {
            profile: profile.to_string(),
            agent: agent.to_string(),
            subagent_models: Default::default(),
        },
        model: None,
    });
    Ok(())
}

/// E-PINNED (design §5.12).
fn pinned_message(pin: &str) -> String {
    format!("This server is pinned to profile '{pin}' (--profile).")
}

/// True when the boot catalogue has `name` as a LOCAL entry — the attach
/// shapes that can never be remote, so the §5.11 fresh parse is skipped.
fn boot_has_local(catalog: &crate::config::resolve::Catalog, name: &str) -> bool {
    catalog
        .entries()
        .any(|e| matches!(e, crate::config::resolve::CatalogEntry::Local(l) if l.name == name))
}

/// Await the first text frame of a connection, skipping non-text control
/// frames. Returns `None` if the socket closes first.
async fn read_first_frame<St, E>(ws_stream: &mut St) -> Option<String>
where
    St: futures::Stream<Item = Result<Message, E>> + Unpin,
{
    while let Some(frame) = ws_stream.next().await {
        match frame {
            Ok(Message::Text(t)) => return Some(t.to_string()),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => continue,
        }
    }
    None
}

/// Parse one inbound line and dispatch it. Returns `false` when the loop
/// should stop (channel closed or `shutdown` received). Mirrors
/// `stdio::run_stdin_loop`'s match arms, plus the sticky-session frames.
fn dispatch_inbound(
    line: &str,
    action_sender: &UnboundedSender<UiAction>,
    out_tx: &OutboundTx,
    state_manager: &StateManager,
    registry: &SessionRegistry,
    directory: &std::sync::Arc<remote::Directory>,
) -> bool {
    match serde_json::from_str::<InboundMessage>(line) {
        Ok(InboundMessage::SendMessage { text, attachments }) => action_sender
            .send(UiAction::SendMessage { text, attachments })
            .is_ok(),
        Ok(InboundMessage::Stop) => action_sender.send(UiAction::RequestStop).is_ok(),
        // Pause/resume the running sub-agent — same immediate path as Stop
        // (the controller handles them without queueing behind the turn).
        Ok(InboundMessage::Pause) => action_sender.send(UiAction::PauseSubAgent).is_ok(),
        Ok(InboundMessage::Resume) => action_sender.send(UiAction::ResumeSubAgent).is_ok(),
        Ok(InboundMessage::SwitchModel { alias }) => {
            action_sender.send(UiAction::SwitchModel(alias)).is_ok()
        }
        Ok(InboundMessage::SwitchCwd { path }) => {
            action_sender.send(UiAction::ChangeCwd(path)).is_ok()
        }
        Ok(InboundMessage::Select {
            profile,
            agent,
            model,
            subagent_models,
        }) => action_sender
            .send(UiAction::Select {
                selection: crate::config::resolve::Selection {
                    profile,
                    agent,
                    subagent_models,
                },
                model,
            })
            .is_ok(),
        #[cfg(feature = "host")]
        Ok(InboundMessage::ListDir { path }) => out_tx.send(build_dir_listing(&path)).is_ok(),
        // No folders to pick on a phone; the Local SPA hides the cwd picker.
        #[cfg(not(feature = "host"))]
        Ok(InboundMessage::ListDir { path }) => out_tx
            .send(OutboundMessage::DirListing {
                path,
                parent: None,
                entries: Vec::new(),
                error: Some("browsing folders isn't available in PeakBot on this phone".into()),
            })
            .is_ok(),
        // Spawned: the merged list fetches the remotes (≤ 2 s each, §5.6)
        // and the reader loop must not block on it.
        Ok(InboundMessage::RequestConversations) => {
            let registry = registry.clone();
            let out_tx = out_tx.clone();
            let directory = directory.clone();
            tokio::spawn(async move {
                let listing = remote::listing::merged_listing(&directory, &registry).await;
                let _ = out_tx.send(listing.into_frame(None));
            });
            true
        }
        Ok(InboundMessage::RequestRecentDirs) => {
            let dirs = build_recent_dirs(state_manager);
            out_tx.send(OutboundMessage::RecentDirs { dirs }).is_ok()
        }
        // Routed by `profile` (§5.6): a remote profile goes to its server,
        // anything else is today's local kill. Spawned like the list.
        Ok(InboundMessage::KillSession { convo, profile }) => {
            let registry = registry.clone();
            let out_tx = out_tx.clone();
            let directory = directory.clone();
            tokio::spawn(async move {
                if let Some((listing, error)) =
                    remote::listing::answer_kill(&directory, &registry, &convo, profile.as_deref())
                        .await
                {
                    let _ = out_tx.send(listing.into_frame(error));
                }
            });
            true
        }
        // Re-attach mid-stream is a client bug; ignore rather than reset.
        Ok(InboundMessage::Attach { .. }) => true,
        // Handled by the socket reader (it mutates per-socket anchor state).
        Ok(InboundMessage::SyncAnchor { .. }) => true,
        Ok(InboundMessage::Shutdown) => {
            let _ = action_sender.send(UiAction::SendMessage {
                text: "/exit".to_string(),
                attachments: Vec::new(),
            });
            false
        }
        Err(e) => out_tx
            .send(OutboundMessage::Error {
                message: format!("invalid inbound JSON: {e}"),
            })
            .is_ok(),
    }
}

/// Serve a single file from the embedded bundle. Unknown routes fall back
/// to `index.html` (SPA client-side routing → 200, not 404), except paths
/// containing `..` which are refused. When the bundle has no `index.html`
/// (built without `make web`), the compiled-in stub is served instead so
/// the browser shows actionable text rather than a blank page.
async fn static_handler(req: Request<Body>) -> Response {
    // Read the path from the URI directly — a `Path<String>` extractor
    // would 500 on `/` (zero segments) and force an `Option` wrapper.
    let path = req.uri().path().trim_start_matches('/');

    if let Some(resp) = serve_asset(path) {
        return resp;
    }

    // Refuse traversal attempts; everything else is an SPA route.
    if path.contains("..") {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }

    serve_asset("index.html").unwrap_or_else(serve_stub)
}

/// Look up `path` in the embedded bundle, returning a 200 response with the
/// right `Content-Type`, or `None` if the bundle has no such file.
fn serve_asset(path: &str) -> Option<Response> {
    let file = Assets::get(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    Some(
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, mime.to_string())],
            Body::from(file.data.into_owned()),
        )
            .into_response(),
    )
}

/// Serve the compiled-in "web UI not built" stub (bundle had no `index.html`).
fn serve_stub() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8".to_string())],
        Body::from(STUB_INDEX_HTML),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Path;
    use rig_core::completion::message::ImageMediaType;
    use sha2::{Digest, Sha256};

    #[test]
    fn format_addr_in_use_contains_expected_parts() {
        let addr: SocketAddr = "127.0.0.1:7823".parse().unwrap();
        let msg = format_addr_in_use(addr);
        assert!(msg.contains("127.0.0.1:7823"));
        assert!(msg.contains("already in use"));
        assert!(msg.contains("peakbot service status"));
        assert!(msg.contains("--bind"));
    }

    // --- Inbound dispatch: pause/resume → UiAction ---
    //
    // Contract for the pause/resume wire frames: `{"type":"pause"}` /
    // `{"type":"resume"}` must surface as `UiAction::PauseSubAgent` /
    // `ResumeSubAgent` on the controller's action channel — the same
    // immediate path `{"type":"stop"}` takes for `RequestStop` (handled
    // without queueing behind the running turn).

    fn dispatch_fixture() -> (
        tokio::sync::mpsc::UnboundedSender<UiAction>,
        tokio::sync::mpsc::UnboundedReceiver<UiAction>,
        OutboundTx,
        Arc<StateManager>,
        SessionRegistry,
    ) {
        let (action_tx, action_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _out_rx) = outbound_channel();
        let sm = StateManager::new_arc();
        let deps = crate::session::test_support::test_deps(None);
        let registry = SessionRegistry::new(Arc::new(deps));
        (action_tx, action_rx, out_tx, sm, registry)
    }

    #[test]
    fn inbound_pause_maps_to_pause_sub_agent_action() {
        let (tx, mut rx, out_tx, sm, registry) = dispatch_fixture();
        let kept = dispatch_inbound(
            r#"{"type":"pause"}"#,
            &tx,
            &out_tx,
            &sm,
            &registry,
            &std::sync::Arc::new(remote::Directory::new()),
        );
        assert!(kept, "pause frame must keep the socket loop alive");
        assert!(
            matches!(rx.try_recv().unwrap(), UiAction::PauseSubAgent),
            "pause frame must surface as UiAction::PauseSubAgent"
        );
    }

    #[test]
    fn inbound_resume_maps_to_resume_sub_agent_action() {
        let (tx, mut rx, out_tx, sm, registry) = dispatch_fixture();
        let kept = dispatch_inbound(
            r#"{"type":"resume"}"#,
            &tx,
            &out_tx,
            &sm,
            &registry,
            &std::sync::Arc::new(remote::Directory::new()),
        );
        assert!(kept, "resume frame must keep the socket loop alive");
        assert!(
            matches!(rx.try_recv().unwrap(), UiAction::ResumeSubAgent),
            "resume frame must surface as UiAction::ResumeSubAgent"
        );
    }

    /// Two-stage stop: the SPA's Stop button label depends on
    /// `state.stop_pending`, so the field must be part of the wire
    /// snapshot.
    #[test]
    fn state_snapshot_serialises_stop_pending() {
        let sm = StateManager::new_arc();
        let value = serde_json::to_value(&OutboundMessage::State {
            state: std::sync::Arc::new(sm.get_state()),
            messages_from: None,
        })
        .expect("serialises");
        assert_eq!(
            value["state"]["stop_pending"],
            serde_json::Value::Bool(false),
            "stop_pending defaults to false and must be present on the wire"
        );

        sm.set_running(true);
        sm.request_stop(); // first press: graceful
        let value = serde_json::to_value(&OutboundMessage::State {
            state: std::sync::Arc::new(sm.get_state()),
            messages_from: None,
        })
        .expect("serialises");
        assert_eq!(
            value["state"]["stop_pending"],
            serde_json::Value::Bool(true),
            "a pending graceful stop must reach the client so the button can escalate"
        );
    }

    #[test]
    fn inbound_stop_still_maps_to_request_stop() {
        // Regression guard for the arm next door: the pause/resume arms
        // landed between SendMessage and SwitchModel; Stop must not have
        // drifted.
        let (tx, mut rx, out_tx, sm, registry) = dispatch_fixture();
        let kept = dispatch_inbound(
            r#"{"type":"stop"}"#,
            &tx,
            &out_tx,
            &sm,
            &registry,
            &std::sync::Arc::new(remote::Directory::new()),
        );
        assert!(kept);
        assert!(matches!(rx.try_recv().unwrap(), UiAction::RequestStop));
    }

    // ── select inbound → UiAction (0.24 cutover) ──────────────────────────
    //
    // `{"type":"select","profile":…,"agent":…}` must surface as
    // `UiAction::Select(Selection)` on the controller's action channel —
    // the single frame that replaces `select_pipeline` / `select_profile`.

    #[test]
    fn inbound_select_maps_to_select_action() {
        let (tx, mut rx, out_tx, sm, registry) = dispatch_fixture();
        let kept = dispatch_inbound(
            r#"{"type":"select","profile":"dev","agent":"team"}"#,
            &tx,
            &out_tx,
            &sm,
            &registry,
            &std::sync::Arc::new(remote::Directory::new()),
        );
        assert!(kept, "select frame must keep the socket loop alive");
        let action = rx.try_recv().expect("an action must be emitted");
        assert_eq!(
            action,
            UiAction::Select {
                selection: crate::config::resolve::Selection {
                    profile: "dev".to_string(),
                    agent: "team".to_string(),
                    ..Default::default()
                },
                model: None,
            },
            "a select frame must surface as UiAction::Select with both legs"
        );
    }

    /// Selection-models plan §9.1/26: the extended select frame must surface
    /// with BOTH new legs on `UiAction::Select`.
    #[test]
    fn dispatch_select_frame_carries_models() {
        let (tx, mut rx, out_tx, sm, registry) = dispatch_fixture();
        let kept = dispatch_inbound(
            r#"{"type":"select","profile":"dev","agent":"team","model":"opus","subagent_models":{"tester":"haiku"}}"#,
            &tx,
            &out_tx,
            &sm,
            &registry,
            &std::sync::Arc::new(remote::Directory::new()),
        );
        assert!(kept, "select frame must keep the socket loop alive");
        match rx.try_recv().expect("an action must be emitted") {
            UiAction::Select { selection, model } => {
                assert_eq!(model.as_deref(), Some("opus"), "the model leg is forwarded");
                assert_eq!(
                    selection.subagent_models.get("tester").map(String::as_str),
                    Some("haiku"),
                    "the override map is forwarded"
                );
            }
            other => panic!("expected UiAction::Select, got {other:?}"),
        }
    }

    // ── kill_session inbound (RED until the refusal lands) ─────────────────
    //
    // Contract: `{"type":"kill_session","convo":id}` replies with a fresh
    // `conversations_list` — the post-kill active ids — and carries
    // `error: Some(KILL_RUNNING_MSG)` iff the kill was refused because the
    // session is still running. A refused kill leaves the session live
    // (still in the registry, no exit signalled); a granted kill removes it
    // (its row comes back `active=false`) and signals a graceful exit.
    //
    // The fixture needs a registry that can mint a REAL session (ollama
    // provider, in-memory storage), so it does not reuse `dispatch_fixture`
    // (whose registry is storage-less).

    fn kill_fixture() -> (
        tokio::sync::mpsc::UnboundedSender<UiAction>,
        OutboundTx,
        OutboundRx,
        SessionRegistry,
    ) {
        let (action_tx, _action_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, out_rx) = outbound_channel();
        let deps = crate::session::test_support::test_deps(Some(Arc::new(
            crate::storage::InMemoryStorage::default(),
        )));
        (
            action_tx,
            out_tx,
            out_rx,
            SessionRegistry::new(Arc::new(deps)),
        )
    }

    /// The graceful exit rides the session's own action channel and the
    /// controller loop processes it asynchronously — yield to the runtime
    /// (the loop shares this test's thread) and poll with a deadline.
    async fn wait_for_exit(sm: &StateManager) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !sm.exit_requested() {
            assert!(
                std::time::Instant::now() < deadline,
                "exit was never signalled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn kill_session_on_running_convo_replies_list_with_error() {
        let (action_tx, out_tx, mut out_rx, registry) = kill_fixture();
        let registered = registry.attach(None).expect("attach mints a session");
        let sm = registered.session.state_manager.clone();
        let convo = registered.live_convo().expect("live convo");
        // Persist the minted conversation so it shows up in the reply's list.
        sm.save_conversation().expect("save conversation");
        sm.set_running(true);

        let kept = dispatch_inbound(
            &format!("{{\"type\":\"kill_session\",\"convo\":\"{convo}\"}}"),
            &action_tx,
            &out_tx,
            &sm,
            &registry,
            &std::sync::Arc::new(remote::Directory::new()),
        );
        assert!(kept, "kill_session must keep the socket loop alive");

        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), out_rx.next())
            .await
            .expect("kill_session must reply within 5s")
            .expect("kill_session must reply with a conversations_list");
        match &reply {
            OutboundMessage::ConversationsList { error, .. } => {
                assert_eq!(
                    error.as_deref(),
                    Some(KILL_RUNNING_MSG),
                    "a refused kill must carry the refusal message"
                );
            }
            other => panic!("kill_session must reply with conversations_list, got {other:?}"),
        }
        // The reply's items are the post-kill snapshot: the session is still
        // bound, so the conversation's row must still be active.
        let parsed: serde_json::Value = serde_json::to_value(&reply).unwrap();
        let items = parsed["items"].as_array().expect("items must be an array");
        let row = items
            .iter()
            .find(|c| c["id"] == convo.to_string())
            .expect("the refused-kill conversation must still be listed");
        assert_eq!(row["active"], true, "a refused kill leaves the row active");
        assert!(
            registry.active_ids().contains(&convo),
            "a refused kill must leave the session live"
        );
        assert!(!sm.exit_requested(), "a refused kill must not signal exit");
    }

    #[tokio::test]
    async fn kill_session_on_idle_convo_replies_list_without_error() {
        let (action_tx, out_tx, mut out_rx, registry) = kill_fixture();
        let registered = registry.attach(None).expect("attach mints a session");
        let sm = registered.session.state_manager.clone();
        let convo = registered.live_convo().expect("live convo");
        // Persist the minted conversation so it shows up in the reply's list.
        sm.save_conversation().expect("save conversation");

        let kept = dispatch_inbound(
            &format!("{{\"type\":\"kill_session\",\"convo\":\"{convo}\"}}"),
            &action_tx,
            &out_tx,
            &sm,
            &registry,
            &std::sync::Arc::new(remote::Directory::new()),
        );
        assert!(kept, "kill_session must keep the socket loop alive");

        let reply = tokio::time::timeout(std::time::Duration::from_secs(5), out_rx.next())
            .await
            .expect("kill_session must reply within 5s")
            .expect("kill_session must reply with a conversations_list");
        match &reply {
            OutboundMessage::ConversationsList { error, .. } => {
                assert!(error.is_none(), "a granted kill must not carry an error");
            }
            other => panic!("kill_session must reply with conversations_list, got {other:?}"),
        }
        // The reply's items are the post-kill snapshot: the conversation is
        // still saved, but no session is bound to it anymore.
        let parsed: serde_json::Value = serde_json::to_value(&reply).unwrap();
        assert!(
            parsed.get("error").is_none(),
            "the error key must be omitted, not null, when there is no error"
        );
        let items = parsed["items"].as_array().expect("items must be an array");
        let row = items
            .iter()
            .find(|c| c["id"] == convo.to_string())
            .expect("the killed conversation must still be listed");
        assert_eq!(
            row["active"], false,
            "the killed conversation's row must be inactive"
        );
        assert!(
            !registry.active_ids().contains(&convo),
            "a granted kill must remove the session from the registry"
        );
        wait_for_exit(&sm).await;
    }

    /// Spawn the real axum router on a random loopback port, then
    /// roundtrip through `reqwest`. More honest than a tower-oneshot
    /// stub — exercises actual TCP, actual content-type headers, etc.
    async fn spawn_app() -> std::net::SocketAddr {
        let app: Router = Router::new()
            .route("/images/{id}", get(images::image_handler))
            .fallback(static_handler);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        addr
    }

    #[test]
    fn windowed_detection_matrix_is_pure() {
        assert!(!windowed_from(true, true, true, "linux"));
        assert!(windowed_from(false, false, true, "linux"));
        assert!(windowed_from(false, true, false, "linux"));
        assert!(!windowed_from(false, false, false, "linux"));
        assert!(windowed_from(false, false, false, "macos"));
        assert!(windowed_from(false, false, false, "windows"));
        assert!(!windowed_from(true, false, false, "macos"));
        assert!(!windowed_from(true, false, false, "windows"));
    }

    #[tokio::test]
    async fn root_serves_index_html() {
        let addr = spawn_app().await;
        let resp = reqwest::get(format!("http://{addr}/")).await.unwrap();
        let status = resp.status();
        let body = resp.text().await.unwrap();
        assert_eq!(status, 200, "body: {body}");
        let ct_index = body.find("Shifu").unwrap_or(usize::MAX);
        assert!(ct_index < 1024, "root body did not contain Shifu: {body}");
    }

    #[tokio::test]
    async fn unknown_route_falls_back_to_index() {
        let addr = spawn_app().await;
        let resp = reqwest::get(format!("http://{addr}/some/spa/route"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert!(body.contains("Shifu"), "SPA fallback body = {body:?}");
    }

    #[tokio::test]
    async fn dotdot_path_returns_404() {
        // Test the handler directly with a constructed Request — reqwest
        // normalises `..` segments client-side, so this scenario can
        // only be hit by a hand-crafted or malicious request.
        let req = axum::http::Request::builder()
            .uri("/../etc/passwd")
            .body(Body::empty())
            .unwrap();
        let resp = static_handler(req).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn commands_route_returns_builtin_commands() {
        let app: Router = Router::new().route("/commands", get(commands_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let resp = reqwest::get(format!("http://{addr}/commands"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()[reqwest::header::CONTENT_TYPE],
            "application/json"
        );
        let cmds: Vec<crate::ui::ui_trait::SlashCommand> = resp.json().await.unwrap();
        // Same list, same order as the source of truth.
        assert_eq!(cmds.len(), builtin_commands().len());
        assert_eq!(cmds[0].name, "help");
    }

    // --- /images/{id}: content-addressed image cache ---
    //
    // The handler can only see the process-wide `image_cache::dir()`, so
    // tests stay collision-free under parallel execution by making every
    // payload unique (content address ⇒ distinct id).

    /// 1x1 transparent PNG — the smallest decodable PNG.
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60,
        0x60, 0x60, 0x60, 0x00, 0x00, 0x00, 0x05, 0x00, 0x01, 0xa5, 0xf6, 0x45, 0x40, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    /// sha256-hex of `bytes` — mirrors the id minting in `image_cache`
    /// without depending on its private `spill_in` seam.
    fn sha256_hex(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Spill unique bytes into the process-wide cache; returns (id, bytes).
    fn spill_unique(media_type: ImageMediaType, tag: &str) -> (String, Vec<u8>) {
        let bytes = format!("{tag}-{}", Uuid::new_v4()).into_bytes();
        let image_ref = crate::image_cache::spill(&bytes, media_type, "test.png")
            .expect("spill into the global cache dir");
        (image_ref.id, bytes)
    }

    #[tokio::test]
    async fn images_route_serves_spilled_bytes_with_image_content_type() {
        let image_ref = crate::image_cache::spill(TINY_PNG, ImageMediaType::PNG, "tiny.png")
            .expect("spill the tiny png");
        let addr = spawn_app().await;
        let resp = reqwest::get(format!("http://{addr}/images/{}", image_ref.id))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()[reqwest::header::CONTENT_TYPE], "image/png");
        assert_eq!(resp.bytes().await.unwrap().to_vec(), TINY_PNG);
    }

    #[tokio::test]
    async fn images_route_content_type_follows_the_id_extension() {
        // `spill` only mints `jpg` for JPEG; the `jpeg` row is written
        // directly so the second arm of the match is exercised too.
        let rows: [(&str, ImageMediaType, Option<&str>, &str); 5] = [
            ("png", ImageMediaType::PNG, None, "image/png"),
            ("jpg", ImageMediaType::JPEG, None, "image/jpeg"),
            ("jpeg", ImageMediaType::JPEG, Some("jpeg"), "image/jpeg"),
            ("gif", ImageMediaType::GIF, None, "image/gif"),
            ("webp", ImageMediaType::WEBP, None, "image/webp"),
        ];
        let addr = spawn_app().await;
        for (ext, media_type, forced_ext, expected_ct) in rows {
            let bytes = format!("web-image-{ext}-{}", Uuid::new_v4()).into_bytes();
            let id = if let Some(ext) = forced_ext {
                let id = format!("{}.{}", sha256_hex(&bytes), ext);
                std::fs::write(crate::image_cache::dir().join(&id), &bytes).unwrap();
                id
            } else {
                crate::image_cache::spill(&bytes, media_type, "t.png")
                    .unwrap()
                    .id
            };
            let resp = reqwest::get(format!("http://{addr}/images/{id}"))
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "ext {ext}");
            assert_eq!(resp.headers()[reqwest::header::CONTENT_TYPE], expected_ct);
            assert_eq!(resp.bytes().await.unwrap().to_vec(), bytes, "ext {ext}");
        }
    }

    #[tokio::test]
    async fn images_route_sets_immutable_cache_control_and_nosniff() {
        let (id, _bytes) = spill_unique(ImageMediaType::PNG, "web-image-cache-headers");
        let addr = spawn_app().await;
        let resp = reqwest::get(format!("http://{addr}/images/{id}"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()[reqwest::header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            resp.headers()[reqwest::header::X_CONTENT_TYPE_OPTIONS],
            "nosniff"
        );
    }

    #[tokio::test]
    async fn images_route_404s_on_unknown_hash() {
        // Well-formed id for bytes we never spill — grammar passes, file
        // is absent, and the response must not reveal which.
        let id = format!(
            "{}.png",
            sha256_hex(format!("never-spilled-{}", Uuid::new_v4()).as_bytes())
        );
        let addr = spawn_app().await;
        let resp = reqwest::get(format!("http://{addr}/images/{id}"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);
        assert_eq!(resp.text().await.unwrap(), "not found");
    }

    #[tokio::test]
    async fn images_route_404s_on_malformed_id() {
        let bad_ids = [
            "not-hex.png".to_string(),
            format!("{}c.png", "ab".repeat(31)), // 63 hex chars
            format!("{}.png", "AB".repeat(32)),  // uppercase hex
        ];
        let addr = spawn_app().await;
        for id in &bad_ids {
            let resp = reqwest::get(format!("http://{addr}/images/{id}"))
                .await
                .unwrap();
            assert_eq!(resp.status(), 404, "id {id}");
        }
    }

    #[tokio::test]
    async fn images_route_404s_on_traversal_id() {
        let addr = spawn_app().await;
        // reqwest keeps `%2F` encoded, so this form reaches the server raw;
        // the extractor decodes it to `../../etc/passwd` before `path_for`
        // rejects it.
        let resp = reqwest::get(format!("http://{addr}/images/..%2f..%2fetc%2fpasswd"))
            .await
            .unwrap();
        assert_eq!(resp.status(), 404);

        // reqwest normalises literal `..` segments client-side, so the raw
        // form is only reachable by a hand-crafted request — call the
        // handler directly with the decoded segment (cf. `dotdot_path_returns_404`).
        let resp = images::image_handler(Path("../../etc/passwd".to_string())).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    // --- Phase 4: token auth ---

    /// Spawn `/commands` behind the token layer on a random loopback port.
    async fn spawn_gated(token: &str) -> std::net::SocketAddr {
        let secret: Arc<str> = token.into();
        let app: Router = Router::new()
            .route("/commands", get(commands_handler))
            // Route registered before the layer, as in the production
            // router, so the images route inherits the token gate.
            .route("/images/{id}", get(images::image_handler))
            .layer(from_fn_with_state(secret, require_token));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        addr
    }

    /// A client that doesn't follow redirects, so each request carries
    /// exactly what we set — the auth path is tested honestly. reqwest keeps
    /// no cookie store by default, so Set-Cookie is never auto-replayed.
    fn bare_client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn gated_rejects_missing_token() {
        let addr = spawn_gated("s3cret").await;
        let resp = bare_client()
            .get(format!("http://{addr}/commands"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn gated_rejects_wrong_token() {
        let addr = spawn_gated("s3cret").await;
        let resp = bare_client()
            .get(format!("http://{addr}/commands?token=nope"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn gated_accepts_query_and_sets_cookie() {
        let addr = spawn_gated("s3cret").await;
        let resp = bare_client()
            .get(format!("http://{addr}/commands?token=s3cret"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cookie = resp.headers()[reqwest::header::SET_COOKIE]
            .to_str()
            .unwrap();
        assert!(cookie.contains("peakbot_token=s3cret"), "cookie: {cookie}");
        assert!(cookie.contains("HttpOnly"), "cookie: {cookie}");
    }

    #[tokio::test]
    async fn gated_accepts_cookie_without_resetting_it() {
        let addr = spawn_gated("s3cret").await;
        let resp = bare_client()
            .get(format!("http://{addr}/commands"))
            .header(reqwest::header::COOKIE, "peakbot_token=s3cret")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // Cookie-authed requests don't re-issue Set-Cookie.
        assert!(!resp.headers().contains_key(reqwest::header::SET_COOKIE));
    }

    // --- `?token=` percent-decoding (token decode bug) ---
    //
    // `require_token` used to compare the RAW query value with the secret, so
    // a client that correctly percent-encodes a token with reserved
    // characters (the desktop's `WebTarget::with_token`, which uses
    // `Url::query_pairs_mut().append_pair`) got a 401. The server's own links
    // (`entry_url`, the pairing links, the relay's `Cookie:`) put the token
    // in RAW, so raw forms must keep working next to the decoded one.

    /// A token with reserved characters (`+`, `&`, `%`, space, `=`) that the
    /// server accepts verbatim from `--token` / config.
    const SPECIAL_TOKEN: &str = "a+b&c%d =x";

    /// `GET /commands?token=<query_value>` against a gate guarding `secret`.
    /// `query_value` goes on the wire exactly as given (already encoded).
    async fn status_for_query_token(secret: &str, query_value: &str) -> StatusCode {
        let addr = spawn_gated(secret).await;
        bare_client()
            .get(format!("http://{addr}/commands?token={query_value}"))
            .send()
            .await
            .unwrap()
            .status()
    }

    /// How the desktop (`WebTarget::with_token`) encodes the token: a
    /// form-urlencoded `append_pair` on a `Url`.
    fn desktop_encoded(token: &str) -> String {
        let mut u = url::Url::parse("http://h/").unwrap();
        u.query_pairs_mut().append_pair("token", token);
        u.query()
            .unwrap()
            .strip_prefix("token=")
            .unwrap()
            .to_string()
    }

    /// RED today: the raw value `a%2Bb%26c%25d%20%3Dx` != the secret.
    #[tokio::test]
    async fn percent_encoded_query_token_is_accepted() {
        let encoded = percent_encoding::utf8_percent_encode(
            SPECIAL_TOKEN,
            percent_encoding::NON_ALPHANUMERIC,
        )
        .to_string();
        assert_eq!(encoded, "a%2Bb%26c%25d%20%3Dx");
        assert_eq!(
            status_for_query_token(SPECIAL_TOKEN, &encoded).await,
            StatusCode::OK
        );
    }

    /// RED today: exactly what the desktop sends (`+` for the space,
    /// `%2B`/`%26`/`%25`/`%3D` for the reserved bytes).
    #[tokio::test]
    async fn desktop_form_encoded_query_token_is_accepted() {
        let encoded = desktop_encoded(SPECIAL_TOKEN);
        assert_eq!(encoded, "a%2Bb%26c%25d+%3Dx");
        assert_eq!(
            status_for_query_token(SPECIAL_TOKEN, &encoded).await,
            StatusCode::OK
        );
    }

    /// RED today: form encoding writes a space as `+`.
    #[tokio::test]
    async fn plus_in_query_is_accepted_as_form_encoded_space() {
        assert_eq!(status_for_query_token("a b", "a+b").await, StatusCode::OK);
    }

    /// GREEN guard — a fix that decodes `+` to space unconditionally would
    /// break the raw links the server prints for a token with a literal `+`.
    #[tokio::test]
    async fn raw_literal_plus_query_token_still_accepted() {
        assert_eq!(
            status_for_query_token("ab+cd", "ab+cd").await,
            StatusCode::OK
        );
    }

    /// GREEN guard — the raw `%` of a raw link (`entry_url` doesn't encode)
    /// is not a valid escape; it must keep matching the secret verbatim.
    #[tokio::test]
    async fn raw_query_token_with_invalid_percent_escape_still_accepted() {
        assert_eq!(
            status_for_query_token("pw%zz", "pw%zz").await,
            StatusCode::OK
        );
    }

    /// GREEN guard.
    #[tokio::test]
    async fn plain_query_token_still_accepted() {
        let token = "AbC-123_xyz.~";
        assert_eq!(status_for_query_token(token, token).await, StatusCode::OK);
    }

    /// GREEN guard — a decoded-but-different value never matches.
    #[tokio::test]
    async fn wrong_query_token_rejected() {
        assert_eq!(
            status_for_query_token("s3cret", "nope").await,
            StatusCode::UNAUTHORIZED
        );
        // Encoded-but-wrong, and a prefix of the right one.
        assert_eq!(
            status_for_query_token(SPECIAL_TOKEN, "a%2Bb%26c%25d").await,
            StatusCode::UNAUTHORIZED
        );
    }

    /// GREEN guard — malformed / non-UTF-8 escapes are a clean 401, no panic.
    #[tokio::test]
    async fn invalid_percent_escapes_in_query_token_are_rejected_not_panics() {
        for bad in ["%ZZ", "%", "%2", "%FF%FE", "%00", ""] {
            assert_eq!(
                status_for_query_token("s3cret", bad).await,
                StatusCode::UNAUTHORIZED,
                "token={bad:?}"
            );
        }
    }

    /// GREEN guard — an encoded `&` is data, not a pair separator:
    /// `s3cret%26x` decodes to `s3cret&x`, which is not `s3cret`.
    #[tokio::test]
    async fn encoded_ampersand_does_not_truncate_query_token() {
        assert_eq!(
            status_for_query_token("s3cret", "s3cret%26x").await,
            StatusCode::UNAUTHORIZED
        );
    }

    /// GREEN pin — the relay (`remote::Client`) sends the token RAW as
    /// `Cookie: peakbot_token=<token>`; that must stay accepted for a token
    /// with special characters (space and `%` included, as `HeaderValue`
    /// allows them).
    #[tokio::test]
    async fn raw_cookie_with_special_token_still_accepted() {
        let addr = spawn_gated(SPECIAL_TOKEN).await;
        let resp = bare_client()
            .get(format!("http://{addr}/commands"))
            .header(
                reqwest::header::COOKIE,
                format!("peakbot_token={SPECIAL_TOKEN}"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// RED today (only because the query leg 401s): a query-authed request
    /// sets a cookie, and replaying exactly the `name=value` pair the server
    /// wrote must authenticate (browser round trip). Agnostic to whether the
    /// fix writes the cookie raw or encoded.
    #[tokio::test]
    async fn set_cookie_for_special_token_round_trips() {
        let addr = spawn_gated(SPECIAL_TOKEN).await;
        let first = bare_client()
            .get(format!(
                "http://{addr}/commands?token={}",
                desktop_encoded(SPECIAL_TOKEN)
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let set_cookie = first.headers()[reqwest::header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        // A browser stores/sends the pair up to the first `;`.
        let pair = set_cookie.split(';').next().unwrap().trim().to_string();
        let replay = bare_client()
            .get(format!("http://{addr}/commands"))
            .header(reqwest::header::COOKIE, pair)
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK, "Set-Cookie: {set_cookie}");
    }

    /// RED today — a SECOND, independent cookie bug: the cookie value is the
    /// raw secret, so a `;` in it ends the cookie value early
    /// (`peakbot_token=a;b; Path=/` is stored by a browser as `a`) and the
    /// replay 401s. Authenticating via the raw query (`;` is legal there)
    /// works today; only the cookie round trip is broken.
    #[tokio::test]
    async fn set_cookie_for_token_with_semicolon_round_trips() {
        let addr = spawn_gated("a;b").await;
        let first = bare_client()
            .get(format!("http://{addr}/commands?token=a;b"))
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let set_cookie = first.headers()[reqwest::header::SET_COOKIE]
            .to_str()
            .unwrap()
            .to_string();
        let pair = set_cookie.split(';').next().unwrap().trim().to_string();
        let replay = bare_client()
            .get(format!("http://{addr}/commands"))
            .header(reqwest::header::COOKIE, pair)
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK, "Set-Cookie: {set_cookie}");
    }

    #[tokio::test]
    async fn images_route_requires_token_when_gated() {
        // Pins the route placement: `/images/{id}` is registered before the
        // token layer, so it inherits the gate (unlike `/peakbot-ca.crt`).
        let (id, _bytes) = spill_unique(ImageMediaType::PNG, "web-image-gated");
        let addr = spawn_gated("s3cret").await;

        let resp = bare_client()
            .get(format!("http://{addr}/images/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = bare_client()
            .get(format!("http://{addr}/images/{id}?token=s3cret"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// Pins the uploads route placement: merged before the token layer, so
    /// both `/api/uploads` routes inherit the gate (unlike `/peakbot-ca.crt`).
    #[tokio::test]
    async fn uploads_routes_require_token_when_gated() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::attachments::UploadStore::new(
            dir.path().to_path_buf(),
            crate::config::UploadsConfig::default(),
        );
        let secret: Arc<str> = "s3cret".into();
        let app: Router = Router::new()
            .merge(uploads::router(store))
            .layer(from_fn_with_state(secret, require_token));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });

        let convo = Uuid::new_v4();
        let resp = bare_client()
            .post(format!(
                "http://{addr}/api/uploads?convo={convo}&name=x.txt"
            ))
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(b"hi".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let resp = bare_client()
            .get(format!("http://{addr}/api/uploads/{convo}/{convo}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn ct_eq_matches_only_identical_strings() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd")); // length mismatch
        assert!(!ct_eq("", "x"));
    }

    #[test]
    fn token_extractors_pick_the_right_field() {
        assert_eq!(token_from_query(Some("token=xyz")), Some("xyz"));
        assert_eq!(token_from_query(Some("a=1&token=xyz&b=2")), Some("xyz"));
        assert_eq!(token_from_query(Some("nope=1")), None);
        assert_eq!(token_from_query(None), None);

        let req = |cookie: &str| {
            Request::builder()
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(token_from_cookie(&req("peakbot_token=xyz")), Some("xyz"));
        assert_eq!(
            token_from_cookie(&req("other=1; peakbot_token=xyz")),
            Some("xyz")
        );
        assert_eq!(token_from_cookie(&req("other=1")), None);
    }

    // --- T7 / T9 / T13: WS outbound backpressure (design §5) ---
    //
    // These tests reference the planned `outbound` module API
    // (`OutboundTx`, `OutboundRx`, `outbound_channel`, `Disconnected`) and
    // the planned `writer_loop` / `forward_state` / `ForwardExit` items in
    // this module. None of them exist yet — that absence is the RED
    // baseline the design §5 documents. The bodies express the contract;
    // the implementer fills in the production code to make them pass.

    use crate::ui::app_state::{AppState, ChatMessage};
    use crate::ui::outbound::{OutboundRx, OutboundTx, outbound_channel};
    use crate::ui::wire::ModelInfo;
    use futures::Sink;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;
    use std::task::{Context, Poll};
    use tokio::sync::Semaphore;

    /// A `Sink<Message>` whose `poll_ready` and `poll_flush` return
    /// `Poll::Pending` forever. Models a half-open peer (kernel/TLS write
    /// buffers full, no FIN/RST) so a writer parked inside `send` is
    /// pinned there indefinitely — the production-incident condition.
    struct PendingSink;

    impl Sink<Message> for PendingSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Pending
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A `Sink<Message>` that records every frame it accepts and blocks
    /// each `poll_flush` until the test releases one permit on the
    /// semaphore. Lets the test gate exactly how many writes complete
    /// before the writer sees all producers gone.
    ///
    /// Implementation note: `poll_flush` stores its `Waker` in a shared
    /// slot so the test can wake the parked writer after `add_permits`.
    /// A `Semaphore`'s `try_acquire` does not register a waker on its
    /// own — only `acquire().await` does — so we need the explicit bridge
    /// to unblock a stalled flush.
    struct GatedSink {
        recorded: Arc<StdMutex<Vec<Message>>>,
        permits: Arc<Semaphore>,
        waker_slot: Arc<StdMutex<Option<std::task::Waker>>>,
    }

    impl Sink<Message> for GatedSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.recorded
                .lock()
                .expect("gated-sink mutex poisoned")
                .push(item);
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            // Store the waker so the test can wake us after adding permits.
            *self
                .waker_slot
                .lock()
                .expect("gated-sink waker mutex poisoned") = Some(cx.waker().clone());
            match self.permits.try_acquire() {
                Ok(_p) => Poll::Ready(Ok(())),
                Err(_) => Poll::Pending,
            }
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    /// T7 — incident regression. The design's `writer_loop` is generic
    /// over `S: Sink<Message> + Unpin`; we inject `PendingSink` to
    /// reproduce the half-open-peer condition without actually opening a
    /// socket. Live snapshot count must stay bounded and must not grow
    /// with the number of publishes — the invariance is the assertion.
    // The sentinel `usize::MAX` initialiser on `count_at_50`/`count_at_500`
    // is intentional (they're overwritten before being read) but trips the
    // unused-assignments lint; scope the allow to this test only.
    #[allow(unused_assignments)]
    #[tokio::test]
    async fn stalled_sink_keeps_exactly_one_snapshot_alive() {
        let (tx, rx): (OutboundTx, OutboundRx) = outbound_channel();
        let writer = tokio::spawn(writer_loop(PendingSink, rx));

        let mut weaks: Vec<std::sync::Weak<AppState>> = Vec::with_capacity(500);
        let mut count_at_50: usize = usize::MAX;
        let mut count_at_500: usize = usize::MAX;

        for i in 0..500 {
            let mut state = AppState::new();
            state.chat.messages = (0..(i + 1))
                .map(|n| ChatMessage::user(format!("m{n}")))
                .collect();
            let arc = Arc::new(state);
            weaks.push(Arc::downgrade(&arc));
            tx.publish_state(arc)
                .expect("producer must not be disconnected while tx is alive");
            // Give the writer task a chance to enter `sink.send(...).await`
            // and park on the first snapshot — without this yield the
            // writer never runs and the slot accumulates.
            tokio::task::yield_now().await;

            if i == 49 {
                count_at_50 = weaks.iter().filter(|w| w.upgrade().is_some()).count();
            }
        }

        count_at_500 = weaks.iter().filter(|w| w.upgrade().is_some()).count();

        // Drop the producer so the writer eventually exits; otherwise the
        // join handle leaks across the test boundary.
        drop(tx);
        let _ = writer.await;

        assert!(
            count_at_50 <= 2,
            "live snapshots after 50 publishes must be ≤ 2 (slot + at most one \
             in-flight); was {count_at_50}"
        );
        assert!(
            count_at_500 <= 2,
            "live snapshots after 500 publishes must be ≤ 2; was {count_at_500}"
        );
        // The invariance: a merely-slower leak would still pass the ≤2
        // bound at 50. The bug is that the count GROWS with publishes;
        // locking the equality is what catches the regression.
        assert_eq!(
            count_at_500, count_at_50,
            "live snapshot count must not grow between 50 and 500 publishes; \
             was {count_at_50} → {count_at_500}"
        );
    }

    /// T9 — locks the two-class delivery contract. Ordered control frames
    /// (`attached`/`ready`/`models_available`) must be delivered in send
    /// order, exactly once, never coalesced; `state` frames may be
    /// coalesced (newest wins) but the **last** one written must still be
    /// the newest published. A regression that drops ordered frames, or
    /// that reorders a state frame, would corrupt the SPA handshake.
    #[tokio::test]
    async fn slow_sink_coalesces_state_but_never_drops_ordered_frames() {
        let recorded: Arc<StdMutex<Vec<Message>>> = Arc::new(StdMutex::new(Vec::new()));
        let permits = Arc::new(Semaphore::new(0));
        let waker_slot: Arc<StdMutex<Option<std::task::Waker>>> = Arc::new(StdMutex::new(None));
        let sink = GatedSink {
            recorded: recorded.clone(),
            permits: permits.clone(),
            waker_slot: waker_slot.clone(),
        };
        let (tx, rx): (OutboundTx, OutboundRx) = outbound_channel();
        let writer = tokio::spawn(writer_loop(sink, rx));

        // Interleave 3 ordered frames with 50 state publishes — the
        // ordered trio is what the production code sends as the handshake.
        tx.send(OutboundMessage::Attached {
            convo: "c-1".to_string(),
        })
        .expect("ordered send must succeed before producer is dropped");
        for i in 0..50 {
            let mut state = AppState::new();
            state.chat.messages = (0..(i + 1))
                .map(|n| ChatMessage::user(format!("m{n}")))
                .collect();
            tx.publish_state(Arc::new(state))
                .expect("publish must succeed before producer is dropped");
        }
        tx.send(OutboundMessage::Ready { v: 0 })
            .expect("ordered send must succeed");
        tx.send(OutboundMessage::ModelsAvailable {
            active: "sonnet".to_string(),
            models: vec![ModelInfo {
                alias: "sonnet".to_string(),
                provider_name: "openrouter".to_string(),
                model_name: "anthropic/claude-sonnet-4.6".to_string(),
                context_size: 200_000,
            }],
        })
        .expect("ordered send must succeed");

        // Release enough permits to drain every queued frame (3 ordered
        // + ≤5 coalesced states = 8 max). Then wake the writer (it is
        // parked in `poll_flush` because permits started at 0).
        permits.add_permits(100);
        if let Some(w) = waker_slot
            .lock()
            .expect("gated-sink waker mutex poisoned")
            .take()
        {
            w.wake();
        }

        // Drop the producer so the writer sees "all producers gone" and
        // exits; then await the task so the recorded vec is final.
        drop(tx);
        let _ = writer.await;

        let frames = recorded.lock().expect("gated-sink mutex poisoned").clone();
        let mut ordered_kinds: Vec<&'static str> = Vec::new();
        let mut state_message_lens: Vec<usize> = Vec::new();
        for m in &frames {
            let text = match m {
                Message::Text(t) => t.clone(),
                other => panic!("unexpected non-text frame in GatedSink: {other:?}"),
            };
            match serde_json::from_str::<OutboundMessage>(&text)
                .expect("every recorded frame must deserialise as OutboundMessage")
            {
                OutboundMessage::Attached { .. } => ordered_kinds.push("attached"),
                OutboundMessage::Ready { .. } => ordered_kinds.push("ready"),
                OutboundMessage::ModelsAvailable { .. } => ordered_kinds.push("models_available"),
                OutboundMessage::State { state, .. } => {
                    state_message_lens.push(state.chat.messages.len());
                }
                other => panic!("unexpected variant in GatedSink: {other:?}"),
            }
        }

        assert_eq!(
            ordered_kinds,
            vec!["attached", "ready", "models_available"],
            "ordered frames must be delivered in send order, each exactly once; got {ordered_kinds:?}"
        );
        assert!(
            state_message_lens.len() <= 5,
            "state frames must be coalesced to ≤ 5 (50 publishes → at most 5 writes); \
             got {} writes with message-lens {state_message_lens:?}",
            state_message_lens.len()
        );
        assert!(
            state_message_lens.contains(&50),
            "the last coalesced state frame must be the newest (snapshot #50, \
             chat.messages.len() == 50); got lens {state_message_lens:?}"
        );
    }

    /// T13 — the literal missing `select!` arm. The current inline
    /// forwarder at `handle_socket` selects on `state_rx` and
    /// `reader_task` but **not** on `writer_task`, so a writer that has
    /// already returned never wakes the forwarder. The fix extracts
    /// `forward_state` with a third arm; this test is its contract.
    ///
    /// RED against the current code in two stages: first the function
    /// does not exist (compile error), then — once extracted without the
    /// arm — the call hangs past the 1 s timeout. Either way, the
    /// assertion is the one that encodes the bug.
    #[tokio::test]
    async fn forwarder_exits_when_writer_dies() {
        // state_rx that never yields — controls out the StateEnded arm.
        let (_state_tx, mut state_rx) = mpsc::channel::<AppState>(1);

        // reader that never completes — controls out the ReaderGone arm.
        let mut reader: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });

        // writer that has already finished — the arm under test.
        let mut writer: tokio::task::JoinHandle<()> = tokio::spawn(async {});

        // The forwarder needs an `OutboundTx`; we never use it because the
        // writer arm must fire first, but the function signature requires
        // one. Disconnect does not matter to the assertion.
        let (out, _rx): (OutboundTx, OutboundRx) = outbound_channel();
        let _ = _rx;

        let sm = StateManager::new();
        let exit = tokio::time::timeout(
            Duration::from_secs(1),
            forward_state(
                &mut state_rx,
                &out,
                &sm,
                &mut reader,
                &mut writer,
                &SocketDelta::default(),
            ),
        )
        .await
        .expect("forwarder must exit promptly when the writer task has already returned");

        assert!(
            matches!(exit, ForwardExit::WriterGone),
            "forwarder must return WriterGone when the writer task completes first; got {exit:?}"
        );
    }

    /// T14 — mirror of T13: a reader that returns must surface as
    /// `ReaderGone`. Guards the existing prompt-close path the inline
    /// forwarder added deliberately (the comment block at `handle_socket`).
    #[tokio::test]
    async fn forwarder_exits_when_reader_ends() {
        let (_state_tx, mut state_rx) = mpsc::channel::<AppState>(1);

        // reader that has already finished — the arm under test.
        let mut reader: tokio::task::JoinHandle<()> = tokio::spawn(async {});

        // writer that never completes — controls out the WriterGone arm.
        let mut writer: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });

        let (out, _rx): (OutboundTx, OutboundRx) = outbound_channel();
        let _ = _rx;

        let sm = StateManager::new();
        let exit = tokio::time::timeout(
            Duration::from_secs(1),
            forward_state(
                &mut state_rx,
                &out,
                &sm,
                &mut reader,
                &mut writer,
                &SocketDelta::default(),
            ),
        )
        .await
        .expect("forwarder must exit promptly when the reader task has already returned");

        assert!(
            matches!(exit, ForwardExit::ReaderGone),
            "forwarder must return ReaderGone when the reader task completes first; got {exit:?}"
        );
    }

    /// Invariant (runtime twin of `rewrite`'s by-value signature): the
    /// rewrite is presentation-only — it must never reach shared state or
    /// disk, because `sync_to_conversation` re-derives content from the
    /// live AppState.
    #[tokio::test]
    async fn forward_state_rewrites_the_frame_without_touching_shared_or_persisted_state() {
        use crate::storage::FileStorage;
        use crate::ui::app_state::MessageRole;

        let cwd = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(cwd.path().join("chart.png"), TINY_PNG).expect("write chart.png");

        // Real on-disk persistence: a leak would land in this file.
        let storage_dir = tempfile::TempDir::new().expect("tempdir");
        let sm = StateManager::new_arc_with_storage(Arc::new(
            FileStorage::new(storage_dir.path().to_path_buf()).expect("FileStorage"),
        ));
        sm.set_session_cwd(cwd.path().to_path_buf());
        sm.create_conversation(
            "red".into(),
            "provider".into(),
            "model".into(),
            cwd.path().to_string_lossy().into_owned(),
        );
        sm.add_user_message("make a chart".into());
        sm.add_assistant_message("see ![chart](chart.png)".into());

        // The T13/T14 harness: the state channel carries the owned detached
        // clone `subscribe()` would hand the forwarder; reader and writer
        // never complete, so only the state arm may fire.
        let (state_tx, mut state_rx) = mpsc::channel::<AppState>(1);
        let mut reader: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });
        let mut writer: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });
        let (out, mut rx): (OutboundTx, OutboundRx) = outbound_channel();

        // Ends the loop right after the first published frame.
        let mut detached = sm.get_state();
        detached.exit_requested = true;
        state_tx.send(detached).await.expect("send detached clone");

        let exit = tokio::time::timeout(
            Duration::from_secs(2),
            forward_state(
                &mut state_rx,
                &out,
                &sm,
                &mut reader,
                &mut writer,
                &SocketDelta::default(),
            ),
        )
        .await
        .expect("forwarder must exit after one published frame");
        assert!(
            matches!(exit, ForwardExit::StateEnded),
            "forwarder must end via the exit flag after one frame; got {exit:?}"
        );

        let frame = tokio::time::timeout(Duration::from_secs(1), rx.next())
            .await
            .expect("published frame must arrive")
            .expect("published frame present");
        let wire = match frame {
            OutboundMessage::State { state, .. } => state,
            other => panic!("expected a State frame, got {other:?}"),
        };
        let wire_content = wire
            .chat
            .messages
            .iter()
            .find(|m| m.role == MessageRole::Agent)
            .expect("agent row on the wire")
            .content
            .clone();

        // (a) the rewrite happened on the wire.
        assert!(
            wire_content.contains("/images/"),
            "wire frame must carry the rewritten link; got {wire_content:?}"
        );

        // (b) shared state still holds the raw path.
        let shared = sm.get_state();
        let shared_content = shared
            .chat
            .messages
            .iter()
            .find(|m| m.role == MessageRole::Agent)
            .expect("agent row in shared state")
            .content
            .clone();
        assert!(
            shared_content.contains("chart.png"),
            "shared state must keep the raw path; got {shared_content:?}"
        );
        assert!(
            !shared
                .chat
                .messages
                .iter()
                .any(|m| m.content.contains("/images/")),
            "rewritten links must never reach shared state"
        );

        // (c) persistence still holds the raw path (the real on-disk file).
        sm.save_conversation().expect("save conversation");
        let conv_id = sm
            .get_current_conversation_id()
            .expect("current conversation");
        let on_disk = std::fs::read_to_string(storage_dir.path().join(format!("{conv_id}.json")))
            .expect("conversation file on disk");
        assert!(
            on_disk.contains("chart.png"),
            "persisted conversation must keep the raw path"
        );
        assert!(
            !on_disk.contains("/images/"),
            "rewritten links must never reach disk"
        );
    }

    /// T8 — a stalled `sink.send` cannot pin the writer forever: the
    /// `WRITE_TIMEOUT` reaper must close it (and the connection). The
    /// paused-time advance fires the timeout deterministically.
    ///
    /// Note: `tokio::time::advance` only yields *once* (via its internal
    /// `yield_now`). We use that one yield to drive the writer into
    /// `sink.send`, then a second advance fires the timeout that was
    /// started at the sink. With a single advance the timeout would be
    /// created *after* the time-jump and never fire.
    #[tokio::test(start_paused = true)]
    async fn stalled_sink_is_torn_down_after_write_timeout() {
        let (tx, rx) = outbound_channel();
        let writer = tokio::spawn(writer_loop(PendingSink, rx));

        tx.publish_state(Arc::new(AppState::new()))
            .expect("publish while rx is alive");

        // First advance — its internal yield drives the writer into
        // `sink.send`, where it creates the Sleep that backs
        // `WRITE_TIMEOUT`. The advance itself doesn't fire that Sleep
        // because the Sleep didn't exist when the clock was bumped.
        tokio::time::advance(Duration::from_secs(1)).await;

        // Now the writer is parked in `timeout(WRITE_TIMEOUT, sink.send(...))`.
        // Advance past WRITE_TIMEOUT so the Sleep fires.
        tokio::time::advance(WRITE_TIMEOUT).await;

        // Once the timeout reaper tears down, the writer task must complete
        // promptly (the timeout resolution itself causes the break/close).
        tokio::time::timeout(Duration::from_secs(1), writer)
            .await
            .expect("writer must exit within 1s after the timeout reaper fires")
            .expect("writer task must not panic");

        // And producers see `Disconnected` afterwards.
        assert!(
            tx.publish_state(Arc::new(AppState::new())).is_err(),
            "publish_state must return Err after the writer tore down"
        );
    }

    /// T10 — an idle socket must still generate traffic (pings) so the
    /// write timeout and the kernel's retransmission give-up can observe
    /// a half-open peer even when no app data flows.
    ///
    /// `MissedTickBehavior::Delay` reschedules each tick to `now + period`
    /// after the previous one — so one big advance doesn't burst-deliver
    /// three pings. We do many small advances and yield between them so
    /// the runtime has a chance to poll the writer and emit each ping in
    /// turn. RecordingSink returns `Ready` everywhere, so each ping writes
    /// immediately.
    #[tokio::test(start_paused = true)]
    async fn idle_socket_sends_keepalive_pings() {
        let recorded: Arc<StdMutex<Vec<Message>>> = Arc::new(StdMutex::new(Vec::new()));
        let close_count: Arc<StdMutex<usize>> = Arc::new(StdMutex::new(0));
        let sink = RecordingSink {
            recorded: recorded.clone(),
            close_count: close_count.clone(),
        };
        let (tx, rx) = outbound_channel();
        let writer = tokio::spawn(writer_loop(sink, rx));

        // Drive the writer through enough time for ≥ 3 pings under
        // MissedTickBehavior::Delay. Each small `advance` yields once,
        // which gives the runtime a chance to poll the writer and let it
        // emit the next ping.
        for _ in 0..(PING_INTERVAL.as_secs() as usize * 4) {
            tokio::time::advance(Duration::from_secs(1)).await;
            // The yields inside `advance` only drive *one* ready task per
            // call; an extra yield lets the writer re-enter `select!`
            // after emitting a ping.
            tokio::task::yield_now().await;
        }

        // Drop the producer so the writer exits cleanly, then await it.
        drop(tx);
        let _ = writer.await;

        let frames = recorded
            .lock()
            .expect("recording-sink mutex poisoned")
            .clone();
        let pings = frames
            .iter()
            .filter(|m| matches!(m, Message::Ping(_)))
            .count();
        let texts = frames
            .iter()
            .filter(|m| matches!(m, Message::Text(_)))
            .count();
        assert!(
            pings >= 3,
            "writer must emit ≥ 3 ping frames during idleness; got {pings}"
        );
        assert_eq!(texts, 0, "idle writer must not emit text frames");
    }

    // ─── delta suffix frames on the shared forwarder ─────────────────────

    fn cursor_at(sm: &StateManager, n: usize) -> AttachCursor {
        let state = sm.get_state();
        let timestamp = serde_json::to_value(state.chat.messages[n - 1].timestamp)
            .expect("timestamp serialises")
            .as_str()
            .expect("timestamp is a string")
            .to_string();
        AttachCursor {
            n,
            timestamp,
            epoch: state.history_epoch,
        }
    }

    async fn forward_one(sm: &StateManager, delta: &SocketDelta) -> OutboundMessage {
        let (state_tx, mut state_rx) = mpsc::channel::<AppState>(1);
        let mut reader = tokio::spawn(async { futures::future::pending::<()>().await });
        let mut writer = tokio::spawn(async { futures::future::pending::<()>().await });
        let (out, mut rx) = outbound_channel();
        let mut detached = sm.get_state();
        detached.exit_requested = true;
        state_tx.send(detached).await.expect("send state");
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            forward_state(&mut state_rx, &out, sm, &mut reader, &mut writer, delta),
        )
        .await
        .expect("forwarder must finish");
        rx.next().await.expect("one state frame")
    }

    fn suffix_parts(frame: OutboundMessage) -> (AppState, Option<usize>) {
        match frame {
            OutboundMessage::State {
                state,
                messages_from,
            } => (Arc::unwrap_or_clone(state), messages_from),
            other => panic!("expected State, got {other:?}"),
        }
    }

    fn seeded_sm() -> Arc<StateManager> {
        let sm = StateManager::new_arc();
        sm.create_conversation("d".into(), "p".into(), "m".into(), "/tmp".into());
        for i in 1..=4 {
            sm.add_user_message(format!("m{i}"));
        }
        sm
    }

    #[tokio::test]
    async fn forward_state_emits_suffix_from_a_validated_anchor() {
        let sm = seeded_sm();
        let epoch = sm.get_state().history_epoch;
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 3)), &sm);
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from,
            Some(3),
            "a valid anchor must produce a suffix frame"
        );
        assert_eq!(
            state.chat.messages.len(),
            1,
            "only the authoritative tail is sent"
        );
        assert_eq!(state.chat.messages[0].content, "m4");
        assert_eq!(state.history_epoch, epoch, "metadata stays current");
    }

    #[tokio::test]
    async fn forward_state_keeps_the_suffix_while_a_turn_is_running() {
        let sm = seeded_sm();
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 3)), &sm);
        sm.set_running(true);
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from,
            Some(3),
            "a running turn must not force the cached prefix back onto the wire"
        );
        assert!(state.is_running, "runtime metadata is current");
        assert_eq!(state.chat.messages.len(), 1);
    }

    #[tokio::test]
    async fn forward_state_suffix_may_be_empty() {
        let sm = seeded_sm();
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 4)), &sm);
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(messages_from, Some(4), "an at-the-end anchor is valid");
        assert!(
            state.chat.messages.is_empty(),
            "the tail is empty, not absent"
        );
    }

    /// Renamed from `..._for_the_rest_after_a_lineage_break`: the full-frame
    /// fallback is no longer permanent — R1 proves a validated rebase
    /// resumes suffixes on the same socket. This pins the break itself.
    #[tokio::test]
    async fn forward_state_sends_full_after_a_lineage_break() {
        let sm = seeded_sm();
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 3)), &sm);
        sm.clear_chat();
        sm.add_user_message("fresh".into());
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from, None,
            "an epoch/prefix break drops the base — full until a validated rebase (R1)"
        );
        assert_eq!(
            state.chat.messages.len(),
            1,
            "the full rewritten history is sent"
        );
    }

    #[tokio::test]
    async fn rebase_moves_the_socket_base_for_later_frames() {
        let sm = seeded_sm();
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 2)), &sm);
        delta.rebase(Some(cursor_at(&sm, 4)), &sm);
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from,
            Some(4),
            "the new base is used by later frames"
        );
        assert!(state.chat.messages.is_empty());
    }

    /// Renamed from `invalid_rebase_latches_full`: a rejected rebase clears
    /// the base (frames go full), but the clear is not a latch — R3's
    /// validated rebase still restores suffixes afterwards.
    #[tokio::test]
    async fn invalid_rebase_clears_base() {
        let sm = seeded_sm();
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 2)), &sm);
        let mut bad = cursor_at(&sm, 4);
        bad.epoch = bad.epoch.wrapping_add(1);
        delta.rebase(Some(bad), &sm);
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from, None,
            "an invalid rebase must fall back to full"
        );
        assert_eq!(state.chat.messages.len(), 4);
    }

    #[tokio::test]
    async fn attach_without_a_cursor_stays_full() {
        let sm = seeded_sm();
        let (state, messages_from) = suffix_parts(forward_one(&sm, &SocketDelta::default()).await);
        assert_eq!(messages_from, None);
        assert_eq!(state.chat.messages.len(), 4);
    }

    #[tokio::test]
    async fn attach_with_an_invalid_cursor_stays_full() {
        let sm = seeded_sm();
        let mut bad = cursor_at(&sm, 3);
        bad.timestamp.push('0');
        let delta = SocketDelta::at_attach(Some(bad), &sm);
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(messages_from, None);
        assert_eq!(state.chat.messages.len(), 4);
    }

    // ─── delta recovery (locked design: no permanent full latch) ────────
    //
    // `SocketDelta` carries ONLY `Option<AttachCursor>` — a lineage break
    // drops the base (frames go full) but a later VALIDATED `sync_anchor`
    // rebase must be able to restore suffixes on the SAME socket. A
    // cursorless rebase leaves a healthy base unchanged; a rejected rebase
    // leaves/clears to full.

    /// R1: attach valid → suffix; `clear_chat` epoch bump + a message → full;
    /// a validated rebase with the new cursor → suffix again, same socket.
    #[tokio::test]
    async fn lineage_break_then_validated_rebase_resumes_suffixes_on_the_same_socket() {
        let sm = seeded_sm();
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 2)), &sm);
        let (_, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from,
            Some(2),
            "a validated attach anchor emits suffixes"
        );

        sm.clear_chat();
        sm.add_user_message("m1".into());
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(messages_from, None, "the epoch bump must fall back to full");
        assert_eq!(
            state.chat.messages.len(),
            1,
            "full carries the whole history"
        );

        delta.rebase(Some(cursor_at(&sm, 1)), &sm);
        sm.add_user_message("m2".into());
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from,
            Some(1),
            "a validated rebase from full/base-less state must resume suffixes on the SAME socket"
        );
        assert_eq!(state.chat.messages.len(), 1);
        assert_eq!(state.chat.messages[0].content, "m2");
    }

    /// R2: a rebase whose cursor belongs to a stale epoch (and a prefix that
    /// is gone) does not restore the delta.
    #[tokio::test]
    async fn stale_epoch_rebase_does_not_restore_delta() {
        let sm = seeded_sm();
        let stale = cursor_at(&sm, 2); // epoch E0, prefix of 4 rows
        let delta = SocketDelta::at_attach(Some(stale.clone()), &sm);
        sm.clear_chat();
        sm.add_user_message("m1".into()); // epoch E1, 1 row
        let (_, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(messages_from, None, "lineage break sends full");

        delta.rebase(Some(stale), &sm);
        let (_, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from, None,
            "a stale-epoch rebase must not restore the delta"
        );
    }

    /// R3: an invalid attach cursor sends full — and a later VALIDATED rebase
    /// still restores suffixes on the same socket (no permanent latch).
    #[tokio::test]
    async fn invalid_attach_cursor_falls_back_full_then_validated_rebase_restores_suffix() {
        let sm = seeded_sm();
        let mut bad = cursor_at(&sm, 3);
        bad.timestamp.push('0');
        let delta = SocketDelta::at_attach(Some(bad), &sm);
        let (state, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(messages_from, None, "an invalid attach cursor sends full");
        assert_eq!(state.chat.messages.len(), 4);

        delta.rebase(Some(cursor_at(&sm, 2)), &sm);
        let (_, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from,
            Some(2),
            "a validated rebase from base-less state must restore suffixes on the same socket"
        );
    }

    /// R4: a cursorless rebase leaves a healthy base unchanged — later frames
    /// keep sending suffixes against it.
    #[tokio::test]
    async fn cursorless_rebase_preserves_healthy_base() {
        let sm = seeded_sm();
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 2)), &sm);
        delta.rebase(None, &sm);
        let (_, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from,
            Some(2),
            "a cursorless rebase must leave the healthy base unchanged"
        );
    }

    /// R5: repeating the same valid rebase is idempotent — the base is the
    /// cursor, not a step; frames keep suffixing against it.
    #[tokio::test]
    async fn duplicate_same_valid_rebase_is_idempotent() {
        let sm = seeded_sm();
        let delta = SocketDelta::at_attach(Some(cursor_at(&sm, 2)), &sm);
        let cursor = cursor_at(&sm, 4);
        delta.rebase(Some(cursor.clone()), &sm);
        delta.rebase(Some(cursor.clone()), &sm);
        delta.rebase(Some(cursor), &sm);
        let (_, messages_from) = suffix_parts(forward_one(&sm, &delta).await);
        assert_eq!(
            messages_from,
            Some(4),
            "duplicate identical valid rebases change nothing"
        );
    }

    /// T2 (emitter): `forward_state` — not `writer_loop` — paces the 20 s
    /// text beats: the first one full interval after attach, then one per
    /// interval, in order and nothing else. A relayed socket never runs
    /// `forward_state`, so it never gets a locally generated beat.
    #[tokio::test(start_paused = true)]
    async fn forward_state_emits_a_heartbeat_every_20s_and_nothing_else() {
        let (_state_tx, mut state_rx) = mpsc::channel::<AppState>(1);
        let mut reader: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });
        let mut writer: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });
        let (out, mut rx): (OutboundTx, OutboundRx) = outbound_channel();
        let sm = StateManager::new();
        let delta = SocketDelta::default();

        let mut fwd = std::pin::pin!(forward_state(
            &mut state_rx,
            &out,
            &sm,
            &mut reader,
            &mut writer,
            &delta
        ));

        // Drive the forwarder for `secs` of paused time in 1 s steps; it must
        // not exit on its own (reader, writer and state never end).
        macro_rules! run_for {
            ($secs:expr) => {
                for _ in 0..$secs {
                    tokio::select! {
                        exit = &mut fwd => panic!("forwarder exited early: {exit:?}"),
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    }
                }
            };
        }
        // Everything queued so far; the forwarder is not polled while draining.
        async fn drain(rx: &mut OutboundRx) -> Vec<OutboundMessage> {
            let mut frames = Vec::new();
            while let Ok(Some(m)) = tokio::time::timeout(Duration::from_millis(1), rx.next()).await
            {
                frames.push(m);
            }
            frames
        }

        run_for!(19);
        let early = drain(&mut rx).await;
        assert!(
            early.is_empty(),
            "no beat before one full interval has elapsed; got {early:?}"
        );

        run_for!(42); // 61 s after attach: beats at 20, 40 and 60
        let frames = drain(&mut rx).await;
        assert_eq!(
            frames.len(),
            3,
            "exactly three beats at t+20/40/60 s and nothing else; got {frames:?}"
        );
        assert!(
            frames
                .iter()
                .all(|f| matches!(f, OutboundMessage::Heartbeat)),
            "every frame must be a Heartbeat; got {frames:?}"
        );
    }

    /// T2 (teardown): a beat the writer can no longer accept ends the
    /// forwarder as `WriterGone` — the same teardown a dead socket gets.
    #[tokio::test(start_paused = true)]
    async fn forward_state_exits_writer_gone_when_a_heartbeat_cannot_be_sent() {
        let (_state_tx, mut state_rx) = mpsc::channel::<AppState>(1);
        let mut reader: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });
        let mut writer: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });
        let (out, rx): (OutboundTx, OutboundRx) = outbound_channel();
        drop(rx); // every send now fails
        let sm = StateManager::new();

        let exit = tokio::time::timeout(
            Duration::from_secs(120),
            forward_state(
                &mut state_rx,
                &out,
                &sm,
                &mut reader,
                &mut writer,
                &SocketDelta::default(),
            ),
        )
        .await
        .expect("a failing heartbeat send must end the forwarder");
        assert!(
            matches!(exit, ForwardExit::WriterGone),
            "a heartbeat that cannot be sent must report WriterGone; got {exit:?}"
        );
    }

    /// T5 (cross-side pin): the SPA's stale window must stay strictly above
    /// 2× the server's beat interval, or a healthy peer that drops one beat
    /// trips the watchdog. The SPA constant lives in TypeScript; pinning it
    /// here keeps the two sides from drifting independently.
    #[test]
    fn client_stale_window_pins_the_server_heartbeat_interval() {
        let spa = include_str!("../../../web/src/liveness.ts");
        assert!(
            spa.contains("export const HEARTBEAT_STALE_MS = 45_000;"),
            "the SPA must pin HEARTBEAT_STALE_MS to 45_000"
        );
        assert!(
            45_000 > 2 * HEARTBEAT_INTERVAL.as_millis(),
            "the SPA's stale window must be > 2× the server's beat interval, \
             or a single dropped beat kills a healthy socket"
        );
    }

    /// T11 — healthy sink: the handshake trio is delivered in send order
    /// and the sink is closed exactly once on producer drop.
    #[tokio::test]
    async fn healthy_sink_writes_every_ordered_frame_then_closes() {
        let recorded: Arc<StdMutex<Vec<Message>>> = Arc::new(StdMutex::new(Vec::new()));
        let close_count: Arc<StdMutex<usize>> = Arc::new(StdMutex::new(0));
        let sink = RecordingSink {
            recorded: recorded.clone(),
            close_count: close_count.clone(),
        };
        let (tx, rx) = outbound_channel();
        let writer = tokio::spawn(writer_loop(sink, rx));

        tx.send(OutboundMessage::Attached {
            convo: "c-1".to_string(),
        })
        .unwrap();
        tx.send(OutboundMessage::Ready { v: 0 }).unwrap();
        tx.send(OutboundMessage::ModelsAvailable {
            active: "sonnet".to_string(),
            models: vec![ModelInfo {
                alias: "sonnet".to_string(),
                provider_name: "openrouter".to_string(),
                model_name: "anthropic/claude-sonnet-4.6".to_string(),
                context_size: 200_000,
            }],
        })
        .unwrap();

        drop(tx);
        let _ = writer.await;

        let frames = recorded
            .lock()
            .expect("recording-sink mutex poisoned")
            .clone();
        let texts: Vec<String> = frames
            .iter()
            .filter_map(|m| match m {
                Message::Text(t) => Some(t.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts.len(),
            3,
            "exactly the three handshake frames; got {texts:?}"
        );
        let kinds: Vec<&'static str> = texts
            .iter()
            .map(|s| {
                serde_json::from_str::<OutboundMessage>(s)
                    .map(|m| match m {
                        OutboundMessage::Attached { .. } => "attached",
                        OutboundMessage::Ready { .. } => "ready",
                        OutboundMessage::ModelsAvailable { .. } => "models_available",
                        other => panic!("unexpected variant: {other:?}"),
                    })
                    .unwrap_or_else(|e| panic!("unparseable frame: {e}: {s}"))
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["attached", "ready", "models_available"],
            "handshake trio must be delivered in send order"
        );
        assert_eq!(
            *close_count.lock().expect("recording-sink mutex poisoned"),
            1,
            "sink.close() must be called exactly once on producer drop"
        );
    }

    /// A `Sink<Message>` that records every frame and counts `close()`
    /// invocations. Used by T10/T11 to assert delivery ordering and the
    /// one-and-only-one close on producer drop.
    struct RecordingSink {
        recorded: Arc<StdMutex<Vec<Message>>>,
        close_count: Arc<StdMutex<usize>>,
    }

    impl Sink<Message> for RecordingSink {
        type Error = std::io::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.recorded
                .lock()
                .expect("recording-sink mutex poisoned")
                .push(item);
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            *self
                .close_count
                .lock()
                .expect("recording-sink mutex poisoned") += 1;
            Poll::Ready(Ok(()))
        }
    }

    // ── web wire reduction: `tool_result` never reaches the browser ────────
    //
    // The SPA declares `tool_result` (web/src/state.ts:27) but never reads it:
    // `adaptMessage` passes `content` through verbatim and `Message.tsx`
    // renders `content`. The raw payload (view_image's inline base64, long
    // bash output) is 60–86% of frame bytes, so the per-socket web frame must
    // drop it. The StateManager keeps the full payload — persistence, the
    // model's wire history, and stdio's separate publish path are untouched.
    //
    // RED: `forward_state` does not apply this reduction yet, so the published
    // frame still carries the payload and the assertions below fail. The
    // implementer applies it to the detached clone in `forward_state`, right
    // beside `images.rewrite` (same by-value discipline as `ImageLinks::rewrite`).

    /// 1 MiB of base64-ish payload starting with the PNG magic — the
    /// `view_image` shape that bloats every frame.
    fn megabyte_base64_payload() -> String {
        format!("iVBOR{}", "A".repeat(1024 * 1024 - "iVBOR".len()))
    }

    /// A `view_image` tool-result row: display line in `content`, the full
    /// base64 payload in `tool_result`. Built via the real constructor so the
    /// row is shaped exactly as production mints it.
    fn view_image_row_with_payload(payload: &str) -> ChatMessage {
        ChatMessage::tool_result(
            "view_image",
            r#"{"path":"shot.png"}"#,
            &format!(
                r#"{{"type":"image","data":"{payload}","mimeType":"image/png","image_ref":{{"id":"{}.png","display_name":"shot.png"}}}}"#,
                "ab".repeat(32)
            ),
            None,
        )
    }

    /// The delegate handoff banner — the display text the transcript shows for
    /// an interrupted sub-agent. It lives in `content` (via
    /// `format_tool_result` → `truncate_to_lines`), so it must survive the
    /// `tool_result` strip.
    const INTERRUPTED_BANNER: &str =
        "[delegate:reviewer] INTERRUPTED — the subagent context exceeded its max threshold.";

    /// The web frame for a state whose transcript holds a 1 MiB `tool_result`
    /// must:
    /// (a) carry no payload and stay small — the payload is 60–86% of frame
    ///     bytes today;
    /// (b) still carry each row's display text (`content`) — the SPA renders
    ///     `content`, never `tool_result`;
    /// (c) leave the StateManager's shared state holding the full payload —
    ///     the reduction applies to the wire copy only.
    #[tokio::test]
    async fn web_state_frame_drops_tool_result_but_keeps_content() {
        use crate::ui::app_state::{ChatState, MessageSource};

        let cwd = tempfile::TempDir::new().expect("tempdir");
        let sm = StateManager::new();
        sm.set_session_cwd(cwd.path().to_path_buf());

        let payload = megabyte_base64_payload();
        let interrupted = ChatMessage::tool_result(
            "delegate",
            r#"{"role":"reviewer","task":"review"}"#,
            INTERRUPTED_BANNER,
            None,
        )
        .with_source(MessageSource::SubAgent {
            role: "reviewer".to_string(),
        });
        let mut chat = ChatState::new();
        chat.add_message(view_image_row_with_payload(&payload));
        chat.add_message(interrupted);
        sm.update_chat_state(chat);

        // Test-setup sanity: the shared state really does hold the payload
        // before anything is forwarded.
        let shared_before = sm.get_state();
        let row = shared_before
            .chat
            .messages
            .iter()
            .find(|m| m.tool_name.as_deref() == Some("view_image"))
            .expect("view_image row in shared state");
        assert!(
            row.tool_result
                .as_deref()
                .is_some_and(|r| r.contains(&payload)),
            "fixture must carry the 1 MiB payload before the forward"
        );

        // The T13/T14 harness: the state channel carries the owned detached
        // clone `subscribe()` would hand the forwarder; reader and writer
        // never complete, so only the state arm may fire.
        let (state_tx, mut state_rx) = mpsc::channel::<AppState>(1);
        let mut reader: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });
        let mut writer: tokio::task::JoinHandle<()> =
            tokio::spawn(async { futures::future::pending::<()>().await });
        let (out, mut rx): (OutboundTx, OutboundRx) = outbound_channel();

        let mut detached = sm.get_state();
        detached.exit_requested = true;
        state_tx.send(detached).await.expect("send detached clone");

        let exit = tokio::time::timeout(
            Duration::from_secs(2),
            forward_state(
                &mut state_rx,
                &out,
                &sm,
                &mut reader,
                &mut writer,
                &SocketDelta::default(),
            ),
        )
        .await
        .expect("forwarder must exit after one published frame");
        assert!(
            matches!(exit, ForwardExit::StateEnded),
            "forwarder must end via the exit flag after one frame; got {exit:?}"
        );

        // The exact bytes the writer would put on the socket.
        let frame = tokio::time::timeout(Duration::from_secs(1), rx.next())
            .await
            .expect("published frame must arrive")
            .expect("published frame present");
        let wire = match frame {
            OutboundMessage::State { state, .. } => state,
            other => panic!("expected a State frame, got {other:?}"),
        };
        let json = serde_json::to_string(&OutboundMessage::State {
            state: wire.clone(),
            messages_from: None,
        })
        .expect("serialise the state frame");

        // (a) the payload is gone and the frame is small.
        assert!(
            !json.contains("iVBOR"),
            "web frame must not carry the base64 payload; frame was {} bytes",
            json.len()
        );
        assert!(
            json.len() < 64 * 1024,
            "web frame must stay under 64 KiB; was {} bytes",
            json.len()
        );

        // (b) the display text survives — the SPA renders `content`.
        assert!(
            json.contains("shot.png"),
            "the view_image row's display text must survive the reduction"
        );
        assert!(
            json.contains("INTERRUPTED"),
            "the delegate row's INTERRUPTED banner (in `content`) must survive"
        );

        // (c) the reduction is wire-copy only: shared state keeps the payload.
        let shared_after = sm.get_state();
        let row_after = shared_after
            .chat
            .messages
            .iter()
            .find(|m| m.tool_name.as_deref() == Some("view_image"))
            .expect("view_image row in shared state");
        assert!(
            row_after
                .tool_result
                .as_deref()
                .is_some_and(|r| r.contains(&payload)),
            "shared state must keep the full payload"
        );
        assert!(
            shared_after
                .chat
                .messages
                .iter()
                .any(|m| m.content.contains("INTERRUPTED")),
            "shared state must keep the INTERRUPTED banner"
        );
    }

    // ─── tool_args projection (using real module-level functions) ──────────
    use super::{project_state_for_client, project_tool_args};

    #[test]
    fn projection_file_read_keeps_only_path() {
        let args = r#"{"path":"/tmp/foo.rs","start_line":10}"#;
        let projected = project_tool_args("file_read", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["path"], "/tmp/foo.rs");
        assert!(
            obj.get("start_line").is_none(),
            "start_line must be dropped"
        );
    }

    #[test]
    fn projection_file_create_keeps_only_path() {
        let args = r#"{"path":"/tmp/x.rs","file_text":"fn main(){}","purpose":"test"}"#;
        let projected = project_tool_args("file_create", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["path"], "/tmp/x.rs");
        assert!(obj.get("file_text").is_none());
        assert!(obj.get("purpose").is_none());
    }

    #[test]
    fn projection_file_str_replace_keeps_only_path() {
        let args = r#"{"path":"/tmp/x.rs","old_str":"a","new_str":"b"}"#;
        let projected = project_tool_args("file_str_replace", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["path"], "/tmp/x.rs");
        assert!(obj.get("old_str").is_none());
        assert!(obj.get("new_str").is_none());
    }

    #[test]
    fn projection_file_insert_keeps_only_path() {
        let args = r#"{"path":"/tmp/x.rs","insert_line":5,"insert_text":"hi"}"#;
        let projected = project_tool_args("file_insert", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["path"], "/tmp/x.rs");
        assert!(obj.get("insert_line").is_none());
        assert!(obj.get("insert_text").is_none());
    }

    #[test]
    fn projection_delegate_keeps_role_and_parent_task_id() {
        let args =
            r#"{"role":"tester","task":"run tests","purpose":"verify fix","parent_task_id":42}"#;
        let projected = project_tool_args("delegate", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["role"], "tester");
        assert_eq!(obj["parent_task_id"], 42);
        assert!(obj.get("task").is_none(), "task must be dropped");
        assert!(obj.get("purpose").is_none(), "purpose must be dropped");
    }

    #[test]
    fn projection_delegate_omits_parent_task_id_when_absent() {
        let args = r#"{"role":"pm","task":"write spec"}"#;
        let projected = project_tool_args("delegate", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["role"], "pm");
        assert!(
            obj.get("parent_task_id").is_none(),
            "parent_task_id must be omitted when absent"
        );
        assert!(obj.get("task").is_none());
    }

    #[test]
    fn projection_todo_keeps_verbatim() {
        let args = r#"{"action":"add","tasks":["task 1","task 2"]}"#;
        let projected = project_tool_args("todo", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["action"], "add");
        assert!(obj["tasks"].is_array());
        assert_eq!(obj["tasks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn projection_todo_update_keeps_verbatim() {
        let args = r#"{"action":"update","task_id":1,"status":"completed"}"#;
        let projected = project_tool_args("todo", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["action"], "update");
        assert_eq!(obj["task_id"], 1);
        assert_eq!(obj["status"], "completed");
    }

    #[test]
    fn projection_todo_remove_keeps_verbatim() {
        let args = r#"{"action":"remove","task_id":2}"#;
        let projected = project_tool_args("todo", args).unwrap();
        let obj: serde_json::Value = serde_json::from_str(&projected).unwrap();
        assert_eq!(obj["action"], "remove");
        assert_eq!(obj["task_id"], 2);
    }

    #[test]
    fn projection_bash_returns_none() {
        let args = r#"{"command":"ls -la","purpose":"list files"}"#;
        assert!(project_tool_args("bash", args).is_none());
    }

    #[test]
    fn projection_think_returns_none() {
        let args = r#"{"thought":"I should check the docs"}"#;
        assert!(project_tool_args("think", args).is_none());
    }

    #[test]
    fn projection_web_search_returns_none() {
        let args = r#"{"query":"rust async","purpose":"research"}"#;
        assert!(project_tool_args("web_search", args).is_none());
    }

    #[test]
    fn projection_unknown_tool_returns_none() {
        let args = r#"{"anything":"here"}"#;
        assert!(project_tool_args("make_sandwich", args).is_none());
    }

    #[test]
    fn projection_non_json_args_returns_none() {
        assert!(project_tool_args("file_read", "not json at all").is_none());
    }

    #[test]
    fn projection_json_array_not_object_returns_none() {
        assert!(project_tool_args("file_read", "[1, 2, 3]").is_none());
    }

    #[test]
    fn projection_json_string_not_object_returns_none() {
        assert!(project_tool_args("file_read", "\"hello\"").is_none());
    }

    #[test]
    fn projection_json_number_not_object_returns_none() {
        assert!(project_tool_args("file_read", "42").is_none());
    }

    #[test]
    fn projection_json_boolean_not_object_returns_none() {
        assert!(project_tool_args("file_read", "true").is_none());
    }

    #[test]
    fn projection_json_null_not_object_returns_none() {
        assert!(project_tool_args("file_read", "null").is_none());
    }

    #[test]
    fn projection_empty_string_returns_none() {
        assert!(project_tool_args("file_read", "").is_none());
    }

    #[test]
    fn projection_idempotent_file_read() {
        let args = r#"{"path":"/tmp/foo.rs","start_line":10}"#;
        let once = project_tool_args("file_read", args).unwrap();
        let twice = project_tool_args("file_read", &once).unwrap();
        assert_eq!(once, twice, "project(project(x)) must equal project(x)");
    }

    #[test]
    fn projection_idempotent_delegate_with_parent() {
        let args = r#"{"role":"tester","task":"run tests","parent_task_id":42}"#;
        let once = project_tool_args("delegate", args).unwrap();
        let twice = project_tool_args("delegate", &once).unwrap();
        assert_eq!(once, twice, "project(project(x)) must equal project(x)");
    }

    #[test]
    fn projection_idempotent_delegate_without_parent() {
        let args = r#"{"role":"pm","task":"write spec"}"#;
        let once = project_tool_args("delegate", args).unwrap();
        let twice = project_tool_args("delegate", &once).unwrap();
        assert_eq!(once, twice, "project(project(x)) must equal project(x)");
    }

    #[test]
    fn projection_idempotent_todo() {
        let args = r#"{"action":"add","tasks":["t1"]}"#;
        let once = project_tool_args("todo", args).unwrap();
        let twice = project_tool_args("todo", &once).unwrap();
        assert_eq!(once, twice, "project(project(x)) must equal project(x)");
    }

    // ─── state projection (using real module-level functions) ──────────────

    /// Build a minimal AppState carrying the given messages.
    fn state_with_messages(messages: Vec<ChatMessage>) -> AppState {
        use crate::ui::app_state::ChatState;
        let mut chat = ChatState::new();
        for m in messages {
            chat.add_message(m);
        }
        AppState {
            chat,
            ..Default::default()
        }
    }

    #[test]
    fn state_projection_nulls_tool_args_on_tool_result_rows() {
        // A ToolResult row duplicates the call's args. All SPA consumers gate
        // on role === "toolcall", so the duplicate must not reach the wire.
        let args = r#"{"path":"/tmp/big.rs","file_text":"...6 MB of source..."}"#;
        let state = state_with_messages(vec![ChatMessage::tool_result(
            "file_create",
            args,
            "created /tmp/big.rs",
            Some("call-1".to_string()),
        )]);

        let projected = project_state_for_client(state);
        let row = &projected.chat.messages[0];
        assert!(
            row.tool_args.is_none(),
            "a ToolResult row's duplicated tool_args must be None on the wire"
        );
        assert!(
            row.tool_result.is_none(),
            "a ToolResult row's raw result must be None on the wire"
        );
        assert!(
            !row.content.is_empty(),
            "the display content must survive (the SPA renders it)"
        );
    }

    #[test]
    fn state_projection_projects_tool_args_on_tool_call_rows() {
        // A ToolCall row keeps a projected args blob: file_create → path only.
        let state = state_with_messages(vec![ChatMessage::tool_call(
            "file_create",
            r#"{"path":"/tmp/x.rs","file_text":"fn main(){}","purpose":"test"}"#,
            Some("call-1".to_string()),
        )]);

        let projected = project_state_for_client(state);
        let row = &projected.chat.messages[0];
        let args = row
            .tool_args
            .as_deref()
            .expect("a ToolCall row's args must be projected, not dropped");
        let obj: serde_json::Value = serde_json::from_str(args).unwrap();
        assert_eq!(obj["path"], "/tmp/x.rs");
        assert!(obj.get("file_text").is_none());
    }

    #[test]
    fn state_projection_keeps_projected_args_idempotent() {
        // Running the projection twice must yield the same wire shape.
        let state = state_with_messages(vec![ChatMessage::tool_call(
            "file_read",
            r#"{"path":"/tmp/foo.rs","start_line":10}"#,
            None,
        )]);
        let once = project_state_for_client(state);
        let args_once = once.chat.messages[0].tool_args.clone();
        let twice = project_state_for_client(once);
        assert_eq!(
            twice.chat.messages[0].tool_args, args_once,
            "project(project(x)) must equal project(x)"
        );
    }
}

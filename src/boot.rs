//! The boot sequence every front end shares once its own policy has
//! produced a `Config` (or decided there is none): the CLI (`main`) and the
//! in-process phone core (`embed::LocalCore`) both build their web UI
//! through [`web_boot`], so the two can never wire sessions differently.
//!
//! What stays with the caller is policy: where the config comes from
//! (repo files, a `--profile` pin), which skills / MCP servers / shell the
//! process gets, how bind, token and TLS resolve, and what a broken config
//! means (the CLI exits; the phone shows setup).

use crate::config::resolve::{Config, Home, LoadError, ParseCtx, RepoMode};
use crate::ui::web::settings::{SettingsBoot, TokenSource};
use crate::ui::{WebUi, build_models_snapshot};
use crate::{ConversationStorage, FileStorage, McpServerHandle, SessionDeps, ShellKind};
use crate::{SkillRegistry, attachments::UploadStore};
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The exact bytes created on a cloud-first first boot when the global
/// config is missing (P4). A minimal cloud-only config with no local
/// profiles — the phone boots as a controller, not an agent host.
pub const CLOUD_FIRST_CONFIG: &str =
    "general:\n  cloud:\n    relay: https://cloud.shifu.sh\n    ca: system\n";

/// Whether cloud-first config creation is allowed for this boot. Allowed
/// only when the boot is in web mode, not `--profile`-pinned, and no repo
/// `.peakbot/config.yaml` exists. TUI/stdio, pinned boots, and boots with
/// a repo config must not trigger creation.
pub fn cloud_first_allowed(web_mode: bool, pinned: bool, repo_config_exists: bool) -> bool {
    web_mode && !pinned && !repo_config_exists
}

/// Create `<config_dir>/config.yaml` with the exact [`CLOUD_FIRST_CONFIG`]
/// bytes and mode 0600. Create-only via `O_CREAT | O_EXCL` (`create_new`):
/// an existing file is left untouched and a concurrent creator loses with
/// `AlreadyExists` (a no-op); any other error propagates. Missing parent
/// directories are created first.
pub fn write_cloud_first_config(config_dir: &Path) -> anyhow::Result<()> {
    use std::io::Write;

    let final_path = config_dir.join("config.yaml");

    std::fs::create_dir_all(config_dir)?;

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = match opts.open(&final_path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e.into()),
    };

    file.write_all(CLOUD_FIRST_CONFIG.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Load the global config, bootstrapping the cloud-first config if it is
/// missing and `allow_bootstrap` is true.
///
/// This is the shared loader that both the host CLI and the Local edition
/// embed call. On a Missing error with allow_bootstrap, it writes
/// `CLOUD_FIRST_CONFIG` atomically and reloads. If creation or reload
/// fails, it returns the ORIGINAL Missing error so existing NeedsSetup
/// handling remains the fallback.
pub fn load_config_cloud_first(
    boot_cwd: &Path,
    repo_mode: RepoMode,
    parse_ctx: &ParseCtx<'_>,
    config_dir: &Path,
    allow_bootstrap: bool,
) -> Result<Config, LoadError> {
    let global_path = config_dir.join("config.yaml");

    // Try loading first (file may already exist).
    match Config::load_from_path(&global_path, boot_cwd, repo_mode, parse_ctx) {
        Ok(config) => Ok(config),
        Err(LoadError::Missing(path)) if allow_bootstrap => {
            // Bootstrap: write the cloud-first config, then reload.
            if write_cloud_first_config(config_dir).is_err() {
                return Err(LoadError::Missing(path));
            }
            match Config::load_from_path(&global_path, boot_cwd, repo_mode, parse_ctx) {
                Ok(config) => Ok(config),
                Err(_) => Err(LoadError::Missing(path)),
            }
        }
        Err(e) => Err(e),
    }
}

/// Build the deps every session is created from: the loaded config plus
/// the process-wide pieces the caller resolved, with the conversation
/// storage and the upload store derived from the config's boot-only
/// `general` keys. One instance per process (or per embedded core).
pub fn session_deps(
    config: Config,
    skills: SkillRegistry,
    mcp_handles: Vec<McpServerHandle>,
    boot_notices: Vec<String>,
    shell_kind: Option<ShellKind>,
    profile_pin: Option<String>,
) -> Arc<SessionDeps> {
    session_deps_in(
        config,
        skills,
        mcp_handles,
        boot_notices,
        shell_kind,
        profile_pin,
        UploadStore::default_root(),
    )
}

/// [`session_deps`] with the upload root injected (PR-C e2e seam):
/// `paths::init_roots` is a process-global OnceLock, so two cores in one
/// process must not both derive their upload dir from it.
pub fn session_deps_in(
    config: Config,
    skills: SkillRegistry,
    mcp_handles: Vec<McpServerHandle>,
    boot_notices: Vec<String>,
    shell_kind: Option<ShellKind>,
    profile_pin: Option<String>,
    uploads_root: PathBuf,
) -> Arc<SessionDeps> {
    let uploads = UploadStore::new(uploads_root, config.general.uploads);
    // Boot-only: the turn-end channel is process-wide and built ONCE, for
    // EVERY notification setting — the SSE feed's gate is
    // `general.notifications.enabled` (config, in the router merge), while
    // the channel itself also feeds the push forwarder (always-channel).
    // Derived before `config` moves into the Arc.
    let turn_ends = crate::notify::turn_end_channel();
    Arc::new(SessionDeps {
        storage: conversation_storage(&config),
        config: Arc::new(config),
        skills,
        mcp_handles: Arc::new(mcp_handles),
        boot_notices: Mutex::new(boot_notices),
        shell_kind,
        profile_pin,
        uploads,
        turn_ends,
    })
}

/// One storage shared by every session (it writes a file per conversation
/// id), or `None` when auto-save is off. A storage dir that can't be
/// created degrades to no persistence rather than refusing to boot.
fn conversation_storage(config: &Config) -> Option<Arc<dyn ConversationStorage>> {
    let conversation = &config.general.conversation;
    if !conversation.auto_save {
        return None;
    }
    let storage_dir = conversation.storage_dir_or_default();
    match FileStorage::new(storage_dir.clone()) {
        Ok(storage) => {
            tracing::info!("Conversation storage enabled at: {:?}", storage_dir);
            Some(Arc::new(storage))
        }
        Err(e) => {
            tracing::warn!(
                "Failed to create conversation storage at {:?}: {}. \
                 Continuing without persistence.",
                storage_dir,
                e
            );
            None
        }
    }
}

/// The web-server facts the caller resolved by its own policy (spec §8.4):
/// where it listens, the token guarding every route and where that token
/// came from, TLS, and the file locations the settings surface edits.
pub struct WebBoot {
    pub addr: SocketAddr,
    pub token: Option<String>,
    pub token_source: TokenSource,
    pub tls: bool,
    /// Extra TLS SANs (`--tls-name`); only meaningful with `tls`.
    pub tls_names: Vec<String>,
    pub config_dir: PathBuf,
    pub boot_cwd: PathBuf,
}

/// What the web UI serves: live chat sessions, or the needs_setup server
/// (spec §6.9) — the SPA and settings with `/ws` the 503 setup guard. A
/// boot migration failure only exists without a config, so it lives here.
pub enum WebSession {
    Ready(Arc<SessionDeps>),
    NeedsSetup { migrate_error: Option<String> },
}

/// The ONE web boot: the models snapshot and starting alias for the
/// picker, the settings surface's boot facts, and the `WebUi` itself.
/// Fails only when the deps' `--profile` pin names no local profile — the
/// CLI validates the pin first, and the embedded core never pins. A
/// relay-only config boots Ready with no models and an empty alias: the
/// remote catalog and list come from the relay on attach.
pub fn web_boot(web: WebBoot, session: WebSession) -> anyhow::Result<WebUi> {
    let (deps, models, active_alias, migrate_error) = match session {
        WebSession::Ready(deps) => {
            let (models, active_alias) = match deps.config.catalog.home() {
                Some(Home::Local(_)) => {
                    let start = deps
                        .config
                        .catalog
                        .start_bound(deps.profile_pin.as_deref())
                        .map_err(anyhow::Error::msg)?;
                    let active_alias = start.agent().main.model.alias.clone();
                    let models = build_models_snapshot(&deps.config.registry);
                    (models, active_alias)
                }
                Some(Home::Remote(_)) | None => (Vec::new(), String::new()),
            };
            (Some(deps), models, active_alias, None)
        }
        WebSession::NeedsSetup { migrate_error } => {
            (None, Vec::new(), String::new(), migrate_error)
        }
    };
    let settings = SettingsBoot {
        config_dir: web.config_dir,
        boot_cwd: web.boot_cwd,
        migrate_error,
        token_source: web.token_source,
    };
    Ok(WebUi::new(
        web.addr,
        deps,
        models,
        active_alias,
        web.token,
        web.tls,
        web.tls_names,
        settings,
    ))
}

/// The device's name on its card (green phase: the hostname, §B). The
/// toolchain's `std::env::hostname` is unavailable, so: env vars, then
/// `/etc/hostname`, then a fixed fallback.
pub fn device_name() -> String {
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(v) = std::env::var(var)
            && !v.trim().is_empty()
        {
            return v.trim().to_string();
        }
    }
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "peakbot".to_string())
}

/// Boot wiring (p3-design §B, PR-C): `general.cloud` present ⇒ spawn the
/// process-wide CloudLink (and publish it via `cloud::set_boot_handle` so
/// the remote `Directory` can resolve `profile@device`); absent ⇒ `None`
/// (the web API answers `cloud_disabled`). `state_dir` and `store` are
/// injected: `paths::init_roots` is process-global, so per-core state is
/// never derived from roots in tests. `inbound` = `WebUi::cloud_inbound()`
/// (host) or `None` (Local edition).
pub fn boot_cloud(
    config: &Config,
    state_dir: PathBuf,
    device_name: &str,
    store: Arc<dyn crate::cloud::SeedStore>,
    inbound: Option<crate::cloud::InboundHook>,
) -> Option<crate::cloud::CloudHandle> {
    boot_cloud_with_callback(
        config,
        state_dir,
        device_name,
        store,
        inbound,
        crate::cloud::login::CallbackSource::Loopback,
    )
}

/// [`boot_cloud`] with an explicit OAuth callback source (mobile: `DeepLink`).
pub fn boot_cloud_with_callback(
    config: &Config,
    state_dir: PathBuf,
    device_name: &str,
    store: Arc<dyn crate::cloud::SeedStore>,
    inbound: Option<crate::cloud::InboundHook>,
    callback: crate::cloud::login::CallbackSource,
) -> Option<crate::cloud::CloudHandle> {
    let Some(def) = &config.general.cloud else {
        return None;
    };
    // The resolve layer already validated this block; a re-parse failure is
    // a logic bug — stay Disabled rather than boot a broken link.
    let Ok(Some(mut cloud)) = crate::cloud::config::parse_cloud(Some(def)) else {
        tracing::error!("general.cloud failed to re-parse; Cloud Mode stays off");
        return None;
    };
    cloud.state_dir = state_dir;
    cloud.device_name = device_name.to_string();
    // Card platform byte (spec §4.1): the host edition is a computer, the
    // Local edition is the phone.
    #[cfg(feature = "host")]
    {
        cloud.platform = 1;
    }
    #[cfg(not(feature = "host"))]
    {
        cloud.platform = 4;
    }
    let handle = crate::cloud::spawn_with_callback(cloud, store, inbound, callback);
    crate::cloud::set_boot_handle(handle.clone());
    Some(handle)
}

/// Turn-end push forwarder: spawn the ONE detached sequential consumer that
/// turns every real turn end into one bounded empty-body `POST /push/notify`.
/// `Some` only when `general.cloud.push` is true (explicit per-server opt-in,
/// default OFF ⇒ zero turn-timing requests) AND a `CloudHandle` exists. The
/// returned `JoinHandle` is meant to be dropped — the task detaches; shutdown
/// is the channel closing (`Closed`) or process exit.
pub fn spawn_push_forwarder(
    config: &Config,
    turn_ends: &crate::notify::TurnEndTx,
    cloud: Option<&crate::cloud::CloudHandle>,
) -> Option<tokio::task::JoinHandle<()>> {
    let handle = cloud?;
    if !config.general.cloud.as_ref().is_some_and(|c| c.push) {
        return None;
    }
    let rx = turn_ends.subscribe();
    Some(tokio::spawn(crate::cloud::push_forwarder::run(
        handle.clone(),
        rx,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::resolve::{Config, ParseCtx, Source};
    use crate::session::test_support::test_deps;
    use crate::storage::InMemoryStorage;
    use crate::ui::web::settings::TokenSource;
    use std::sync::Arc;

    /// Mobile relay: a relay-only config (no providers, no local profile)
    /// boots the web UI as Ready — no models, empty active alias — instead
    /// of panicking on the CE1-era `default_bound` expect.
    #[test]
    fn web_boot_relay_only_config_is_ready_not_a_panic() {
        let yaml = "profiles:\n  dev on nas:\n    remote:\n      url: https://nas.lan:7823\n      token: tok123\n      ca: sha256:3f9a0123456789abcdef0123456789abcdef0123456789abcdef0123456789ab\n      profile: dev\n";
        let config = Config::parse(
            Source {
                path: std::path::Path::new("/global/config.yaml"),
                text: yaml,
            },
            None,
            &ParseCtx { known_skills: &[] },
        )
        .expect("a relay-only config must parse");
        let mut deps = test_deps(Some(Arc::new(InMemoryStorage::default())));
        deps.config = Arc::new(config);
        let dir = tempfile::tempdir().expect("boot dir");
        let web = WebBoot {
            addr: "127.0.0.1:0".parse().expect("loopback addr"),
            token: None,
            token_source: TokenSource::None,
            tls: false,
            tls_names: Vec::new(),
            config_dir: dir.path().to_path_buf(),
            boot_cwd: dir.path().to_path_buf(),
        };
        // A relay-only config must boot Ready (no models, empty alias).
        let ui = web_boot(web, WebSession::Ready(Arc::new(deps)))
            .expect("a relay-only config boots the web UI as Ready");
        let _ = ui; // the WebUi is unrunnable in a unit test; Ready-ness is the assertion
    }

    /// A global config with the `general.notifications` switch as asked.
    /// `auto_save: false` keeps the test off the disk (no storage dir).
    fn config_with_notifications(enabled: Option<bool>) -> Config {
        let line = enabled
            .map(|e| format!("  notifications:\n    enabled: {e}\n"))
            .unwrap_or_default();
        let text = format!(
            "providers:\n  - name: p\n    type: openai\n    api_key: k\n    models:\n      - name: m1\n        alias: a\nprofiles:\n  p:\n    agents:\n      a:\n        model: a\ngeneral:\n  conversation:\n    auto_save: false\n{line}"
        );
        Config::parse(
            Source {
                path: std::path::Path::new("/global/config.yaml"),
                text: &text,
            },
            None,
            &ParseCtx { known_skills: &[] },
        )
        .expect("fixture config must parse")
    }

    /// T-B1 → ALWAYS-CHANNEL (turn-end push): the config key gates the SSE
    /// FEED, not the channel. Boot builds the turn-end channel for EVERY
    /// notification setting — `turn_ends` is non-optional, so this pins
    /// that it is a LIVE, delivering feed the push forwarder can consume
    /// even when `general.notifications.enabled: false` keeps
    /// `/api/notify/stream` at 404.
    #[test]
    fn session_deps_builds_the_channel_for_every_notification_setting() {
        let base = |enabled: Option<bool>| {
            session_deps(
                config_with_notifications(enabled),
                SkillRegistry::default(),
                Vec::new(),
                Vec::new(),
                None,
                None,
            )
        };

        for enabled in [None, Some(true), Some(false)] {
            let deps = base(enabled);
            let mut rx = deps.turn_ends.subscribe();
            deps.turn_ends
                .send(crate::notify::TurnEnd {
                    convo: uuid::Uuid::new_v4(),
                    title: None,
                    outcome: crate::notify::TurnOutcome::Ok,
                    source: crate::notify::TurnSource::User,
                    ts: 0,
                })
                .expect("our own subscription is a receiver");
            assert!(
                rx.try_recv().is_ok(),
                "notifications {enabled:?} must STILL build a live channel — \
                 the push forwarder consumes it independently of the SSE feed"
            );
        }
    }
}

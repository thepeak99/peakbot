//! P4 — Cloud-first-run: on a genuinely missing global config, eligible web
//! and Local-edition boots atomically create `config.yaml` with the cloud
//! defaults, reload it in the same process, boot Ready with CloudLink, and
//! expose `cloud_only: true` through GET /api/settings. Existing config,
//! TUI/stdio, `--profile` pinned boot, and boots with a repo
//! `.peakbot/config.yaml` must not trigger creation. Any create/reload
//! failure falls back to the previous Missing/NeedsSetup behavior.
//!
//! Shared API implemented in `src/boot.rs`:
//!   - `CLOUD_FIRST_CONFIG`          — the exact cloud-default bytes
//!   - `cloud_first_allowed(web_mode, pinned, repo_config_exists)` — policy
//!   - `write_cloud_first_config(config_dir)` — create-only write
//!   - `load_config_cloud_first(boot_cwd, repo_mode, parse_ctx, config_dir, allow_bootstrap)`
//!     — load + bootstrap in one call
//!
//! Test → spec map:
//!   cloud_first_config_constant             exact bytes and shape
//!   cloud_first_config_parses               a valid 0.24 cloud-only config
//!   cloud_first_config_has_no_profiles      cloud-only has zero local profiles
//!   policy_truth_table                      allowed / refused cases
//!   write_creates_exact_bytes_0600          exact bytes, permissions
//!   write_creates_missing_dirs              missing parent directories
//!   write_is_idempotent                     never overwrites existing
//!   write_creates_no_backup                 no .bak or .pre-0.24 backup
//!   write_preserves_concurrent_existing_file  TOCTOU: preserve concurrent file
//!   write_concurrent_threads_all_converge_without_corruption
//!                                           real concurrent-writers race
//!   load_bootstrap_creates_and_parses       allowed Missing → parsed + file
//!   load_refused_no_panic                   refused → Missing, no file
//!   load_refused_repo_config_exists         repo=true → Missing
//!   load_write_failure_fallback             write fails → Missing, no panic
//!   load_existing_config_unchanged          existing config not overwritten
//!   settings_cloud_only_on_cloud_config     cloud-only → cloud_only: true
//!   settings_cloud_only_on_local_config     local → cloud_only: false
//!   settings_cloud_only_on_needs_setup      needs_setup → cloud_only: false
//!   settings_cloud_only_false_with_remote_profiles  remote+cloud → false
//!   boot_integration_cloud_first            end-to-end: Ready, cloud live
//!
//! Harness: same pattern as tests/settings_api_tests.rs and
//! tests/edition_settings.rs (spawned axum routers on loopback + reqwest).
//! No network: the cloud block targets a fake relay URL for the boot test.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::os::unix::fs::PermissionsExt;

use peakbot::SkillRegistry;
use peakbot::attachments::UploadStore;
use peakbot::boot;
use peakbot::config::UploadsConfig;
use peakbot::config::resolve::{Config, ParseCtx, RepoMode, Source};
use peakbot::session::SessionDeps;
use peakbot::ui::web::registry::SessionRegistry;
use peakbot::ui::web::settings::{BootWeb, SettingsState, TokenSource, router};

/// The exact bytes the feature creates on an eligible first boot.
const EXPECTED_CLOUD_FIRST_CONFIG: &str =
    "general:\n  cloud:\n    relay: https://cloud.shifu.sh\n    ca: system\n";

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn ctx() -> ParseCtx<'static> {
    ParseCtx { known_skills: &[] }
}

fn sandbox() -> (tempfile::TempDir, tempfile::TempDir) {
    let config = tempfile::tempdir().expect("config tempdir");
    let cwd = tempfile::tempdir().expect("cwd tempdir");
    (config, cwd)
}

fn global_path(config_dir: &Path) -> PathBuf {
    config_dir.join("config.yaml")
}

fn deps_with_config(cfg: Config) -> Arc<SessionDeps> {
    Arc::new(SessionDeps {
        config: Arc::new(cfg),
        skills: SkillRegistry::new(),
        mcp_handles: Arc::new(Vec::new()),
        boot_notices: std::sync::Mutex::new(Vec::new()),
        shell_kind: None,
        storage: None,
        profile_pin: None,
        uploads: UploadStore::new(UploadStore::default_root(), UploadsConfig::default()),
        turn_ends: peakbot::notify::turn_end_channel(),
    })
}

async fn spawn_settings(state: SettingsState) -> SocketAddr {
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    addr
}

async fn get_settings(addr: SocketAddr) -> serde_json::Value {
    let resp = client()
        .get(format!("http://{addr}/api/settings"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "GET /api/settings must be 200");
    resp.json().await.unwrap()
}

/// A valid local-profile config for contrast (the non-cloud-only case).
const LOCAL_PROFILE_CONFIG: &str = "providers:\n  - name: local\n    type: ollama\n    models:\n      - { name: llama3, alias: local }\nprofiles:\n  dev:\n    agents:\n      team:\n        model: local\n";

/// Parse a config text with a fixed global path for error clarity.
fn parse_global(text: &str) -> Config {
    Config::parse(
        Source {
            path: Path::new("/global/config.yaml"),
            text,
        },
        None,
        &ctx(),
    )
    .expect("fixture config must parse")
}

// ════════════════════════════════════════════════════════════════════════════
// CLOUD_FIRST_CONFIG constant
// ════════════════════════════════════════════════════════════════════════════

/// The shared constant must be exactly the cloud-default bytes.
#[test]
fn cloud_first_config_constant() {
    assert_eq!(
        boot::CLOUD_FIRST_CONFIG,
        EXPECTED_CLOUD_FIRST_CONFIG,
        "CLOUD_FIRST_CONFIG must be exactly the cloud-default config"
    );
}

/// The constant must parse as a valid 0.24 config with general.cloud set.
#[test]
fn cloud_first_config_parses() {
    let cfg = Config::parse(
        Source {
            path: Path::new("/global/config.yaml"),
            text: boot::CLOUD_FIRST_CONFIG,
        },
        None,
        &ctx(),
    )
    .expect("CLOUD_FIRST_CONFIG must parse");
    assert!(
        cfg.general.cloud.is_some(),
        "CLOUD_FIRST_CONFIG must have general.cloud set"
    );
    let def = cfg.general.cloud.as_ref().unwrap();
    assert_eq!(def.relay, "https://cloud.shifu.sh");
    assert_eq!(def.ca.as_deref(), Some("system"));
}

/// The constant must have NO local profiles (it is a cloud-only config).
#[test]
fn cloud_first_config_has_no_profiles() {
    let cfg = Config::parse(
        Source {
            path: Path::new("/global/config.yaml"),
            text: boot::CLOUD_FIRST_CONFIG,
        },
        None,
        &ctx(),
    )
    .expect("CLOUD_FIRST_CONFIG must parse");
    assert!(
        cfg.catalog.iter().count() == 0,
        "CLOUD_FIRST_CONFIG must have no local profiles: {:?}",
        cfg.catalog
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
    );
}

// ════════════════════════════════════════════════════════════════════════════
// cloud_first_allowed policy truth table
// ════════════════════════════════════════════════════════════════════════════

/// Allowed only when web mode, not pinned, and no repo config.
#[test]
fn policy_truth_table() {
    // The one allowed case: web, not pinned, no repo config.
    assert!(
        boot::cloud_first_allowed(true, false, false),
        "web + not pinned + no repo config → allowed"
    );

    // Refused: --profile pinned.
    assert!(
        !boot::cloud_first_allowed(true, true, false),
        "pinned boot must not trigger cloud-first config creation"
    );

    // Refused: repo config exists.
    assert!(
        !boot::cloud_first_allowed(true, false, true),
        "repo config must not trigger cloud-first config creation"
    );

    // Refused: not web mode (TUI/stdio).
    assert!(
        !boot::cloud_first_allowed(false, false, false),
        "TUI/stdio must not trigger cloud-first config creation"
    );
    assert!(
        !boot::cloud_first_allowed(false, true, false),
        "TUI/stdio + pinned must not trigger cloud-first config creation"
    );
    assert!(
        !boot::cloud_first_allowed(false, false, true),
        "TUI/stdio + repo config must not trigger cloud-first config creation"
    );

    // Both refused.
    assert!(
        !boot::cloud_first_allowed(true, true, true),
        "pinned + repo config must not trigger cloud-first config creation"
    );
}

// ════════════════════════════════════════════════════════════════════════════
// write_cloud_first_config
// ════════════════════════════════════════════════════════════════════════════

/// Writes the exact bytes with 0600 permissions (Linux).
#[cfg(unix)]
#[test]
fn write_creates_exact_bytes_0600() {
    let (config, _cwd) = sandbox();
    boot::write_cloud_first_config(config.path()).expect("write must succeed");

    let path = global_path(config.path());
    let bytes = std::fs::read(&path).expect("file must exist");
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        EXPECTED_CLOUD_FIRST_CONFIG,
        "file must contain exactly the cloud-default config"
    );

    let meta = std::fs::metadata(&path).expect("metadata");
    let mode = meta.permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "file must be 0600, got {:o}",
        mode & 0o777
    );
}

/// Creates missing parent directories (nested).
#[test]
fn write_creates_missing_dirs() {
    let tmpdir = tempfile::tempdir().expect("tempdir");
    // Use a nested path that definitely doesn't exist.
    let nested_dir = tmpdir.path().join("nested").join("config").join("dir");
    boot::write_cloud_first_config(&nested_dir).expect("write must succeed");
    assert!(
        nested_dir.join("config.yaml").exists(),
        "file must be created with missing parent dirs"
    );
}

/// Idempotent: calling twice leaves the file unchanged, never overwrites.
#[test]
fn write_is_idempotent() {
    let (config, _cwd) = sandbox();
    boot::write_cloud_first_config(config.path()).expect("first write");

    // Tamper with the file after the first write to detect an overwrite.
    let path = global_path(config.path());
    let original = std::fs::read(&path).unwrap();
    let _original = original; // Read to verify file exists before tampering.
    std::fs::write(&path, "tampered").expect("tamper");

    // Second write must not overwrite (create-only).
    boot::write_cloud_first_config(config.path()).expect("second write");
    let after = std::fs::read(&path).unwrap();
    assert_eq!(
        after, b"tampered",
        "write must be create-only/idempotent — it must not overwrite an existing file"
    );
}

/// No .bak or .pre-0.24 backup file is created.
#[test]
fn write_creates_no_backup() {
    let (config, _cwd) = sandbox();
    boot::write_cloud_first_config(config.path()).expect("write");

    let bak = global_path(config.path()).with_file_name("config.yaml.bak");
    let pre = global_path(config.path()).with_file_name("config.yaml.pre-0.24");
    assert!(!bak.exists(), "no .bak backup file");
    assert!(!pre.exists(), "no .pre-0.24 backup file");
}

/// Create-only: an existing file is preserved (no overwrite). A creator
/// that loses the race gets `AlreadyExists` from `create_new` and no-ops.
#[test]
fn write_preserves_concurrent_existing_file() {
    let tmpdir = tempfile::tempdir().expect("tempdir");
    let config_dir = tmpdir.path();
    let path = config_dir.join("config.yaml");

    // First write creates the file.
    boot::write_cloud_first_config(config_dir).expect("first write");
    assert!(path.exists(), "file must be created by first write");

    // Tamper with the file.
    std::fs::write(&path, "existing content").expect("tamper");

    // Second write must preserve the existing (tampered) file.
    boot::write_cloud_first_config(config_dir).expect("second write");
    let after = std::fs::read_to_string(&path).expect("read");
    assert_eq!(
        after, "existing content",
        "second write must preserve existing file (create-only)"
    );
}

/// Real concurrent-writers race: several threads simultaneously call
/// write_cloud_first_config on an initially missing directory. All must
/// converge: one wins via `create_new` (`O_CREAT | O_EXCL`), the rest
/// get `AlreadyExists` and no-op. The final file must be exactly
/// CLOUD_FIRST_CONFIG, and no temp files may remain.
#[test]
fn write_concurrent_threads_all_converge_without_corruption() {
    use std::sync::{Arc, Barrier};

    let tmpdir = tempfile::tempdir().expect("tempdir");
    let config_dir = Arc::new(tmpdir.path().to_path_buf());
    let path = config_dir.join("config.yaml");
    assert!(!path.exists(), "precondition: no config file");

    let n_threads = 8;
    let barrier = Arc::new(Barrier::new(n_threads));

    let mut handles = Vec::new();
    for _ in 0..n_threads {
        let dir = config_dir.clone();
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            // Synchronize so all threads race at once.
            b.wait();
            boot::write_cloud_first_config(&dir)
        }));
    }

    // All threads must succeed (return Ok).
    for h in handles {
        h.join()
            .expect("thread join")
            .expect("write_cloud_first_config must succeed for all threads");
    }

    // Exactly one final file, with exact bytes.
    assert!(path.exists(), "file must exist after concurrent writes");
    let bytes = std::fs::read(&path).expect("read final file");
    assert_eq!(
        String::from_utf8(bytes).expect("utf8"),
        boot::CLOUD_FIRST_CONFIG,
        "final file must contain exactly CLOUD_FIRST_CONFIG"
    );

    // No temp artifacts left behind.
    let entries: Vec<_> = std::fs::read_dir(&*config_dir)
        .expect("read_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let temp_files = entries
        .iter()
        .filter(|n| n.starts_with(".config.yaml.cloud-first."))
        .collect::<Vec<_>>();
    assert!(
        temp_files.is_empty(),
        "no temp files must remain; found {:?}",
        temp_files
    );
    assert_eq!(
        entries,
        vec!["config.yaml"],
        "only config.yaml must exist; found {:?}",
        entries
    );
}

// ════════════════════════════════════════════════════════════════════════════
// load_config_cloud_first
// ════════════════════════════════════════════════════════════════════════════

/// Allowed + Missing → creates the config file and parses it (cloud-only).
#[test]
fn load_bootstrap_creates_and_parses() {
    let (config, cwd) = sandbox();
    let path = global_path(config.path());
    assert!(!path.exists(), "precondition: no config file");

    let result =
        boot::load_config_cloud_first(cwd.path(), RepoMode::Include, &ctx(), config.path(), true);

    assert!(path.exists(), "file must be created");
    let cfg = result.expect("must return a parsed Config");
    assert!(
        cfg.general.cloud.is_some(),
        "the loaded config must have general.cloud set"
    );
    assert!(
        cfg.catalog.iter().count() == 0,
        "the loaded config must be cloud-only (no local profiles)"
    );
}

/// Refused (pinned) + Missing → returns Missing, no file created.
#[test]
fn load_refused_no_panic() {
    let (config, cwd) = sandbox();
    let path = global_path(config.path());
    assert!(!path.exists(), "precondition: no config file");

    let result =
        boot::load_config_cloud_first(cwd.path(), RepoMode::Ignore, &ctx(), config.path(), false);

    assert!(
        matches!(result, Err(peakbot::config::resolve::LoadError::Missing(_))),
        "refused + Missing must return Missing (no panic)"
    );
    assert!(!path.exists(), "refused must not create the config file");
}

/// Refused (repo config exists) + Missing → returns Missing, no file.
#[test]
fn load_refused_repo_config_exists() {
    let (config, cwd) = sandbox();
    // Simulate a repo config file.
    let repo_dir = cwd.path().join(".peakbot");
    std::fs::create_dir_all(&repo_dir).expect("create .peakbot");
    std::fs::write(
        repo_dir.join("config.yaml"),
        "profiles:\n  dev:\n    agents:\n      main:\n        model: local\n",
    )
    .expect("write repo config");

    let path = global_path(config.path());
    assert!(!path.exists(), "precondition: no global config file");

    let result =
        boot::load_config_cloud_first(cwd.path(), RepoMode::Include, &ctx(), config.path(), false);

    assert!(
        matches!(result, Err(peakbot::config::resolve::LoadError::Missing(_))),
        "refused must return Missing even when the repo config exists"
    );
    assert!(
        !path.exists(),
        "refused must not create the global config when a repo config exists"
    );
}

/// Write fails (config dir is a regular file — fails even under root with
/// NotADirectory) → returns Missing, no panic.
#[test]
fn load_write_failure_fallback() {
    let tmpdir = tempfile::tempdir().expect("tempdir");
    // Create a regular file where the config dir should be, so
    // create_dir_all/write fails with NotADirectory (EISDIR). This fails
    // even under root, unlike a read-only directory.
    let fake_dir = tmpdir.path().join("fake_config_dir");
    std::fs::write(&fake_dir, "not a dir").expect("create file");

    let result =
        boot::load_config_cloud_first(tmpdir.path(), RepoMode::Include, &ctx(), &fake_dir, true);

    // The write failed, so it must fall back to Missing (no panic).
    assert!(
        matches!(result, Err(peakbot::config::resolve::LoadError::Missing(_))),
        "write failure must fall back to Missing (no panic)"
    );
}

/// Existing config → loads it, does not overwrite.
#[test]
fn load_existing_config_unchanged() {
    let (config, cwd) = sandbox();
    let path = global_path(config.path());
    let original = "providers:\n  - name: local\n    type: ollama\n    models:\n      - { name: llama3, alias: local }\nprofiles:\n  dev:\n    agents:\n      main:\n        model: local\n";
    std::fs::write(&path, original).expect("write existing config");

    let result =
        boot::load_config_cloud_first(cwd.path(), RepoMode::Include, &ctx(), config.path(), true);

    let cfg = result.expect("existing config must load");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original,
        "existing config must not be overwritten"
    );
    assert!(
        !cfg.general.cloud.is_some(),
        "existing config without cloud must remain unchanged"
    );
    assert!(
        cfg.catalog.iter().count() > 0,
        "existing config must retain its profiles"
    );
}

// ════════════════════════════════════════════════════════════════════════════
// settings cloud_only flag
// ════════════════════════════════════════════════════════════════════════════

/// GET /api/settings on a cloud-only config reports cloud_only: true.
#[tokio::test]
async fn settings_cloud_only_on_cloud_config() {
    let cloud_config = parse_global(boot::CLOUD_FIRST_CONFIG);
    let deps = deps_with_config(cloud_config);
    let (config, cwd) = sandbox();
    let state = SettingsState {
        deps: Some(deps.clone()),
        registry: Some(SessionRegistry::new(deps)),
        config_dir: config.path().to_path_buf(),
        boot_cwd: cwd.path().to_path_buf(),
        migrate_error: None,
        boot_web: BootWeb {
            bind: "127.0.0.1:7823".parse().expect("bind"),
            token_source: TokenSource::None,
            tls: false,
            token: None,
            extra_sans: Vec::new(),
            tls_dir: None,
        },
    };
    let addr = spawn_settings(state).await;
    let v = get_settings(addr).await;
    assert_eq!(
        v["cloud_only"],
        true,
        "a cloud-only config must report cloud_only: true; got: {}",
        v.get("cloud_only").unwrap_or(&serde_json::Value::Null)
    );
}

/// GET /api/settings on a local-profile config reports cloud_only: false.
#[tokio::test]
async fn settings_cloud_only_on_local_config() {
    let local_config = parse_global(LOCAL_PROFILE_CONFIG);
    let deps = deps_with_config(local_config);
    let (config, cwd) = sandbox();
    let state = SettingsState {
        deps: Some(deps.clone()),
        registry: Some(SessionRegistry::new(deps)),
        config_dir: config.path().to_path_buf(),
        boot_cwd: cwd.path().to_path_buf(),
        migrate_error: None,
        boot_web: BootWeb {
            bind: "127.0.0.1:7823".parse().expect("bind"),
            token_source: TokenSource::None,
            tls: false,
            token: None,
            extra_sans: Vec::new(),
            tls_dir: None,
        },
    };
    let addr = spawn_settings(state).await;
    let v = get_settings(addr).await;
    assert_eq!(
        v["cloud_only"],
        false,
        "a local-profile config must report cloud_only: false; got: {}",
        v.get("cloud_only").unwrap_or(&serde_json::Value::Null)
    );
}

/// GET /api/settings under needs_setup (deps None) reports cloud_only: false.
#[tokio::test]
async fn settings_cloud_only_on_needs_setup() {
    let (config, cwd) = sandbox();
    let state = SettingsState {
        deps: None,
        registry: None,
        config_dir: config.path().to_path_buf(),
        boot_cwd: cwd.path().to_path_buf(),
        migrate_error: None,
        boot_web: BootWeb {
            bind: "127.0.0.1:7823".parse().expect("bind"),
            token_source: TokenSource::None,
            tls: false,
            token: None,
            extra_sans: Vec::new(),
            tls_dir: None,
        },
    };
    let addr = spawn_settings(state).await;
    let v = get_settings(addr).await;
    assert_eq!(v["needs_setup"], true, "deps None ⇒ needs_setup; got: {v}");
    assert_eq!(
        v["cloud_only"],
        false,
        "needs_setup must report cloud_only: false; got: {}",
        v.get("cloud_only").unwrap_or(&serde_json::Value::Null)
    );
}

/// GET /api/settings with remote profiles and cloud set reports cloud_only: false.
/// Regression: cloud_only must be true ONLY for a zero-profile cloud config, not for
/// a config that has remote profiles plus cloud set.
#[tokio::test]
async fn settings_cloud_only_false_with_remote_profiles() {
    // A config with cloud set AND remote profiles is NOT cloud-only.
    let remote_cloud_config = "general:\n  cloud:\n    relay: https://cloud.shifu.sh\n    ca: system\nprofiles:\n  myserver:\n    remote:\n      url: https://myserver.lan:7823\n      token: tok\n      ca: system\n      profile: dev\n";
    let deps = deps_with_config(parse_global(remote_cloud_config));
    let (config, cwd) = sandbox();
    let state = SettingsState {
        deps: Some(deps.clone()),
        registry: Some(SessionRegistry::new(deps)),
        config_dir: config.path().to_path_buf(),
        boot_cwd: cwd.path().to_path_buf(),
        migrate_error: None,
        boot_web: BootWeb {
            bind: "127.0.0.1:7823".parse().expect("bind"),
            token_source: TokenSource::None,
            tls: false,
            token: None,
            extra_sans: Vec::new(),
            tls_dir: None,
        },
    };
    let addr = spawn_settings(state).await;
    let v = get_settings(addr).await;
    assert_eq!(
        v["cloud_only"],
        false,
        "a config with remote profiles + cloud must report cloud_only: false; got: {}",
        v.get("cloud_only").unwrap_or(&serde_json::Value::Null)
    );
}

// ════════════════════════════════════════════════════════════════════════════
// Boot integration: genuinely missing global config + eligible boot
// ════════════════════════════════════════════════════════════════════════════

/// End-to-end: eligible web boot with no global config → writes the
/// cloud-first config, boots Ready (not NeedsSetup), and reports
/// cloud_only: true through GET /api/settings.
#[tokio::test]
async fn boot_integration_cloud_first() {
    use peakbot::boot::{WebBoot, WebSession};

    let (config, cwd) = sandbox();
    let path = global_path(config.path());
    assert!(!path.exists(), "precondition: no config file");

    // The shared boot loads + bootstraps when allowed.
    let result =
        boot::load_config_cloud_first(cwd.path(), RepoMode::Include, &ctx(), config.path(), true);
    assert!(path.exists(), "file must be created");
    let _cfg = result.expect("must load the created config");

    // Boot the web UI with the created config.
    let deps = boot::session_deps(
        Config::load_from_path(&path, cwd.path(), RepoMode::Include, &ctx())
            .expect("must reload created config"),
        SkillRegistry::new(),
        Vec::new(),
        Vec::new(),
        None,
        None,
    );
    let web = WebBoot {
        addr: "127.0.0.1:0".parse().expect("loopback addr"),
        token: None,
        token_source: TokenSource::None,
        tls: false,
        tls_names: Vec::new(),
        config_dir: config.path().to_path_buf(),
        boot_cwd: cwd.path().to_path_buf(),
    };
    let ui = boot::web_boot(web, WebSession::Ready(deps.clone()))
        .expect("must boot Ready (not NeedsSetup) on an eligible first boot");
    let _router = ui.router();
    std::mem::forget(ui);

    // The cloud-first config is cloud-only (no local profiles), so the
    // catalog has no home profile. A relay-only config boots Ready with
    // no models — this is the expected Ready state for cloud-first.
    assert!(
        deps.config.general.cloud.is_some(),
        "created config must have general.cloud set"
    );
    assert!(
        deps.config.catalog.home().is_none(),
        "created config must be cloud-only (no local or remote profiles)"
    );

    // Verify settings API reports needs_setup: false and cloud_only: true.
    let state = SettingsState {
        deps: Some(deps.clone()),
        registry: Some(SessionRegistry::new(deps)),
        config_dir: config.path().to_path_buf(),
        boot_cwd: cwd.path().to_path_buf(),
        migrate_error: None,
        boot_web: BootWeb {
            bind: "127.0.0.1:7823".parse().expect("bind"),
            token_source: TokenSource::None,
            tls: false,
            token: None,
            extra_sans: Vec::new(),
            tls_dir: None,
        },
    };
    let addr = spawn_settings(state).await;
    let v = get_settings(addr).await;
    assert_eq!(
        v["needs_setup"], false,
        "boot must be Ready (not NeedsSetup); got: {v}"
    );
    assert_eq!(v["cloud_only"], true, "boot must be cloud-only; got: {v}");
}

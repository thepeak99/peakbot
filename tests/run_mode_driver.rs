//! Contract tests for the DRIVER / SESSION slice of `peakbot run` (NIGERO
//! plan task T1; T3/T5/T6/T7 turn them green).
//!
//! Written BEFORE the implementation, so the intended RED is a compilation
//! failure on the missing seams — `peakbot::run::{run_one_prompt,
//! TurnEnding}` (`src/run.rs`), `session::SessionStart`,
//! `Session::shutdown`, `UiAction::SendPrompt` — not test syntax, bad
//! constructors or missing imports. Each test names the behaviour it pins,
//! so a future failure reads like a bug report.
//!
//! Coverage (task items 1–4):
//!
//!  1. `UiAction::SendPrompt(String)` bypasses slash classification and
//!     `[img:]`/attachment collection: `/new` reaches the mock model as
//!     literal user text with no attachments.
//!  2. `SessionStart::{Fresh, FreshAt(&Selection), Resume(Uuid)}` — Fresh
//!     and Resume preserve today's behaviour; FreshAt is strict: unknown
//!     profile/agent, a repo file shadowing the selection, nonempty
//!     `subagent_models` and a pin mismatch all ERROR — never a silent
//!     fallback after the reload.
//!  3. `Session::shutdown(self).await` closes the action sender, joins the
//!     run loop and leaves no bg children.
//!  4. `run_one_prompt` + `TurnEnding` — a matching User TurnEnd yields
//!     `Ended(Ok/Error/Stopped)` and nothing else ever settles the driver
//!     (no `is_running`/`is_final` inference): other-convo and Background
//!     events are ignored, `Lagged` continues, `Closed` ⇒ `ChannelClosed`,
//!     the action-send failure ⇒ `NotStarted`, the injected stop future
//!     drives `stop_turn_processes`, `/new` stays literal, and the sender
//!     is BORROWED so shutdown can terminate the loop.
//!
//! `TurnEnding` must derive `Debug + PartialEq` (the assertions compare
//! whole values); `run_one_prompt` takes `&mut broadcast::Receiver<TurnEnd>`
//! so the driver can advance it in its recv loop.
//!
//! Env isolation: `create_session` re-reads the config from DISK for the
//! session cwd, so every session test holds a `SessionHome` guard —
//! otherwise the host's real `~/.config/peakbot/config.yaml` would replace
//! the fixture catalog and the binding assertions would be host-dependent.
//!
//! Harness template: `tests/turn_boundary_persistence.rs::
//! full_turn_events_persist_with_tool_checkpoints`.

#![cfg(test)]

use peakbot::attachments::UploadStore;
use peakbot::config::resolve::Selection;
use peakbot::mock::MockResponse;
use peakbot::notify::{TurnEnd, TurnEndTx, TurnOutcome, TurnSource, turn_end_channel};
use peakbot::run::{TurnEnding, run_one_prompt};
use peakbot::session::SessionStart;
use peakbot::ui::app_state::MessageRole;
use peakbot::{
    AgentRunner, Config, ProviderConfig, ProviderType, ResolvedModel, ShellKind, SkillRegistry,
    StateManager, UiAction,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;
use uuid::Uuid;

// ─────────────────────────────────────────────────────────────────────────────
// Fixtures — session deps (SessionStart / shutdown tests)
// ─────────────────────────────────────────────────────────────────────────────

/// A multi-profile, one-remote catalog for the session tests:
/// `alpha` (first local, two agents), `beta` (second local, one agent),
/// `nas-dev` (remote — unpinnable, never a default).
const SESSION_YAML: &str = r#"
providers:
  - name: ollama
    type: ollama
    models:
      - { name: llama3, alias: local }
general:
  context:
    enabled: false
profiles:
  alpha:
    agents:
      first:
        model: local
      second:
        model: local
  beta:
    agents:
      solo:
        model: local
  nas-dev:
    remote:
      url: https://nas.lan:7823
      token: tok123
      ca: sha256:3f9a0123456789abcdef0123456789abcdef0123456789abcdef0123456789ab
      profile: dev
"#;

/// Shadows the global `alpha`: the repo profile replaces it entirely (no
/// merge), so agent `second` no longer exists in the reloaded catalog.
const SHADOW_REPO_YAML: &str = r#"
profiles:
  alpha:
    agents:
      first:
        model: local
"#;

fn session_config() -> Config {
    Config::parse(
        peakbot::config::resolve::Source {
            path: std::path::Path::new("/global/config.yaml"),
            text: SESSION_YAML,
        },
        None,
        &peakbot::config::resolve::ParseCtx { known_skills: &[] },
    )
    .expect("the session fixture config must parse")
}

/// Builds the SessionDeps the SessionStart/shutdown tests need.
fn session_deps(
    storage: Option<Arc<dyn peakbot::ConversationStorage>>,
    pin: Option<&str>,
) -> peakbot::SessionDeps {
    peakbot::SessionDeps {
        config: Arc::new(session_config()),
        skills: SkillRegistry::default(),
        mcp_handles: Arc::new(Vec::new()),
        boot_notices: std::sync::Mutex::new(Vec::new()),
        shell_kind: None,
        storage,
        profile_pin: pin.map(str::to_string),
        uploads: empty_uploads(),
        turn_ends: turn_end_channel(),
    }
}

fn empty_uploads() -> UploadStore {
    UploadStore::new(
        tempfile::tempdir().expect("uploads tempdir").keep(),
        peakbot::config::UploadsConfig::default(),
    )
}

fn selection(profile: &str, agent: &str) -> Selection {
    Selection {
        profile: profile.to_string(),
        agent: agent.to_string(),
        subagent_models: Default::default(),
    }
}

// ── env isolation (same pattern as tests/config_v2_boot.rs) ─────────────────

static ENV_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

/// `create_session` re-reads the config from DISK for the session cwd. This
/// guard points `XDG_CONFIG_HOME` at a tempdir so the reload is deterministic
/// on every host; `SessionHome::shadowed` additionally moves the process cwd
/// into a tree whose `.peakbot/config.yaml` shadows a global profile. Env and
/// cwd are process-global, so the guard holds a file-local lock (the
/// concurrent tests in this file are unaffected: their own empty XDG makes
/// the reload short-circuit on the missing global file).
struct SessionHome {
    _xdg: tempfile::TempDir,
    prev_xdg: Option<String>,
    _cwd: Option<tempfile::TempDir>,
    prev_cwd: Option<std::path::PathBuf>,
    // Declared last: field drop order is declaration order, so the env is
    // restored BEFORE the lock is released.
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl SessionHome {
    /// `XDG_CONFIG_HOME` over an EMPTY tempdir: the session reload finds no
    /// global file and keeps the in-memory boot fixture — host-independent.
    fn empty() -> Self {
        let (lock, xdg) = Self::acquire();
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        unsafe { std::env::set_var("XDG_CONFIG_HOME", xdg.path()) };
        Self {
            _xdg: xdg,
            prev_xdg,
            _cwd: None,
            prev_cwd: None,
            _lock: lock,
        }
    }

    /// As [`SessionHome::empty`], but also writes `global_yaml` as the global
    /// config file, writes `repo_yaml` as `<cwd>/.peakbot/config.yaml`, and
    /// moves the process cwd into that tree. A fresh session then reloads
    /// global+repo: the repo profile with the same name REPLACES the global
    /// one entirely — a shadowed agent must fail `FreshAt`, not fall back.
    fn shadowed(global_yaml: &str, repo_yaml: &str) -> Self {
        let (lock, xdg) = Self::acquire();
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        unsafe { std::env::set_var("XDG_CONFIG_HOME", xdg.path()) };

        let cwd = tempfile::tempdir().expect("cwd tempdir");
        let prev_cwd = std::env::current_dir().ok();

        let peakbot_dir = xdg.path().join("peakbot");
        std::fs::create_dir_all(&peakbot_dir).expect("create peakbot config dir");
        std::fs::write(peakbot_dir.join("config.yaml"), global_yaml)
            .expect("write the global config file");
        let repo_dir = cwd.path().join(".peakbot");
        std::fs::create_dir_all(&repo_dir).expect("create repo config dir");
        std::fs::write(repo_dir.join("config.yaml"), repo_yaml)
            .expect("write the repo config file");
        std::env::set_current_dir(cwd.path()).expect("enter the shadow cwd");

        Self {
            _xdg: xdg,
            prev_xdg,
            _cwd: Some(cwd),
            prev_cwd,
            _lock: lock,
        }
    }

    fn acquire() -> (std::sync::MutexGuard<'static, ()>, tempfile::TempDir) {
        let lock = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let xdg = tempfile::tempdir().expect("xdg tempdir");
        (lock, xdg)
    }
}

impl Drop for SessionHome {
    fn drop(&mut self) {
        if let Some(path) = &self.prev_cwd {
            let _ = std::env::set_current_dir(path);
        }
        match &self.prev_xdg {
            Some(value) => unsafe { std::env::set_var("XDG_CONFIG_HOME", value) },
            None => unsafe { std::env::remove_var("XDG_CONFIG_HOME") },
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// §5.2(3) — SessionStart: Fresh / FreshAt / Resume
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn session_start_fresh_binds_first_local_profile_first_agent() {
    let _home = SessionHome::empty();
    let deps = session_deps(None, None);
    let session = peakbot::create_session(&deps, SessionStart::Fresh).expect("session builds");
    let bound = session.state_manager.get_state().selection;
    assert_eq!(bound.profile, "alpha");
    assert_eq!(bound.agent, "first");
    assert_eq!(session.model_alias, "local");
}

#[tokio::test(flavor = "multi_thread")]
async fn session_start_fresh_mints_a_new_conversation_id() {
    // Fresh never adopts: even with a saved conversation on disk, a fresh
    // run mints its own id (fresh runs share no selection or resume state).
    let _home = SessionHome::empty();
    let storage: Arc<dyn peakbot::ConversationStorage> =
        Arc::new(peakbot::storage::InMemoryStorage::default());
    let conv = peakbot::Conversation::new(
        "saved".to_string(),
        "ollama".to_string(),
        "llama3".to_string(),
        "/tmp".to_string(),
    );
    let saved_id = conv.id;
    storage.save(&conv).expect("seed");

    let deps = session_deps(Some(storage), None);
    let session = peakbot::create_session(&deps, SessionStart::Fresh).expect("fresh builds");
    assert_ne!(session.conversation_id, saved_id, "Fresh mints a new id");
}

#[tokio::test(flavor = "multi_thread")]
async fn session_start_fresh_at_binds_the_requested_selection() {
    let _home = SessionHome::empty();
    let deps = session_deps(None, None);
    let session = peakbot::create_session(&deps, SessionStart::FreshAt(&selection("beta", "solo")))
        .expect("FreshAt(beta, solo) resolves");
    let bound = session.state_manager.get_state().selection;
    assert_eq!(bound.profile, "beta");
    assert_eq!(bound.agent, "solo");
}

#[tokio::test(flavor = "multi_thread")]
async fn session_start_fresh_at_errors_on_unknown_profile_instead_of_falling_back() {
    // Strict: an unknown profile after the config reload is a hard error,
    // never a silent fallback to the default.
    let _home = SessionHome::empty();
    let deps = session_deps(None, None);
    let err = peakbot::create_session(&deps, SessionStart::FreshAt(&selection("ghost", "first")))
        .err()
        .expect("an unknown profile must fail the session build");
    assert!(
        err.to_string().contains("ghost"),
        "the error names the offending profile; got: {err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn session_start_fresh_at_errors_on_unknown_agent_instead_of_falling_back() {
    let _home = SessionHome::empty();
    let deps = session_deps(None, None);
    let err = peakbot::create_session(&deps, SessionStart::FreshAt(&selection("alpha", "ghost")))
        .err()
        .expect("an unknown agent must fail the session build");
    assert!(
        err.to_string().contains("ghost"),
        "the error names the offending agent; got: {err}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn session_start_fresh_at_errors_when_a_repo_file_shadows_the_selection() {
    // A repo `.peakbot/config.yaml` profile with the same name REPLACES the
    // global one entirely (no merge): alpha loses agent `second` in the
    // reloaded catalog, so FreshAt(alpha, second) must ERROR — never
    // silently fall back to alpha/first. The surviving agent still resolves.
    let _home = SessionHome::shadowed(SESSION_YAML, SHADOW_REPO_YAML);
    let deps = session_deps(None, None);

    let err = peakbot::create_session(&deps, SessionStart::FreshAt(&selection("alpha", "second")))
        .err()
        .expect("the shadowed-away agent must fail the session build");
    assert!(
        err.to_string().contains("second"),
        "the error names the shadowed agent; got: {err}"
    );

    let session =
        peakbot::create_session(&deps, SessionStart::FreshAt(&selection("alpha", "first")))
            .expect("the surviving agent resolves");
    assert_eq!(session.state_manager.get_state().selection.agent, "first");
}

#[tokio::test(flavor = "multi_thread")]
async fn session_start_fresh_at_rejects_nonempty_subagent_models() {
    // A run is fresh: UI-only subagent overrides never ride along.
    let _home = SessionHome::empty();
    let deps = session_deps(None, None);
    let mut sel = selection("beta", "solo");
    sel.subagent_models
        .insert("scout".to_string(), "local".to_string());
    assert!(
        peakbot::create_session(&deps, SessionStart::FreshAt(&sel)).is_err(),
        "a non-empty subagent_models map must be refused"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn session_start_fresh_at_enforces_and_matches_the_boot_pin() {
    let _home = SessionHome::empty();

    // Pin beta; FreshAt(beta, …) is accepted, FreshAt(alpha, …) contradicts
    // the pin and is refused.
    let deps = session_deps(None, Some("beta"));
    peakbot::create_session(&deps, SessionStart::FreshAt(&selection("beta", "solo")))
        .expect("pin-matching FreshAt must build");

    let deps = session_deps(None, Some("beta"));
    assert!(
        peakbot::create_session(&deps, SessionStart::FreshAt(&selection("alpha", "first")))
            .is_err(),
        "a selection contradicting the boot pin must be refused"
    );

    // A pin naming a remote profile is refused too (existing pin rule).
    let deps = session_deps(None, Some("nas-dev"));
    assert!(
        peakbot::create_session(&deps, SessionStart::FreshAt(&selection("nas-dev", "solo")))
            .is_err(),
        "a remote pin must be refused"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn session_start_resume_adopts_saved_conversation_and_selection() {
    // Resume behaviour is unchanged: the saved conversation id is adopted,
    // its rows load, and its saved (profile, agent) re-binds the session.
    let _home = SessionHome::empty();
    let storage: Arc<dyn peakbot::ConversationStorage> =
        Arc::new(peakbot::storage::InMemoryStorage::default());
    let saved_cwd = tempfile::tempdir().expect("saved cwd");
    let mut conv = peakbot::Conversation::new(
        "saved".to_string(),
        "ollama".to_string(),
        "llama3".to_string(),
        saved_cwd.path().display().to_string(),
    );
    conv.profile = Some("beta".to_string());
    conv.agent = Some("solo".to_string());
    conv.add_user_message("remember me".to_string());
    let saved_id = conv.id;
    storage.save(&conv).expect("seed the saved conversation");

    let deps = session_deps(Some(storage), None);
    let session =
        peakbot::create_session(&deps, SessionStart::Resume(saved_id)).expect("resume builds");
    assert_eq!(session.conversation_id, saved_id, "the saved id is adopted");
    let bound = session.state_manager.get_state().selection;
    assert_eq!(bound.profile, "beta");
    assert_eq!(bound.agent, "solo");
    assert!(
        session
            .state_manager
            .get_state()
            .chat
            .messages
            .iter()
            .any(|m| m.role == MessageRole::User && m.content == "remember me"),
        "the resumed conversation's rows are loaded"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// §5.2(4) — Session::shutdown determinism
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
async fn session_shutdown_closes_action_channel_and_kills_bg_children() {
    let _home = SessionHome::empty();
    let deps = session_deps(None, None);
    let session = peakbot::create_session(&deps, SessionStart::Fresh).expect("session builds");
    let sm = session.state_manager.clone();

    // A real bg child to kill on teardown.
    let (notify_tx, _notify_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    sm.attach_bg_notify(notify_tx);
    let entry = sm
        .start_bg(peakbot::bg_processes::StartParams {
            command: "sleep 30".to_string(),
            capture_cap: 64,
            cwd: None,
            label: Some("t1-shutdown".to_string()),
            cooldown: Duration::ZERO,
            env: None,
            shell: ShellKind::detect().expect("host test env has a shell"),
        })
        .expect("the bg child spawns");
    assert_eq!(sm.bg_running_count(), 1, "the bg child is running");

    // shutdown consumes the session: closes the action sender, joins the
    // run loop, kills the session's PTY children. Bounded by a timeout —
    // a non-deterministic shutdown hangs the test instead.
    let outcome = tokio::time::timeout(Duration::from_secs(10), session.shutdown()).await;
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("shutdown reported an error: {e}"),
        Err(_) => panic!("shutdown did not complete within 10s"),
    }

    assert_eq!(
        sm.bg_running_count(),
        0,
        "shutdown must kill the session's bg children (pid {})",
        entry.pid
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// §5.3 — the run_one_prompt driver over a mocked run_loop
// ─────────────────────────────────────────────────────────────────────────────

/// Mock-backed driver fixture: the real `AgentRunner::run_loop` over a
/// `MockCompletionModel` (harness template:
/// `tests/turn_boundary_persistence.rs::full_turn_events_persist_with_tool_checkpoints`).
struct DriverFixture {
    sm: Arc<StateManager>,
    model: peakbot::mock::MockCompletionModel,
    action_tx: UnboundedSender<UiAction>,
    run_handle: tokio::task::JoinHandle<()>,
    turn_tx: TurnEndTx,
    turn_rx: tokio::sync::broadcast::Receiver<TurnEnd>,
    convo: Uuid,
}

const DRIVER_CONFIG_YAML: &str = r#"
providers:
  - name: openrouter
    type: openrouter
    api_key: sk-test
    models:
      - { name: anthropic/claude-3.7-sonnet, alias: sonnet }
general:
  context:
    enabled: false
profiles:
  dev:
    agents:
      solo:
        model: sonnet
"#;

impl DriverFixture {
    fn build() -> Self {
        let storage: Arc<dyn peakbot::ConversationStorage> =
            Arc::new(peakbot::storage::InMemoryStorage::default());
        let turn_tx = turn_end_channel();
        let turn_rx = turn_tx.subscribe();
        let uploads = empty_uploads();
        let sm = StateManager::new_arc_for_session(Some(storage), uploads, Some(turn_tx.clone()));
        sm.create_conversation(
            "Test".to_string(),
            "mock".to_string(),
            "mock-model".to_string(),
            "/tmp".to_string(),
        );
        let convo = sm.get_current_conversation_id().expect("seed conversation");

        let config = Arc::new(
            Config::parse(
                peakbot::config::resolve::Source {
                    path: std::path::Path::new("/global/config.yaml"),
                    text: DRIVER_CONFIG_YAML,
                },
                None,
                &peakbot::config::resolve::ParseCtx { known_skills: &[] },
            )
            .expect("fixture config must parse"),
        );
        let resolved = ResolvedModel {
            alias: "mock".to_string(),
            model_name: "mock-model".to_string(),
            provider_name: "mock".to_string(),
            provider_kind: ProviderType::OpenRouter,
            provider_config: ProviderConfig::default(),
            context_size: 100_000,
        };

        let (agent, info, events, hook, model) =
            peakbot::create_mock_agent("test prompt", 10, sm.clone()).expect("mock agent builds");
        let mut runner = AgentRunner::new(
            agent,
            config,
            info,
            SkillRegistry::default(),
            Some(events),
            Some(sm.clone()),
            hook,
            &resolved,
        )
        .expect("runner builds");
        let (action_tx, action_rx) = tokio::sync::mpsc::unbounded_channel::<UiAction>();
        let run_handle = tokio::spawn(async move { runner.run_loop(action_rx).await });
        Self {
            sm,
            model,
            action_tx,
            run_handle,
            turn_tx,
            turn_rx,
            convo,
        }
    }

    /// Drive exactly as production does: send the prompt, watch the
    /// turn-end feed, race the stop future. `&mut self` — the receiver is
    /// advanced in place by the driver, mirroring its `&mut Receiver`
    /// parameter.
    async fn drive(
        &mut self,
        prompt: &str,
        stop: impl std::future::Future<Output = ()>,
    ) -> TurnEnding {
        run_one_prompt(
            &self.sm,
            &self.action_tx,
            &mut self.turn_rx,
            self.convo,
            prompt.to_string(),
            stop,
        )
        .await
    }
}

fn noise_event(convo: Uuid, outcome: TurnOutcome, source: TurnSource) -> TurnEnd {
    TurnEnd {
        convo,
        title: None,
        outcome,
        source,
        ts: 0,
    }
}

/// The text of the last User message in a recorded request.
fn last_user_text(request: &peakbot::mock::completion_model::RecordedRequest) -> Option<String> {
    use rig_core::completion::message::{Message, UserContent};
    match request.chat_history.last()? {
        Message::User { content } => {
            let mut text = String::new();
            for part in content.iter() {
                if let UserContent::Text(t) = part {
                    text.push_str(&t.text);
                }
            }
            Some(text)
        }
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_returns_ended_ok_on_matching_user_turn_end() {
    // The driver settles on the matching User TurnEnd ONLY — never on
    // `is_running`/`is_final` inference (the flag flips before the event;
    // this test would still pass if it guessed, but the Error/Stopped/
    // ChannelClosed siblings prove the outcome comes from the event).
    let mut f = DriverFixture::build();
    f.model
        .add_response(MockResponse::text("All ports enumerated."));
    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        f.drive("do the thing", std::future::pending()),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::Ended(TurnOutcome::Ok));
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_returns_ended_error_on_failed_turn() {
    // A PERMANENT provider error (no 429/5xx/overloaded marker — retries
    // must not mask the outcome). An is_running-style inference could only
    // ever say "finished"; the event says Error.
    let mut f = DriverFixture::build();
    f.model
        .add_response(MockResponse::error("boom — the provider said no"));
    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        f.drive("do the thing", std::future::pending()),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::Ended(TurnOutcome::Error));
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_stop_future_cancels_turn_and_returns_ended_stopped() {
    // The model hangs; the stop future fires once that completion is in
    // flight. The driver calls stop_turn_processes once (cancelling the token
    // and dropping the in-flight completion), keeps waiting for the TurnEnd,
    // and reports Stopped.
    let mut f = DriverFixture::build();
    let dropped = Arc::new(AtomicBool::new(false));
    f.model.arm_hang(dropped.clone());
    let model = f.model.clone();
    let stop = async move {
        while model.hang_armed() {
            tokio::task::yield_now().await;
        }
    };

    let ending = tokio::time::timeout(Duration::from_secs(15), f.drive("a very slow job", stop))
        .await
        .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::Ended(TurnOutcome::Stopped));
    assert!(
        f.sm.turn_cancel_token().is_cancelled(),
        "the stop future must have driven stop_turn_processes"
    );
    assert!(
        dropped.load(Ordering::SeqCst),
        "the in-flight model call must be dropped by the cancellation"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_stop_armed_before_the_turn_starts_is_not_lost() {
    // A stop armed before `begin_turn` re-mints the turn token must still stop
    // the turn — it either prevents the completion or drops it, never runs
    // the armed hang to completion.
    let mut f = DriverFixture::build();
    let dropped = Arc::new(AtomicBool::new(false));
    f.model.arm_hang(dropped);

    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        f.drive("a very slow job", std::future::ready(())),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::Ended(TurnOutcome::Stopped));
    assert!(
        f.sm.turn_cancel_token().is_cancelled(),
        "the stop future must have driven stop_turn_processes"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_send_prompt_delivers_slash_text_verbatim_without_attachments() {
    // SendPrompt bypasses slash classification: `/new` is user text, not
    // the /new command — the model is called with it verbatim and the
    // turn completes Ok.
    let mut f = DriverFixture::build();
    f.model.add_response(MockResponse::text("Done."));
    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        f.drive("/new", std::future::pending()),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::Ended(TurnOutcome::Ok));

    let requests = f.model.get_recorded_requests();
    let request = requests
        .last()
        .expect("SendPrompt must reach the model as a real request");
    let text = last_user_text(request);
    assert_eq!(
        text.as_deref(),
        Some("/new"),
        "the prompt reaches the model verbatim, unclassified"
    );

    // No attachments: the user message carries Text parts only — an Image
    // part would mean SendPrompt collected attachments it has no field for.
    use rig_core::completion::message::{Message, UserContent};
    let last = request.chat_history.last().expect("a last message");
    assert!(
        matches!(last, Message::User { content } if content
            .iter()
            .all(|part| matches!(part, UserContent::Text(_)))),
        "SendPrompt carries no attachments; got: {last:?}"
    );

    // The transcript carries it as a normal user row, and the model's
    // reply follows — proof it was a turn, not a command.
    let state = f.sm.get_state();
    assert!(
        state
            .chat
            .messages
            .iter()
            .any(|m| m.role == MessageRole::User && m.content == "/new"),
        "the literal prompt is a user row in the transcript"
    );
    assert!(
        state
            .chat
            .messages
            .iter()
            .any(|m| m.role == MessageRole::Agent && m.content == "Done."),
        "the turn completed with the model's reply"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_settles_only_after_full_tool_roundtrip() {
    // The turn spans a tool call, its result, a follow-up prose row and a
    // final reply — but only ONE TurnEnd exists, at the very end. The
    // driver must not settle on any intermediate state (is_running stays
    // true throughout); it returns Ended(Ok) after the round trip.
    let mut f = DriverFixture::build();
    f.model.add_response(MockResponse::tool_call_with_follow_up(
        "think",
        serde_json::json!({"thought": "thinking about this..."}),
        "Let me think about that.",
    ));
    f.model.add_response(MockResponse::text("Done."));
    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        f.drive("do the thing", std::future::pending()),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::Ended(TurnOutcome::Ok));

    let requests = f.model.get_recorded_requests();
    assert_eq!(
        requests.len(),
        2,
        "the tool round trip must have run (tool call, then the final reply) before the turn ended"
    );
    let state = f.sm.get_state();
    assert!(
        state
            .chat
            .messages
            .iter()
            .any(|m| m.role == MessageRole::Agent && m.content == "Done."),
        "the final reply follows the tool round trip"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_ignores_other_convo_and_background_turn_end_events() {
    // Only a TurnEnd for THIS conversation with a USER source settles the
    // driver. Pre-seeded noise: another conversation's User event and this
    // conversation's Background event, both carrying a distinguishing
    // Stopped outcome — if either settles the driver, the assert below
    // catches it.
    let mut f = DriverFixture::build();
    f.model.add_response(MockResponse::text("Done."));
    f.turn_tx
        .send(noise_event(
            Uuid::new_v4(),
            TurnOutcome::Stopped,
            TurnSource::User,
        ))
        .expect("a subscriber exists");
    f.turn_tx
        .send(noise_event(
            f.convo,
            TurnOutcome::Stopped,
            TurnSource::Background,
        ))
        .expect("a subscriber exists");

    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        f.drive("do the thing", std::future::pending()),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(
        ending,
        TurnEnding::Ended(TurnOutcome::Ok),
        "the noise events (other convo / background source) must be skipped"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_continues_after_lagged_channel() {
    // The broadcast capacity is 64; 71 sends leave the driver's receiver
    // Lagged. The driver must continue on Lagged and still settle on the
    // real matching event.
    let mut f = DriverFixture::build();
    f.model.add_response(MockResponse::text("Done."));
    for _ in 0..70 {
        f.turn_tx
            .send(noise_event(
                Uuid::new_v4(),
                TurnOutcome::Ok,
                TurnSource::User,
            ))
            .expect("a subscriber exists");
    }
    f.turn_tx
        .send(noise_event(f.convo, TurnOutcome::Ok, TurnSource::User))
        .expect("a subscriber exists");

    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        f.drive("do the thing", std::future::pending()),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::Ended(TurnOutcome::Ok));
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_returns_channel_closed_when_turn_feed_closes() {
    // Every sender gone before the driver starts ⇒ recv() is Closed ⇒
    // TurnEnding::ChannelClosed (never a hang, never an inference from
    // is_running: the feed closed WITHOUT a matching event, and the driver
    // says so instead of guessing an outcome).
    let turn_tx = turn_end_channel();
    let mut turn_rx = turn_tx.subscribe();
    drop(turn_tx);
    let sm = StateManager::new_arc_for_session(None, empty_uploads(), None);
    let (action_tx, action_rx) = tokio::sync::mpsc::unbounded_channel::<UiAction>();
    let _keep_receiver_alive = action_rx;
    let convo = Uuid::new_v4();

    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        run_one_prompt(
            &sm,
            &action_tx,
            &mut turn_rx,
            convo,
            "do the thing".to_string(),
            std::future::pending(),
        ),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::ChannelClosed);
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_returns_not_started_when_action_send_fails() {
    // No receiver on the action channel ⇒ the SendPrompt send fails ⇒
    // NotStarted (the prompt never became a turn). The turn feed stays
    // open (sender bound) so Closed-vs-NotStarted cannot race.
    let (action_tx, action_rx) = tokio::sync::mpsc::unbounded_channel::<UiAction>();
    drop(action_rx);
    let turn_tx = turn_end_channel();
    let mut turn_rx = turn_tx.subscribe();
    let sm = StateManager::new_arc_for_session(None, empty_uploads(), None);

    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        run_one_prompt(
            &sm,
            &action_tx,
            &mut turn_rx,
            Uuid::new_v4(),
            "do the thing".to_string(),
            std::future::pending(),
        ),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::NotStarted);
}

#[tokio::test(flavor = "multi_thread")]
async fn driver_keeps_no_action_sender_clone_after_returning() {
    // After run_one_prompt returns, NO sender clone survives: the event
    // loop observes the closed channel and exits on its own. A leaked
    // clone (the sender must be BORROWED, not owned) would wedge the loop
    // and time out this join.
    let mut f = DriverFixture::build();
    f.model.add_response(MockResponse::text("Done."));
    let ending = tokio::time::timeout(
        Duration::from_secs(15),
        f.drive("do the thing", std::future::pending()),
    )
    .await
    .expect("the driver must settle within 15s");
    assert_eq!(ending, TurnEnding::Ended(TurnOutcome::Ok));

    drop(f.action_tx); // the driver's clone is already gone by now
    let joined = tokio::time::timeout(Duration::from_secs(5), &mut f.run_handle)
        .await
        .expect("the run loop must exit once every sender is gone");
    joined.expect("the run loop task returns cleanly");
}

//! Turn-end push forwarder — RED contract tests (the opt-in turn-end push).
//!
//! User requirement: *"do the turn end forwarder, only servers with enabled
//! push, for privacy and bandwidth."* Explicit per-server opt-in, default
//! OFF. Off ⇒ zero turn-timing requests to the relay. On ⇒ every real turn
//! end (ok/error/stopped; user/background) triggers one bounded nonblocking
//! empty-body `POST /push/notify`; slash commands excluded by the existing
//! publisher. Active cloud session only. 5 s, no retry, no content/secrets,
//! failures never delay/fail turns. No queue/replay/receipts/persistent
//! socket/UI/rich payload.
//!
//! **RED today by compile error** — the three new seams do not exist yet,
//! exactly like `cloud_push_tests.rs` was before its implementation PR:
//! - `peakbot::cloud::config::CloudDef` has no `push: bool` field
//!   (default-false opt-in) — config tests below read `.push`;
//! - `peakbot::boot::spawn_push_forwarder` does not exist — the spawn gate
//!   tests call it;
//! - `CloudHandle::push_notify` does not exist — the wire/auth/timeout/
//!   gate tests call it.
//!
//! Seams under test (PM criteria + Architect's locked design):
//! - `CloudDef.push` — `#[serde(default)] bool`, NO `CloudConfig.push`, no
//!   Settings UI; `general.cloud` stays boot-only, so the boot-only diff
//!   entry stays `general.cloud` (no new key).
//! - ALWAYS-CHANNEL — the turn-end channel exists independently of
//!   `general.notifications.enabled` (the SSE feed's 404 gate is the config,
//!   not the channel): pinned in `src/boot.rs` and
//!   `src/ui/web/notify.rs::disabled_returns_404`.
//! - `CloudHandle::push_notify()` — takes NO TurnEnd argument (content
//!   cannot cross the boundary), reuses the private `push_bearer`
//!   Active + stored-session-token gate, `POST {origin}/push/notify` with
//!   `Bearer`, zero-byte body, whole-send 5 s timeout, any 2xx, NO retry,
//!   errors that leak neither the bearer nor any content.
//! - `boot::spawn_push_forwarder(config, &turn_ends, Option<&CloudHandle>)`
//!   — `Some` only when `general.cloud.push` is true AND a handle exists;
//!   exactly ONE detached sequential consumer task (no per-event tasks),
//!   buffering only on the existing capacity-64 broadcast.
//!
//! Test → contract map:
//!   cloud_push_omitted_defaults_to_false                     default OFF
//!   cloud_push_true_parses                                   opt-in parses
//!   cloud_push_wrong_type_is_rejected_at_general_cloud_push  type error, keyed
//!   cloud_unknown_key_inside_block_is_still_rejected         deny_unknown_fields survives
//!   boot_only_diff_for_push_is_still_general_cloud           boot-only entry unchanged
//!   spawn_gate_requires_push_true_and_a_handle               Some iff push ∧ handle
//!   push_off_forwards_nothing_on_turn_end                    OFF ⇒ zero requests
//!   notifications_disabled_plus_push_on_still_forwards_one_notify  independence
//!   push_notify_posts_empty_body_with_bearer_to_push_notify  wire: POST/path/Bearer/0 bytes
//!   push_notify_accepts_any_2xx_status                       any 2xx = success
//!   push_notify_429_errors_once_without_retry                error + no retry
//!   push_notify_500_errors_without_leaking_the_bearer        no secret leak
//!   push_notify_logged_out_errors_and_hits_nothing           Active gate
//!   push_notify_pending_errors_and_hits_nothing              Active gate
//!   push_notify_connecting_errors_and_hits_nothing           Active gate
//!   push_notify_active_without_stored_token_errors_and_hits_nothing  SeedStore gate
//!   push_notify_held_relay_times_out_at_five_seconds         5 s budget
//!   every_real_turn_end_is_forwarded_user_and_background_all_outcomes  publisher coverage
//!   end_turn_without_an_open_turn_forwards_nothing           slash-command backstop
//!   consumer_is_sequential_a_second_notify_waits_for_the_first  one sequential task
//!   lagged_consumer_recovers_and_the_task_survives           lag ⇒ debug, continue
//!   forwarder_task_exits_when_every_sender_drops             Closed ⇒ return
//!   failed_request_does_not_stop_later_events                failure never fatal
//!   held_notify_does_not_block_end_turn                      never delays turns

#[path = "cloud_common/mod.rs"]
mod cloud_common;

use cloud_common::fake_relay::FakeRelay;
use cloud_common::rig::{self, Dev};
use peakbot::boot::{session_deps, spawn_push_forwarder};
use peakbot::cloud::{CloudError, CloudState, CloudStateKind, SeedStore};
use peakbot::config::errors::{ConfigErrors, ConfigFileKind, PathSeg};
use peakbot::config::resolve::{Config, ParseCtx, Source, boot_only_diff};
use peakbot::notify::{TurnOutcome, TurnSource, turn_end_channel};
use peakbot::session::{Session, SessionDeps, create_session};
use peakbot::skills::SkillRegistry;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

const WAIT: Duration = Duration::from_secs(20);

// ── fixtures ─────────────────────────────────────────────────────────────────

fn parse_ctx() -> ParseCtx<'static> {
    ParseCtx { known_skills: &[] }
}

fn parse_global(text: &str) -> Config {
    Config::parse(
        Source {
            path: Path::new("/global/config.yaml"),
            text,
        },
        None,
        &parse_ctx(),
    )
    .expect("config must parse")
}

fn key(s: &str) -> PathSeg {
    PathSeg::Key(s.to_string())
}

/// A full host config: one offline Ollama model + one profile/agent — the
/// cheapest boot that works offline (the fixture shape of
/// `session::test_support::test_deps`) — with the `notifications` and
/// `cloud` blocks parameterised. `cloud` is the block's YAML body, lines
/// indented four spaces (`    relay: …`), or `None` for no block at all.
fn fixture(notifications: Option<bool>, cloud: Option<&str>) -> Config {
    let mut text = String::from(
        "providers:\n  - name: ollama\n    type: ollama\n    models:\n      - { name: llama3, alias: local }\n",
    );
    text.push_str(
        "general:\n  context:\n    enabled: false\n  conversation:\n    auto_save: false\n",
    );
    if let Some(e) = notifications {
        text.push_str(&format!("  notifications:\n    enabled: {e}\n"));
    }
    if let Some(c) = cloud {
        text.push_str("  cloud:\n");
        text.push_str(c);
        text.push('\n');
    }
    text.push_str("profiles:\n  dev:\n    agents:\n      team:\n        model: local\n");
    parse_global(&text)
}

/// A minimal relay-only config (zero profiles is valid iff `general.cloud`
/// is set) for the pure-config tests.
fn cloud_only(cloud_yaml: &str) -> Config {
    parse_global(&format!("general:\n  cloud:\n{cloud_yaml}"))
}

/// The `general.cloud` body for a fake-relay origin, with `push` optional.
fn cloud_block(origin: &str, push: Option<bool>) -> String {
    let mut s = format!("    relay: {origin}\n");
    if let Some(p) = push {
        s.push_str(&format!("    push: {p}\n"));
    }
    s
}

/// Deps through the REAL boot path (`boot::session_deps`) — the always-
/// channel contract is boot's, so tests must not hand-roll it.
fn deps_for(config: Config) -> Arc<SessionDeps> {
    session_deps(
        config,
        SkillRegistry::default(),
        Vec::new(),
        Vec::new(),
        None,
        None,
    )
}

// ── device harness (mirrors cloud_push_tests.rs) ─────────────────────────────

/// Spawn a device, log it in, genesis on the empty account → `Active`.
/// The forwarder's `push_notify` only reaches the relay from `Active`, so
/// every forwarder/wire test needs a real Active `CloudHandle`.
async fn active_device(n: u8, name: &str) -> (FakeRelay, Dev) {
    let fake = FakeRelay::spawn().await;
    let dev = rig::spawn_device(n, name, &fake, None);
    let h = dev.handle.clone();
    let fk = fake.clone();
    h.login(move |url| {
        tokio::spawn(async move { rig::drive_login(&fk, url).await });
    })
    .await
    .expect("login");
    let rx = dev.handle.state();
    rig::wait_state(rx.clone(), |s| matches!(s, CloudState::Pending { .. })).await;
    dev.handle
        .genesis()
        .await
        .expect("genesis on an empty account");
    let s = rig::wait_state(rx, |s| matches!(s, CloudState::Active { .. })).await;
    assert!(
        matches!(s, CloudState::Active { .. }),
        "device is Active, got {s:?}"
    );
    (fake, dev)
}

/// The stored session token as a plain string (the Bearer the relay must
/// receive verbatim).
fn stored_bearer(dev: &Dev) -> String {
    dev.store
        .load_token()
        .expect("store readable")
        .expect("login stored a session token")
        .as_str()
        .to_string()
}

// ── forwarder harness ────────────────────────────────────────────────────────

/// The full forwarder fixture: an Active device, a push-on config, the ONE
/// spawned consumer task, and a real session to emit turn ends through
/// (`StateManager::end_turn` — the existing publisher, sole event source).
struct Fwd {
    fake: FakeRelay,
    fwd: JoinHandle<()>,
    session: Session,
}

async fn forwarder(n: u8, name: &str) -> Fwd {
    let (fake, dev) = active_device(n, name).await;
    let config = fixture(Some(true), Some(&cloud_block(&fake.origin(), Some(true))));
    let deps = deps_for(config);
    // ALWAYS-CHANNEL: boot builds the channel for every notification setting.
    let turn_ends = deps
        .turn_ends
        .clone()
        .expect("boot builds the channel (always-channel design)");
    let fwd = spawn_push_forwarder(&deps.config, &turn_ends, Some(&dev.handle))
        .expect("push: true + handle ⇒ the consumer task");
    let session = create_session(&deps, None).expect("create_session");
    Fwd { fake, fwd, session }
}

/// Open + close one real turn — the publisher path every forwarder test
/// emits through.
fn end_one_turn(session: &Session, source: TurnSource, outcome: TurnOutcome) {
    session.state_manager.begin_turn(source);
    session.state_manager.end_turn(outcome);
}

// ── observation helpers ──────────────────────────────────────────────────────

/// Condition-wait (never arbitrary sleeps): fail loudly after 20 s.
async fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ok() {
        assert!(Instant::now() < deadline, "{what}: not met within {WAIT:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Release a held `/push/notify` until `want_hits` have arrived. The relay
/// parks handlers while `notify_hold` is set, and `release_notify` wakes only
/// the waiters parked RIGHT NOW — so the release is polled to defeat the
/// record-then-park race (deterministic stepping, no guessing sleeps).
async fn release_until(fake: &FakeRelay, want_hits: usize) {
    let deadline = Instant::now() + WAIT;
    while fake.notify_hits() < want_hits {
        fake.release_notify();
        assert!(
            Instant::now() < deadline,
            "held /push/notify never reached {want_hits} arrivals"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ── config: the per-server opt-in ────────────────────────────────────────────

#[test]
fn cloud_push_omitted_defaults_to_false() {
    let cfg = cloud_only("    relay: http://127.0.0.1:7823\n");
    let cloud = cfg.general.cloud.expect("cloud block parsed");
    assert!(
        !cloud.push,
        "omitted push ⇒ default false — the opt-in is explicit, per server"
    );
}

#[test]
fn cloud_push_true_parses() {
    let cfg = cloud_only("    relay: http://127.0.0.1:7823\n    push: true\n");
    assert!(
        cfg.general.cloud.expect("cloud block").push,
        "push: true is the opt-in"
    );
}

#[test]
fn cloud_push_wrong_type_is_rejected_at_general_cloud_push() {
    let text = "general:\n  cloud:\n    relay: http://127.0.0.1:7823\n    push: \"yes\"\n";
    let Err(ConfigErrors(errs)) = Config::parse(
        Source {
            path: Path::new("/global/config.yaml"),
            text,
        },
        None,
        &parse_ctx(),
    ) else {
        panic!("push: \"yes\" must be a parse error");
    };
    assert_eq!(errs.len(), 1, "exactly one error: {errs:?}");
    assert_eq!(errs[0].file, ConfigFileKind::Global);
    assert_eq!(
        errs[0].path,
        vec![key("general"), key("cloud"), key("push")],
        "the error is keyed at the offending field: general.cloud.push"
    );
    assert!(
        !errs[0].message.contains("unknown field"),
        "`push` is a KNOWN key — the failure is its type, not its name: {}",
        errs[0].message
    );
}

#[test]
fn cloud_unknown_key_inside_block_is_still_rejected() {
    // Regression guard: `deny_unknown_fields` survives the new push field —
    // a typo inside the block is still an error (keyed at the block, serde
    // wording), exactly like the existing `retries`/`enabled` tests.
    let text = "general:\n  cloud:\n    relay: http://127.0.0.1:7823\n    pushy: true\n";
    let Err(ConfigErrors(errs)) = Config::parse(
        Source {
            path: Path::new("/global/config.yaml"),
            text,
        },
        None,
        &parse_ctx(),
    ) else {
        panic!("an unknown key inside general.cloud must stay an error");
    };
    assert_eq!(errs.len(), 1, "{errs:?}");
    assert_eq!(errs[0].path, vec![key("general"), key("cloud")]);
    assert!(
        errs[0].message.contains("unknown field"),
        "serde wording: {}",
        errs[0].message
    );
}

#[test]
fn boot_only_diff_for_push_is_still_general_cloud() {
    // `push` lives INSIDE `general.cloud`, which is boot-only today: a push
    // change is reported under the EXISTING `general.cloud` diff entry —
    // there is no new boot-only key and no Settings UI for it.
    let boot = fixture(
        Some(true),
        Some(&cloud_block("http://127.0.0.1:7823", Some(true))),
    );
    let fresh = fixture(
        Some(true),
        Some(&cloud_block("http://127.0.0.1:7823", None)),
    );
    assert_eq!(
        boot_only_diff(&boot, &fresh),
        vec!["general.cloud"],
        "the boot-only diff entry for push is the existing general.cloud"
    );
}

// ── the spawn gate ───────────────────────────────────────────────────────────

#[tokio::test]
async fn spawn_gate_requires_push_true_and_a_handle() {
    let fake = FakeRelay::spawn().await;
    let origin = fake.origin();
    let dev = rig::spawn_device(1, "Gate", &fake, None);
    let handle = &dev.handle;

    // push absent + handle ⇒ no task (default OFF).
    let cfg = fixture(Some(true), Some(&cloud_block(&origin, None)));
    assert!(
        spawn_push_forwarder(&cfg, &turn_end_channel(), Some(handle)).is_none(),
        "push absent ⇒ None"
    );

    // push: false + handle ⇒ no task (explicit OFF).
    let cfg = fixture(Some(true), Some(&cloud_block(&origin, Some(false))));
    assert!(
        spawn_push_forwarder(&cfg, &turn_end_channel(), Some(handle)).is_none(),
        "push: false ⇒ None"
    );

    // no general.cloud block at all + handle ⇒ no task.
    let cfg = fixture(Some(true), None);
    assert!(
        spawn_push_forwarder(&cfg, &turn_end_channel(), Some(handle)).is_none(),
        "no general.cloud ⇒ None"
    );

    // push: true but NO CloudHandle (cloud disabled on this server) ⇒ no task.
    let cfg = fixture(Some(true), Some(&cloud_block(&origin, Some(true))));
    assert!(
        spawn_push_forwarder(&cfg, &turn_end_channel(), None).is_none(),
        "push: true + no CloudHandle ⇒ None"
    );

    // push: true + handle ⇒ exactly the one consumer task.
    let cfg = fixture(Some(true), Some(&cloud_block(&origin, Some(true))));
    let fwd = spawn_push_forwarder(&cfg, &turn_end_channel(), Some(handle));
    assert!(
        fwd.is_some(),
        "push: true + CloudHandle ⇒ Some(JoinHandle) — the single consumer"
    );
}

#[tokio::test]
async fn push_off_forwards_nothing_on_turn_end() {
    let fake = FakeRelay::spawn().await;
    let dev = rig::spawn_device(2, "Off", &fake, None);
    let config = fixture(Some(true), Some(&cloud_block(&fake.origin(), Some(false))));
    let deps = deps_for(config);
    let turn_ends = deps.turn_ends.clone().expect("boot builds the channel");
    assert!(
        spawn_push_forwarder(&deps.config, &turn_ends, Some(&dev.handle)).is_none(),
        "push off ⇒ no task"
    );
    let session = create_session(&deps, None).expect("create_session");
    end_one_turn(&session, TurnSource::User, TurnOutcome::Ok);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        fake.notify_hits(),
        0,
        "OFF ⇒ zero turn-timing requests to the relay (privacy + bandwidth)"
    );
}

// ── independence: notifications OFF must not starve the forwarder ────────────

#[tokio::test]
async fn notifications_disabled_plus_push_on_still_forwards_one_notify() {
    let (fake, dev) = active_device(3, "Independent").await;
    // The SSE feed is 404 in this configuration (pinned in
    // `src/ui/web/notify.rs::disabled_returns_404`), but the turn-end
    // CHANNEL still exists (boot builds it always) and the push forwarder
    // consumes it: one turn end ⇒ exactly one notify request.
    let config = fixture(Some(false), Some(&cloud_block(&fake.origin(), Some(true))));
    let deps = deps_for(config);
    let turn_ends = deps
        .turn_ends
        .clone()
        .expect("ALWAYS-CHANNEL: boot builds the channel even with notifications off");
    let fwd = spawn_push_forwarder(&deps.config, &turn_ends, Some(&dev.handle))
        .expect("push: true + handle ⇒ a consumer task");
    let session = create_session(&deps, None).expect("create_session");

    end_one_turn(&session, TurnSource::User, TurnOutcome::Ok);

    wait_until("exactly one notify request", || fake.notify_hits() == 1).await;
    let reqs = fake.notify_requests();
    assert_eq!(reqs.len(), 1, "one turn end ⇒ one request");
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/push/notify");
    assert_eq!(
        reqs[0].raw_body.len(),
        0,
        "empty body — no content crosses the boundary"
    );
    let _ = fwd;
}

// ── wire / auth: POST /push/notify ───────────────────────────────────────────

#[tokio::test]
async fn push_notify_posts_empty_body_with_bearer_to_push_notify() {
    let (fake, dev) = active_device(4, "Wire").await;
    let bearer = stored_bearer(&dev);

    dev.handle.push_notify().await.expect("204 ⇒ Ok");

    let reqs = fake.notify_requests();
    assert_eq!(reqs.len(), 1, "exactly one /push/notify request");
    let r = &reqs[0];
    assert_eq!(r.method, "POST", "notify is a POST");
    assert_eq!(
        r.path,
        "/push/notify",
        "the path is {}/push/notify",
        fake.origin()
    );
    assert_eq!(
        r.authorization.as_deref(),
        Some(format!("Bearer {bearer}").as_str()),
        "Bearer = the stored session token, verbatim"
    );
    assert_eq!(
        r.raw_body.len(),
        0,
        "zero-byte raw body — privacy: nothing but the ping itself crosses"
    );
    assert_eq!(fake.notify_hits(), 1, "one arrival");
}

#[tokio::test]
async fn push_notify_accepts_any_2xx_status() {
    let (fake, dev) = active_device(5, "TwoOh").await;
    for code in [200u16, 201, 204] {
        fake.set_notify_status(code);
        dev.handle
            .push_notify()
            .await
            .unwrap_or_else(|e| panic!("{code} is a 2xx ⇒ Ok, got {e:?}"));
    }
    assert_eq!(
        fake.notify_hits(),
        3,
        "every 2xx attempt made exactly one request — no retry, no skip"
    );
}

#[tokio::test]
async fn push_notify_429_errors_once_without_retry() {
    let (fake, dev) = active_device(6, "Capped").await;
    fake.set_notify_status(429);

    let err = dev.handle.push_notify().await.expect_err("429 is an error");
    assert!(
        matches!(err, CloudError::Io(_)),
        "an answered HTTP error is an existing CloudError::Io: {err:?}"
    );
    assert!(
        err.to_string().contains("429"),
        "the error names the status: {err}"
    );
    assert_eq!(
        fake.notify_hits(),
        1,
        "a failing status is NOT retried — one arrival, one error"
    );
}

#[tokio::test]
async fn push_notify_500_errors_without_leaking_the_bearer() {
    let (fake, dev) = active_device(7, "Boom").await;
    let bearer = stored_bearer(&dev);
    fake.set_notify_status(500);

    let err = dev.handle.push_notify().await.expect_err("500 is an error");
    assert!(matches!(err, CloudError::Io(_)), "{err:?}");
    let shown = err.to_string();
    assert!(
        !shown.contains(&bearer),
        "the error Display must not echo the bearer: {shown}"
    );
    let dbg = format!("{err:?}");
    assert!(
        !dbg.contains(&bearer),
        "the error Debug must not echo the bearer: {dbg}"
    );
}

// ── the Active gate (push_bearer, reused unchanged) ──────────────────────────

#[tokio::test]
async fn push_notify_logged_out_errors_and_hits_nothing() {
    let fake = FakeRelay::spawn().await;
    // No login: the initial state is LoggedOut{Never}.
    let dev = rig::spawn_device(8, "LoggedOut", &fake, None);

    let err = dev
        .handle
        .push_notify()
        .await
        .expect_err("logged out ⇒ error");
    assert!(
        matches!(err, CloudError::NotActive(CloudStateKind::LoggedOut)),
        "the exact state kind is reported: {err:?}"
    );
    assert_eq!(fake.notify_hits(), 0, "no request while not Active");
}

#[tokio::test]
async fn push_notify_pending_errors_and_hits_nothing() {
    let fake = FakeRelay::spawn().await;
    let dev = rig::spawn_device(9, "Pending", &fake, None);
    let h = dev.handle.clone();
    let fk = fake.clone();
    h.login(move |url| {
        tokio::spawn(async move { rig::drive_login(&fk, url).await });
    })
    .await
    .expect("login");
    let s = rig::wait_state(dev.handle.state(), |s| {
        matches!(s, CloudState::Pending { .. })
    })
    .await;
    assert!(
        matches!(s, CloudState::Pending { .. }),
        "logged in, before genesis: {s:?}"
    );

    let err = dev.handle.push_notify().await.expect_err("pending ⇒ error");
    assert!(
        matches!(err, CloudError::NotActive(CloudStateKind::Pending)),
        "{err:?}"
    );
    assert_eq!(fake.notify_hits(), 0, "no request while Pending");
}

#[tokio::test]
async fn push_notify_connecting_errors_and_hits_nothing() {
    let fake = FakeRelay::spawn().await;
    fake.hold_ws(true); // the /ws upgrade parks ⇒ deterministic `Connecting`
    let dev = rig::spawn_device(10, "Connecting", &fake, None);
    let h = dev.handle.clone();
    let fk = fake.clone();
    h.login(move |url| {
        tokio::spawn(async move { rig::drive_login(&fk, url).await });
    })
    .await
    .expect("login");
    let s = rig::wait_state(dev.handle.state(), |s| {
        matches!(s, CloudState::Connecting { .. })
    })
    .await;
    assert!(
        matches!(s, CloudState::Connecting { .. }),
        "the gated socket pins the device in Connecting: {s:?}"
    );

    let err = dev
        .handle
        .push_notify()
        .await
        .expect_err("connecting ⇒ error");
    assert!(
        matches!(err, CloudError::NotActive(CloudStateKind::Connecting)),
        "{err:?}"
    );
    assert_eq!(fake.notify_hits(), 0, "no request while Connecting");
    fake.hold_ws(false);
}

#[tokio::test]
async fn push_notify_active_without_stored_token_errors_and_hits_nothing() {
    let (fake, dev) = active_device(11, "Wiped").await;
    dev.store.wipe().expect("wipe the store");

    let err = dev
        .handle
        .push_notify()
        .await
        .expect_err("no stored token ⇒ error");
    assert!(
        matches!(err, CloudError::Io(_)),
        "the missing session token is an existing CloudError::Io: {err:?}"
    );
    assert_eq!(
        fake.notify_hits(),
        0,
        "no request is made without a bearer to send"
    );
}

// ── the 5 s whole-send timeout ───────────────────────────────────────────────

#[tokio::test]
async fn push_notify_held_relay_times_out_at_five_seconds() {
    let (fake, dev) = active_device(12, "Slow").await;
    fake.hold_notify(); // the arrival blocks forever

    let started = Instant::now();
    let err = dev
        .handle
        .push_notify()
        .await
        .expect_err("held relay ⇒ timeout");
    let elapsed = started.elapsed();

    assert!(
        matches!(err, CloudError::Io(_)),
        "the timeout is an existing CloudError::Io: {err:?}"
    );
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("timeout") || msg.contains("timed out"),
        "the error names the timeout, like /push/token does: {err}"
    );
    assert!(
        elapsed >= Duration::from_secs(4),
        "the whole-send budget is ~5 s — elapsed {elapsed:?}, too fast"
    );
    assert!(
        elapsed < Duration::from_secs(9),
        "sanity bound — elapsed {elapsed:?}"
    );
    assert_eq!(fake.notify_hits(), 1, "the request arrived once — no retry");
    fake.release_notify();
}

// ── publisher coverage via StateManager::end_turn ────────────────────────────

#[tokio::test]
async fn every_real_turn_end_is_forwarded_user_and_background_all_outcomes() {
    let f = forwarder(13, "Publisher").await;
    let combos = [
        (TurnSource::User, TurnOutcome::Ok),
        (TurnSource::User, TurnOutcome::Error),
        (TurnSource::User, TurnOutcome::Stopped),
        (TurnSource::Background, TurnOutcome::Ok),
        (TurnSource::Background, TurnOutcome::Error),
        (TurnSource::Background, TurnOutcome::Stopped),
    ];
    for (source, outcome) in combos {
        end_one_turn(&f.session, source, outcome);
    }
    wait_until("all six turn ends forwarded", || f.fake.notify_hits() == 6).await;
    assert_eq!(
        f.fake.notify_hits(),
        6,
        "user AND background, ALL outcomes — one notify per real turn end"
    );
}

#[tokio::test]
async fn end_turn_without_an_open_turn_forwards_nothing() {
    let f = forwarder(14, "Backstop").await;
    // The slash-command backstop: `end_turn` with no open turn publishes
    // nothing (the existing publisher's contract), so the forwarder sees
    // nothing and the relay is never pinged.
    f.session.state_manager.end_turn(TurnOutcome::Ok);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        f.fake.notify_hits(),
        0,
        "no open turn ⇒ no event ⇒ zero requests"
    );
}

// ── sequential, bounded, single-task consumer ────────────────────────────────

#[tokio::test]
async fn consumer_is_sequential_a_second_notify_waits_for_the_first() {
    let f = forwarder(15, "Sequential").await;
    f.fake.hold_notify();

    end_one_turn(&f.session, TurnSource::User, TurnOutcome::Ok);
    wait_until("first notify arrives", || f.fake.notify_hits() == 1).await;

    // Second event while the first request is parked: the ONE sequential
    // consumer is inside its first request, so the second cannot begin.
    end_one_turn(&f.session, TurnSource::User, TurnOutcome::Ok);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        f.fake.notify_hits(),
        1,
        "the second notify must NOT begin while the first is in flight — \
         exactly one sequential consumer, no per-event tasks"
    );

    // Step through: release request 1; request 2 arrives (and parks on the
    // still-set hold flag), proving the consumer moved on sequentially.
    release_until(&f.fake, 2).await;
    f.fake.release_notify();
    assert!(
        !f.fwd.is_finished(),
        "the single task survives both requests — it keeps waiting for events"
    );
}

#[tokio::test]
async fn lagged_consumer_recovers_and_the_task_survives() {
    let f = forwarder(16, "Lagged").await;
    f.fake.hold_notify();

    end_one_turn(&f.session, TurnSource::User, TurnOutcome::Ok);
    wait_until("first notify arrives", || f.fake.notify_hits() == 1).await;

    // Flood: 70 more events — more than the channel's capacity (64) — while
    // the single consumer is parked. The ring evicts the oldest; the next
    // recv reports Lagged(n): debug-logged, then the consumer CONTINUES.
    for _ in 0..70 {
        end_one_turn(&f.session, TurnSource::User, TurnOutcome::Ok);
    }
    release_until(&f.fake, 2).await;

    assert!(
        !f.fwd.is_finished(),
        "the task survives the lag without panicking or exiting"
    );
    assert!(
        f.fake.notify_hits() >= 2,
        "the consumer recovered and kept forwarding"
    );
}

#[tokio::test]
async fn forwarder_task_exits_when_every_sender_drops() {
    let fake = FakeRelay::spawn().await;
    let dev = rig::spawn_device(17, "Closer", &fake, None);
    let config = fixture(Some(true), Some(&cloud_block(&fake.origin(), Some(true))));
    let tx = turn_end_channel();
    let fwd = spawn_push_forwarder(&config, &tx, Some(&dev.handle))
        .expect("push: true + handle ⇒ a consumer task");

    drop(tx); // every sender gone — the test held the only one.

    let joined = tokio::time::timeout(Duration::from_secs(5), fwd)
        .await
        .expect("the task must exit once the channel closes")
        .expect("join the task");
    assert!(
        joined.is_ok(),
        "a clean return on Closed, not a panic: {joined:?}"
    );
    assert_eq!(fake.notify_hits(), 0, "no events were emitted");
}

// ── failure isolation ────────────────────────────────────────────────────────

#[tokio::test]
async fn failed_request_does_not_stop_later_events() {
    let f = forwarder(18, "Resilient").await;
    f.fake.set_notify_status(500);

    end_one_turn(&f.session, TurnSource::User, TurnOutcome::Ok);
    wait_until("first (failing) notify arrives", || {
        f.fake.notify_hits() == 1
    })
    .await;

    // The consumer logged a content-free error for event 1 and LOOPED: a
    // request failure never stops it, never fails the turn.
    end_one_turn(&f.session, TurnSource::User, TurnOutcome::Ok);
    wait_until("the second event is still attempted", || {
        f.fake.notify_hits() == 2
    })
    .await;
    assert_eq!(
        f.fake.notify_hits(),
        2,
        "a request failure does not stop subsequent events"
    );
}

#[tokio::test]
async fn held_notify_does_not_block_end_turn() {
    let f = forwarder(19, "Nonblocking").await;
    f.fake.hold_notify();

    let started = Instant::now();
    end_one_turn(&f.session, TurnSource::User, TurnOutcome::Ok);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "end_turn never waits for the relay — the send is nonblocking: {:?}",
        started.elapsed()
    );
    // The parked request still ARRIVES (recorded before the relay parks it).
    wait_until("the held request still arrives", || {
        f.fake.notify_hits() == 1
    })
    .await;
    f.fake.release_notify();
}

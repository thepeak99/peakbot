//! RED contract tests — `LocalCore::push_sync` (Android push slice 3):
//! the ONE reconciliation seam in the Local core.
//!
//! **RED today by compile error:** `LocalCore` has no `push_sync` method
//! (`no method named `push_sync` found for struct `LocalCore``). Every
//! test here fails for that single missing-method reason until the
//! implementation lands — no other setup can hide it.
//!
//! Locked behaviour (PM criteria + Architect contract):
//! - `push_sync` takes an ALREADY-PARSED `PushToken` BY BORROW
//!   (`Option<&PushToken>` — `PushToken` is deliberately not Clone: one
//!   parse serves the decision and the wire call), plus `enabled` and
//!   `permission_granted`. No token clone, no reparse, no JS exposure.
//! - It checks its OWN CloudHandle Active state: inactive (or no cloud
//!   config at all) ⇒ no-op — zero relay hits, nothing queued.
//! - Active + token + enabled + granted ⇒ `push_register` (POST
//!   /push/token); Active + token + (!enabled || !granted) ⇒
//!   `push_unregister` (DELETE) — the #525 `push_op` decision. No
//!   pending queue, no cache: a repeat sync re-reads the latest state
//!   and re-asks the relay.
//! - Cloud errors are logged (neither secret leaks — pinned by #525's
//!   `assert_no_secret_leak`) and change nothing local: the method
//!   returns `()`. The local toggle is Kotlin's, never the core's.
//! - Overlapping syncs SERIALIZE: a second sync waits for the first to
//!   finish and then re-reads the latest native state; they never
//!   interleave and never grow a queue.
//!
//! Test → behaviour map:
//!   push_sync_without_cloud_config_hits_nothing          no-cloud no-op
//!   push_sync_while_not_active_hits_nothing              inactive no-op
//!   push_sync_active_without_token_hits_nothing          tokenless no-op
//!   push_sync_active_enabled_and_granted_registers       register wire
//!   push_sync_active_disabled_unregisters                toggle-off wire
//!   push_sync_active_permission_denied_unregisters       denied wire
//!   push_sync_cloud_error_not_retried_or_cached          error path
//!   push_sync_overlapping_syncs_serialize_and_keep_order serialization
//!
//! Local edition only (`embed` is cfg-gated):
//!   cargo test --no-default-features --test cloud_push_sync_tests
//!
//! NOTE: `paths::init_roots` is a process-wide `OnceLock` (first call
//! wins), so every test in this file shares ONE config root — the
//! `setup()` gate serializes each test's write-config → boot → assert
//! sequence so no test's config file is clobbered mid-boot by another.

#![cfg(not(feature = "host"))]

#[path = "cloud_common/mod.rs"]
mod cloud_common;

use cloud_common::fake_relay::FakeRelay;
use cloud_common::rig;
use peakbot::cloud::push::PushToken;
use peakbot::embed::LocalCore;
use peakbot::paths::{self, Roots};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const TOKEN: &str = "push-sync-test-token";
const FCM: &str = "fcm-device-token-0123456789abcdef";
const DEADLINE: Duration = Duration::from_secs(20);

fn token() -> PushToken {
    PushToken::parse(FCM).expect("valid FCM token")
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

// ── process-wide setup gate (see the file header note) ────────────────────

static GATE: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
static ROOT_DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();

/// Serialize the file's tests and (re)point the process-wide config roots
/// at one long-lived temp dir. Returns the gate guard for the test body.
async fn setup() -> tokio::sync::MutexGuard<'static, ()> {
    let tmp = ROOT_DIR.get_or_init(|| tempfile::tempdir().expect("tempdir"));
    let config_root = tmp.path().join("config");
    std::fs::create_dir_all(&config_root).expect("mkdir config");
    paths::init_roots(Roots {
        config: config_root,
        data: tmp.path().join("data"),
        cache: tmp.path().join("cache"),
    });
    GATE.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

// ── boot + drive helpers ──────────────────────────────────────────────────

/// Boot a LocalCore — `Some(relay)` wires `general.cloud.relay` at it,
/// `None` leaves cloud config out entirely (the core boots with no Cloud
/// handle) — and serve it on an ephemeral port so tests can drive login
/// through the router's own `/api/cloud` routes.
async fn boot(relay: Option<&FakeRelay>) -> (LocalCore, SocketAddr) {
    let cloud_block = match relay {
        Some(fake) => format!("general:\n  cloud:\n    relay: {}\n", fake.url()),
        None => String::new(),
    };
    let yaml = format!(
        "providers:\n  - name: mock\n    type: mock\n    models:\n      - {{ name: m, alias: mock }}\n\
         {cloud_block}\
         profiles:\n  dev:\n    agents:\n      main:\n        model: mock\n"
    );
    // The process-wide roots share one data dir; clear the persisted cloud
    // store so each boot starts with a fresh identity/session.
    if let Some(cloud) = paths::app_data_dir().map(|d| d.join("cloud")) {
        let _ = std::fs::remove_dir_all(cloud);
    }
    std::fs::write(paths::config_dir().unwrap().join("config.yaml"), yaml).expect("write config");
    let core = LocalCore::boot(TOKEN.to_string()).await.expect("boot");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(core.serve(listener));
    (core, addr)
}

async fn get_state(addr: SocketAddr) -> serde_json::Value {
    client()
        .get(format!("http://{addr}/api/cloud/state?token={TOKEN}"))
        .send()
        .await
        .expect("GET state")
        .json()
        .await
        .expect("state JSON")
}

/// Poll GET /api/cloud/state until `state == want` (deadline 20 s).
async fn wait_state(addr: SocketAddr, want: &str) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        let body = get_state(addr).await;
        if body["state"].as_str() == Some(want) {
            return body;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "cloud state never reached {want:?}: {body}"
        );
        tokio::time::sleep(remaining.min(Duration::from_millis(25))).await;
    }
}

/// Login + genesis through the core's own HTTP routes → `Active`.
async fn drive_to_active(addr: SocketAddr, fake: &FakeRelay) {
    let resp = client()
        .post(format!("http://{addr}/api/cloud/login?token={TOKEN}"))
        .send()
        .await
        .expect("POST login");
    let body: serde_json::Value = resp.json().await.expect("login JSON");
    let auth_url =
        url::Url::parse(body["auth_url"].as_str().expect("auth_url")).expect("parse auth url");
    rig::drive_login(fake, auth_url).await;
    wait_state(addr, "pending").await;
    let resp = client()
        .post(format!("http://{addr}/api/cloud/genesis?token={TOKEN}"))
        .send()
        .await
        .expect("POST genesis");
    assert!(resp.status().is_success(), "genesis: {resp:?}");
    wait_state(addr, "active").await;
}

/// Poll until the fake relay has seen at least `n` `/push/token` arrivals.
async fn wait_hits(fake: &FakeRelay, n: usize) {
    let deadline = tokio::time::Instant::now() + DEADLINE;
    loop {
        if fake.push_hits() >= n {
            return;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "push hits never reached {n} (saw {})",
            fake.push_hits()
        );
        tokio::time::sleep(remaining.min(Duration::from_millis(10))).await;
    }
}

// ── no-op gates: inactive / tokenless / no cloud ──────────────────────────

#[tokio::test]
async fn push_sync_without_cloud_config_hits_nothing() {
    let _gate = setup().await;
    let fake = FakeRelay::spawn().await;
    let (core, _addr) = boot(None).await;
    let tok = token();
    core.push_sync(Some(&tok), true, true).await;
    core.push_sync(None, false, false).await;
    assert_eq!(
        fake.push_hits(),
        0,
        "no cloud config ⇒ the seam exists but nothing reaches the relay"
    );
}

#[tokio::test]
async fn push_sync_while_not_active_hits_nothing() {
    let _gate = setup().await;
    let fake = FakeRelay::spawn().await;
    let (core, addr) = boot(Some(&fake)).await;
    // Precondition sanity: logged out, never Active.
    let st = get_state(addr).await;
    assert_eq!(st["state"], "logged_out", "precondition: {st}");
    let tok = token();
    core.push_sync(Some(&tok), true, true).await;
    assert_eq!(
        fake.push_hits(),
        0,
        "not Active ⇒ nothing reaches the relay (no queue, no retry)"
    );
}

#[tokio::test]
async fn push_sync_active_without_token_hits_nothing() {
    let _gate = setup().await;
    let fake = FakeRelay::spawn().await;
    let (core, addr) = boot(Some(&fake)).await;
    drive_to_active(addr, &fake).await;
    core.push_sync(None, true, true).await;
    assert_eq!(
        fake.push_hits(),
        0,
        "Active but tokenless ⇒ nothing to register or unregister"
    );
}

// ── the register / unregister wire decisions (the #525 push_op outcome) ──

#[tokio::test]
async fn push_sync_active_enabled_and_granted_registers() {
    let _gate = setup().await;
    let fake = FakeRelay::spawn().await;
    let (core, addr) = boot(Some(&fake)).await;
    drive_to_active(addr, &fake).await;
    let tok = token();
    // Fire-and-forget is the contract: the method returns (), a cloud
    // error is logged, never handed back as a Result the glue must handle.
    let (): () = core.push_sync(Some(&tok), true, true).await;
    let reqs = fake.push_requests();
    assert_eq!(reqs.len(), 1, "exactly one relay call");
    assert_eq!(reqs[0].method, "POST", "register is a POST");
    assert_eq!(reqs[0].path, "/push/token");
    assert_eq!(
        reqs[0].body,
        Some(serde_json::json!({ "token": FCM })),
        "the borrowed token, verbatim, and nothing else"
    );
    let auth = reqs[0].authorization.as_deref().unwrap_or("");
    assert!(
        auth.starts_with("Bearer ") && auth.len() > "Bearer ".len(),
        "the stored session token rides the header: {auth:?}"
    );
}

#[tokio::test]
async fn push_sync_active_disabled_unregisters() {
    let _gate = setup().await;
    let fake = FakeRelay::spawn().await;
    let (core, addr) = boot(Some(&fake)).await;
    drive_to_active(addr, &fake).await;
    let tok = token();
    core.push_sync(Some(&tok), false, true).await;
    let reqs = fake.push_requests();
    assert_eq!(reqs.len(), 1, "toggle off ⇒ exactly one relay call");
    assert_eq!(reqs[0].method, "DELETE", "unregister is a DELETE");
    assert_eq!(reqs[0].path, "/push/token");
    assert_eq!(
        reqs[0].body,
        Some(serde_json::json!({ "token": FCM })),
        "the same borrowed token on the wire"
    );
}

#[tokio::test]
async fn push_sync_active_permission_denied_unregisters() {
    let _gate = setup().await;
    let fake = FakeRelay::spawn().await;
    let (core, addr) = boot(Some(&fake)).await;
    drive_to_active(addr, &fake).await;
    let tok = token();
    core.push_sync(Some(&tok), true, false).await;
    let reqs = fake.push_requests();
    assert_eq!(reqs.len(), 1, "denied ⇒ exactly one relay call");
    assert_eq!(reqs[0].method, "DELETE", "denied permission ⇒ unregister");
}

// ── the error path: logged once, never retried, never cached ─────────────

#[tokio::test]
async fn push_sync_cloud_error_not_retried_or_cached() {
    let _gate = setup().await;
    let fake = FakeRelay::spawn().await;
    let (core, addr) = boot(Some(&fake)).await;
    drive_to_active(addr, &fake).await;
    fake.set_push_status(500);
    let tok = token();
    // The failure is logged core-side (no secrets — #525 pins the error
    // type) and swallowed: push_sync returns () and the turn continues.
    core.push_sync(Some(&tok), true, true).await;
    assert_eq!(
        fake.push_hits(),
        1,
        "a failing status is NOT retried — one arrival, one error"
    );
    // No cache, no queue: a repeat sync with the SAME inputs reaches the
    // relay again — the core remembers no toggle state whatsoever.
    core.push_sync(Some(&tok), true, true).await;
    assert_eq!(
        fake.push_hits(),
        2,
        "no cache: the repeat sync re-asks the relay"
    );
}

// ── serialization: overlapping syncs run in order, never interleaved ─────

#[tokio::test]
async fn push_sync_overlapping_syncs_serialize_and_keep_order() {
    let _gate = setup().await;
    let fake = FakeRelay::spawn().await;
    let (core, addr) = boot(Some(&fake)).await;
    drive_to_active(addr, &fake).await;
    // Every /push/token arrival blocks until released — A holds the sync
    // lock across its whole HTTP call while it waits.
    fake.hold_push();

    let core = Arc::new(core);
    let tok_a = token();
    let tok_b = token();
    let a = {
        let core = core.clone();
        tokio::spawn(async move { core.push_sync(Some(&tok_a), true, true).await })
    };
    // A arrived and is held (recorded before the block).
    wait_hits(&fake, 1).await;

    // B (toggle off) starts while A still holds the sync: serialized ⇒
    // it waits — it must NOT reach the relay alongside A.
    let _b = {
        let core = core.clone();
        tokio::spawn(async move { core.push_sync(Some(&tok_b), false, true).await })
    };
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(
        fake.push_hits(),
        1,
        "overlapping syncs serialize: B must wait for A (hits stayed 1)"
    );

    // Release: A completes (204), B takes the lock and arrives. B's own
    // response stays held (the flag is never cleared) and ends in its 5 s
    // client timeout in the background — the ARRIVAL below is the contract.
    fake.release_push();
    wait_hits(&fake, 2).await;
    let methods: Vec<String> = fake
        .push_requests()
        .iter()
        .map(|r| r.method.clone())
        .collect();
    assert_eq!(
        methods,
        vec!["POST", "DELETE"],
        "serialized order: the register completes before the unregister starts"
    );
    a.await.expect("A completed after release");
}

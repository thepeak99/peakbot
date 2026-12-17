#![allow(dead_code)] // shared harness: each test binary uses a slice of it

//! Relay push-notify slice — `POST /push/notify` behind a configured
//! `PushSender`, plus the FCM config gate (contract items 1–7 of the slice).
//!
//! RED on purpose: none of the production items this file touches exist yet —
//! `PushSender`/`PushError`, `serve_with_push`, the `fcm` config gate
//! (`FcmCredentials` + the `fcm_credentials_file` key), the `/push/notify`
//! route and `limits::PUSH_NOTIFY_PER_MINUTE`. Until they land this file (and
//! `common`, whose fake-sender injection feeds every push test) fails to
//! compile — a valid RED for the absent feature.
//!
//! Bounded pass: only the notify route, the config gate and the fake sender
//! are tested here. Real OAuth/FCM HTTP sender behaviour is a later pass.

mod common;

use common::*;
use std::path::Path;

use axum::http::StatusCode;
use peakbot_relay::config::Config;

/// Hold Tokio's test-clock auto-advance off while a paused-clock test runs.
/// Paused time otherwise auto-advances to pending runtime timers (the relay
/// sweeper, HTTP client pool idle timeouts) during real I/O waits, making the
/// virtual clock non-deterministic; explicit `tokio::time::advance` still works.
struct InhibitAutoAdvance {
    stop: Option<std::sync::mpsc::Sender<()>>,
}

impl InhibitAutoAdvance {
    async fn new() -> Self {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _ = ready_tx.send(());
            let _ = stop_rx.recv();
        });
        let _ = ready_rx.await;
        Self {
            stop: Some(stop_tx),
        }
    }
}

impl Drop for InhibitAutoAdvance {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

// ------------------------------------------------------------------- config gate

/// Write a minimal valid relay.yaml (+ its issuer secret file) with `extra`
/// top-level YAML lines appended, and return the yaml path.
fn write_relay_yaml(dir: &Path, extra: &str) -> std::path::PathBuf {
    let secret = dir.join("idp.secret");
    std::fs::write(&secret, "s3cret\n").unwrap();
    let yaml = format!(
        "bind: 127.0.0.1:0\npublic_url: http://127.0.0.1:7823\ndb: {}\nissuers:\n  - name: fake\n    url: https://idp.example.com\n    client_id: cid\n    client_secret_file: {}\n{extra}",
        dir.join("relay.db").display(),
        secret.display(),
    );
    let path = dir.join("relay.yaml");
    std::fs::write(&path, yaml).unwrap();
    path
}

#[test]
fn fcm_absent_parses_and_fcm_is_none() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Config::from_file(&write_relay_yaml(tmp.path(), "")).expect("base config parses");
    assert!(cfg.fcm.is_none(), "no fcm_credentials_file → fcm: None");
}

#[test]
fn fcm_config_key_is_fcm_credentials_file_only() {
    // deny_unknown_fields pins the exact key name: `fcm:` is NOT it.
    let tmp = tempfile::tempdir().unwrap();
    let path = write_relay_yaml(tmp.path(), "fcm: creds.json\n");
    assert!(
        Config::from_file(&path).is_err(),
        "an `fcm:` key must be rejected (the pinned key is fcm_credentials_file)"
    );
}

#[test]
fn fcm_credentials_file_missing_fails_startup() {
    let tmp = tempfile::tempdir().unwrap();
    let path = write_relay_yaml(tmp.path(), "fcm_credentials_file: /no/such/creds.json\n");
    assert!(
        Config::from_file(&path).is_err(),
        "unreadable credential file → startup error, before any route serves"
    );
}

#[test]
fn fcm_credentials_file_not_json_fails_startup() {
    let tmp = tempfile::tempdir().unwrap();
    let creds = tmp.path().join("creds.json");
    std::fs::write(&creds, "not json {{{").unwrap();
    let path = write_relay_yaml(
        tmp.path(),
        &format!("fcm_credentials_file: {}\n", creds.display()),
    );
    assert!(
        Config::from_file(&path).is_err(),
        "malformed JSON → startup error"
    );
}

#[test]
fn fcm_credentials_json_missing_required_fields_fails_startup() {
    // A service account needs a non-empty client_email AND private_key;
    // anything else (including non-object JSON) is malformed.
    for body in [
        "{}",
        r#"{"client_email":"push@p.iam.gserviceaccount.com"}"#,
        r#"{"private_key":"-----BEGIN PRIVATE KEY-----"}"#,
        r#"{"client_email":"","private_key":"k"}"#,
        r#"{"client_email":"push@p.iam.gserviceaccount.com","private_key":""}"#,
        "[]",
        r#""a string""#,
        r#"{"client_email":42,"private_key":"k"}"#,
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let creds = tmp.path().join("creds.json");
        std::fs::write(&creds, body).unwrap();
        let path = write_relay_yaml(
            tmp.path(),
            &format!("fcm_credentials_file: {}\n", creds.display()),
        );
        assert!(
            Config::from_file(&path).is_err(),
            "credential JSON {body} must fail startup"
        );
    }
}

#[test]
fn fcm_credentials_valid_accepted_and_debug_redacts_private_key() {
    let tmp = tempfile::tempdir().unwrap();
    let creds = tmp.path().join("creds.json");
    std::fs::write(
        &creds,
        r#"{"type":"service_account","project_id":"p","private_key_id":"kid1","private_key":"-----BEGIN PRIVATE KEY-----\nTOP-SECRET-KEY\n-----END PRIVATE KEY-----\n","client_email":"push@p.iam.gserviceaccount.com","token_uri":"https://oauth2.googleapis.com/token"}"#,
    )
    .unwrap();
    let path = write_relay_yaml(
        tmp.path(),
        &format!("fcm_credentials_file: {}\n", creds.display()),
    );
    let cfg = Config::from_file(&path).expect("valid service account parses");
    // The private key is secret material: Debug must never print it
    // (ClientSecret convention — a config dump must not leak the key).
    let dbg = format!("{:?}", cfg);
    assert!(
        !dbg.contains("TOP-SECRET-KEY"),
        "Debug of the config must redact the private key, got: {dbg}"
    );
    let fcm = cfg.fcm.expect("fcm present");
    assert_eq!(fcm.client_email, "push@p.iam.gserviceaccount.com");
}

// ------------------------------------------------------------- 1. the gate itself

#[tokio::test]
async fn push_routes_404_when_no_push_sender_configured() {
    let t = TestRelay::spawn().await; // plain spawn: no sender → gate off
    let bearer = t.login("n-gate").await;
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "tok" }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "/push/token 404 without a configured sender"
    );
    let r = t.push_notify(Some(&bearer), None).await;
    assert_eq!(
        r.status(),
        StatusCode::NOT_FOUND,
        "/push/notify 404 without a configured sender"
    );
}

#[tokio::test]
async fn push_routes_exist_with_configured_sender() {
    let (t, _sender) = TestRelay::spawn_with_push().await;
    let bearer = t.login("n-gate-on").await;
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "tok" }))
        .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "gate on → route serves");
    let r = t.push_notify(Some(&bearer), None).await;
    assert_ne!(
        r.status(),
        StatusCode::NOT_FOUND,
        "gate on → /push/notify serves"
    );
}

// -------------------------------------------------------------------- 2. auth

#[tokio::test]
async fn push_notify_missing_bearer_401() {
    let (t, _s) = TestRelay::spawn_with_push().await;
    let r = t.push_notify(None, None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "no bearer → 401");
}

#[tokio::test]
async fn push_notify_malformed_or_unknown_bearer_401() {
    let (t, _s) = TestRelay::spawn_with_push().await;
    let r = t.push_notify(Some("not-a-bearer"), None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "garbage bearer → 401");
    let unknown = b64u(&rand_bytes(32));
    let r = t.push_notify(Some(&unknown), None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "unknown bearer → 401");
}

#[tokio::test]
async fn push_notify_expired_session_401() {
    let (t, _s) = TestRelay::spawn_with_push().await;
    let bearer = t.login("n-expired").await;
    // 14 d idle + 1 s ⇒ the sweeper deletes the session row.
    t.sweep_at(now() + peakbot_relay::limits::SESSION_TTL + 1)
        .await;
    let r = t.push_notify(Some(&bearer), None).await;
    assert_eq!(
        r.status(),
        StatusCode::UNAUTHORIZED,
        "expired session → 401"
    );
}

#[tokio::test]
async fn push_notify_auth_checked_before_body() {
    // 401 wins over 400: the route answers the missing session first.
    let (t, _s) = TestRelay::spawn_with_push().await;
    let r = t
        .push_notify(None, Some(serde_json::json!({ "title": "x" })))
        .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
}

// -------------------------------------------------------------------- 3. body

#[tokio::test]
async fn push_notify_nonempty_body_400() {
    let (t, _s) = TestRelay::spawn_with_push().await;
    let a = t.login("n-body").await;
    // Empty body is the ONLY accepted shape: every metadata field the device
    // half might be tempted to send is a 400 (pins no outcome/convo/route/
    // event-id/title/content/data on the wire).
    for body in [
        serde_json::json!({}),
        serde_json::json!({ "outcome": "ok" }),
        serde_json::json!({ "convo": "c-1" }),
        serde_json::json!({ "route": "/ws" }),
        serde_json::json!({ "event_id": "e-1" }),
        serde_json::json!({ "title": "Hello" }),
        serde_json::json!({ "content": "world" }),
        serde_json::json!({ "data": { "k": "v" } }),
        serde_json::json!({ "outcome": "ok", "convo": "c-1", "route": "/ws", "event_id": "e-1", "title": "Hello", "content": "world", "data": {} }),
    ] {
        let r = t.push_notify(Some(&a), Some(body.clone())).await;
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "nonempty body {body} → 400"
        );
    }
    // Non-JSON bytes are a body too.
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/push/notify", t.url()))
        .header("Authorization", format!("Bearer {a}"))
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "garbage body → 400");
}

// ------------------------------------------------- 4. accepted notify + routing

#[tokio::test]
async fn push_notify_zero_tokens_204_empty_body_no_sender_call() {
    let (t, sender) = TestRelay::spawn_with_push().await;
    let a = t.login("n-zero").await;
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "accepted → 204");
    let bytes = r.bytes().await.unwrap();
    assert!(bytes.is_empty(), "204 carries no body — no status echo");
    assert!(sender.calls().is_empty(), "zero tokens → no sender call");
}

#[tokio::test]
async fn push_notify_targets_only_callers_account_rows() {
    let (mut t, sender) = TestRelay::spawn_with_push().await;
    let a = t.login("n-acct-a").await;
    let b = t.login("n-acct-b").await;
    t.push_post(Some(&a), serde_json::json!({ "token": "tok-a1" }))
        .await;
    t.push_post(Some(&a), serde_json::json!({ "token": "tok-a2" }))
        .await;
    t.push_post(Some(&b), serde_json::json!({ "token": "tok-b1" }))
        .await;
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    // Account A's two rows → exactly two calls, B's row excluded. The fake
    // receives (account, token) ONLY — no conversation metadata exists to leak.
    let mut calls = vec![sender.next_call().await, sender.next_call().await];
    calls.sort_by(|x, y| x.token.cmp(&y.token));
    assert_eq!(
        calls.iter().map(|c| c.token.as_str()).collect::<Vec<_>>(),
        ["tok-a1", "tok-a2"],
        "sender called per current (account_id, token) row of the caller only"
    );
    // The account id the sender receives is the DB account row.
    t.shutdown_all().await;
    let conn = rusqlite::Connection::open(t.db_path()).expect("open db");
    let id: i64 = conn
        .query_row(
            "SELECT id FROM accounts WHERE subject = 'n-acct-a'",
            [],
            |row| row.get(0),
        )
        .expect("account row");
    assert!(
        calls.iter().all(|c| c.account == id),
        "sender receives the account id, got {:?}",
        calls
    );
    sender.expect_no_more_calls().await;
}

#[tokio::test]
async fn push_notify_upserted_token_never_calls_sender_twice() {
    // PK (account_id, token): two registrations of one token cannot produce
    // two sender calls — the schema makes duplicate rows impossible.
    let (t, sender) = TestRelay::spawn_with_push().await;
    let a = t.login("n-dup").await;
    t.push_post(Some(&a), serde_json::json!({ "token": "tok-dup" }))
        .await;
    t.push_post(Some(&a), serde_json::json!({ "token": "tok-dup" }))
        .await;
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let call = sender.next_call().await;
    assert_eq!(call.token, "tok-dup");
    sender.expect_no_more_calls().await;
}

// ------------------------------------------ 5. sender failure: 204, no retry

#[tokio::test]
async fn push_notify_204_even_when_sender_fails_and_never_retries() {
    let (t, sender) = TestRelay::spawn_with_push().await;
    let a = t.login("n-fail").await;
    t.push_post(Some(&a), serde_json::json!({ "token": "tok-fail" }))
        .await;
    sender.set_fail(true);
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "sender failure does not change the accepted 204"
    );
    let call = sender.next_call().await;
    assert_eq!(call.token, "tok-fail", "the call happened (and failed)");
    sender.expect_no_more_calls().await; // exactly one attempt: no retry
}

#[tokio::test]
async fn push_notify_registers_no_persistent_event_log_or_replay() {
    // No event log/queue: a zero-token notify queues nothing — a token
    // registered later receives nothing retroactively, and the next notify
    // delivers exactly once.
    let (t, sender) = TestRelay::spawn_with_push().await;
    let a = t.login("n-noreplay").await;
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert!(sender.calls().is_empty(), "zero tokens → nothing queued");
    t.push_post(Some(&a), serde_json::json!({ "token": "tok-late" }))
        .await;
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let call = sender.next_call().await;
    assert_eq!(
        call.token, "tok-late",
        "the later notify delivers the new token"
    );
    sender.expect_no_more_calls().await; // no replay of the earlier notify
}

// ------------------------------------------------------------- 6. rate limit

#[tokio::test]
async fn push_notify_rate_limited_21st_429() {
    let (t, _sender) = TestRelay::spawn_with_push().await;
    let a = t.login("n-rate-a").await; // real time (R7)…
    let b = t.login("n-rate-b").await;
    let _clock = InhibitAutoAdvance::new().await;
    tokio::time::pause(); // …then the deterministic clock (ws_auth pattern).
    let limit = 20usize;
    for i in 0..limit {
        let r = t.push_notify(Some(&a), None).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT, "accepted notify {i}");
    }
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the {}th accepted request in one minute → 429",
        limit + 1
    );
    let r = t.push_notify(Some(&b), None).await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "a different account has its own window"
    );
    // After a full minute the window resets — deterministically, via the
    // paused clock (no sleeps, no big clock abstraction).
    tokio::time::advance(std::time::Duration::from_secs(60)).await;
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "window reset after 60 s"
    );
}

#[tokio::test]
async fn push_notify_rate_limit_is_per_account_not_per_session() {
    let (t, _sender) = TestRelay::spawn_with_push().await;
    let a1 = t.login("n-shared").await;
    let a2 = t.login("n-shared").await; // a second session of the SAME account
    let _clock = InhibitAutoAdvance::new().await;
    tokio::time::pause();
    let limit = 20usize;
    for _ in 0..limit {
        let r = t.push_notify(Some(&a1), None).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
    let r = t.push_notify(Some(&a2), None).await;
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the window is keyed by account_id, not session"
    );
}

#[tokio::test]
async fn push_notify_rejected_requests_do_not_consume_quota() {
    let (t, _sender) = TestRelay::spawn_with_push().await;
    let a = t.login("n-quota").await;
    let _clock = InhibitAutoAdvance::new().await;
    tokio::time::pause();
    // A 400 (bad body) and a 401 (no bearer) are not accepted requests:
    // the full quota survives them.
    let r = t
        .push_notify(Some(&a), Some(serde_json::json!({ "title": "x" })))
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = t.push_notify(None, None).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let limit = 20usize;
    for i in 0..limit {
        let r = t.push_notify(Some(&a), None).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT, "accepted notify {i}");
    }
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
}

// --------------------------------------------------------------- 7. privacy

#[tokio::test]
async fn push_notify_204_body_empty_no_token_echo() {
    // No raw FCM token in the response: the 204 carries no body at all.
    let (t, sender) = TestRelay::spawn_with_push().await;
    let a = t.login("n-privacy").await;
    t.push_post(
        Some(&a),
        serde_json::json!({ "token": "fcm-token-super-secret" }),
    )
    .await;
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    let body = String::from_utf8(r.bytes().await.unwrap().to_vec()).unwrap();
    assert!(body.is_empty(), "204 must not echo the token, got {body:?}");
    // The fake's record is (account, token) only — the compile-time shape
    // proves no metadata (outcome/convo/route/event-id/title/content/data)
    // ever reaches the sender.
    let call = sender.next_call().await;
    assert_eq!(call.token, "fcm-token-super-secret");
    sender.expect_no_more_calls().await;
}

//! Cloud push-registration client — RED contract tests (Android push
//! slice 2: the Rust client half; the relay half is PR #524).
//!
//! **RED today by compile error:** `src/cloud/push.rs` does not exist yet
//! (`could not find `push` in `cloud``), and `CloudHandle` has no
//! `push_register` / `push_unregister`. Every test here compiles against
//! the locked seams and fails for the RIGHT reason until the implementation
//! lands.
//!
//! Seams under test (PM criteria + Architect contracts):
//! - `PushToken::parse` — rejects empty/blank/control chars and > 4096
//!   CHARS (matching relay PR #524, not bytes); accepts visible Unicode;
//!   no invented charset. Debug redacts the secret (§C pattern).
//! - `push_op(cloud_active, enabled, permission_granted, token:
//!   Option<&PushToken>)` — pure, BORROWS the token (PushToken is not
//!   Clone): inactive/no token ⇒ `None` (no persisted pending state, no
//!   queue); active + token + enabled + granted ⇒ `Register`; active +
//!   token + (!enabled || !granted) ⇒ `Unregister`. One parse serves the
//!   decision AND the push_register/push_unregister wire call.
//! - `CloudHandle::push_register` / `push_unregister` — only while
//!   `Active`; load the `SessionToken` via the `SeedStore`; POST/DELETE
//!   `{origin}/push/token` through the existing CA-pinned `RelayHttp`;
//!   `Bearer` session header; exact JSON `{"token": …}`; any 2xx =
//!   success; 5 s timeout; NO retries; 401/409/other ⇒ existing
//!   `CloudError`, leaking neither the FCM token nor the bearer.
//!
//! Test → contract map:
//!   push_token_parse_rejects_empty_string                 parse bound
//!   push_token_parse_rejects_blank_whitespace_only        parse bound
//!   push_token_parse_rejects_control_chars                parse bound
//!   push_token_parse_accepts_exactly_4096_chars           parse bound (max)
//!   push_token_parse_rejects_4097_chars                   parse bound (max+1)
//!   push_token_parse_bound_counts_chars_not_bytes         chars ≠ bytes
//!   push_token_parse_accepts_visible_unicode_verbatim     unicode, no charset
//!   push_token_parse_invents_no_charset_and_trims_nothing no charset, verbatim
//!   push_token_debug_redacts_the_secret                   Debug redaction
//!   push_op_inactive_always_none_even_with_token          op: inactive ⇒ None
//!   push_op_active_without_token_is_none                  op: no token ⇒ None
//!   push_op_active_enabled_and_granted_is_register        op: Register
//!   push_op_disabled_or_ungranted_is_unregister           op: Unregister
//!   push_op_full_truth_table                              op: all 16 combos
//!   push_op_borrows_one_parsed_token_decision_and_wire    parse-once ownership
//!   push_register_posts_to_push_token_with_bearer_and_exact_json  HTTP wire
//!   push_unregister_sends_delete_with_bearer_and_exact_json       HTTP wire
//!   push_register_accepts_any_2xx_status                  any 2xx = success
//!   push_register_401_errors_without_leaking_secrets      error: 401
//!   push_register_409_errors_without_leaking_secrets      error: 409 (cap)
//!   push_register_500_errors_and_retries_nothing          error + no retries
//!   push_unregister_401_errors_without_leaking_secrets    error: 401 (DELETE)
//!   push_register_while_logged_out_is_not_active_and_hits_nothing  Active gate
//!   push_register_while_pending_is_not_active_and_hits_nothing    Active gate
//!   push_register_while_active_without_stored_token_errors_and_hits_nothing  SeedStore
//!   push_register_times_out_at_five_seconds               5 s budget

#[path = "cloud_common/mod.rs"]
mod cloud_common;

use peakbot::cloud::push::{PushOp, PushToken, push_op};
use peakbot::cloud::{CloudError, CloudState, CloudStateKind, SeedStore};

use cloud_common::fake_relay::FakeRelay;
use cloud_common::rig::{self, Dev};

/// The FCM token every handle test registers (opaque, realistic shape).
const FCM: &str = "fcm-device-token-0123456789abcdef";

fn token() -> PushToken {
    PushToken::parse(FCM).expect("valid FCM token")
}

/// Spawn a device, log it in, genesis on the empty account → `Active`,
/// and return the fake relay + the device (handle + store).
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

/// Neither secret (FCM token, bearer) appears in the error's Display or
/// Debug — the "neither bearer nor FCM token reaches WebView/logs" rule,
/// checked at the only surface a caller can see.
fn assert_no_secret_leak(err: &CloudError, fcm: &str, bearer: &str) {
    let shown = err.to_string();
    assert!(
        !shown.contains(fcm),
        "error Display must not echo the FCM token: {shown}"
    );
    assert!(
        !shown.contains(bearer),
        "error Display must not echo the bearer: {shown}"
    );
    let dbg = format!("{err:?}");
    assert!(
        !dbg.contains(fcm) && !dbg.contains(bearer),
        "error Debug must not echo the secrets: {dbg}"
    );
}

// ── PushToken::parse ────────────────────────────────────────────────────────

#[test]
fn push_token_parse_rejects_empty_string() {
    assert!(
        PushToken::parse("").is_err(),
        "the empty token is rejected (relay PR #524 parity)"
    );
}

#[test]
fn push_token_parse_rejects_blank_whitespace_only() {
    // The exact blank battery from relay PR #524's push_registry.
    for bad in [" ", "   "] {
        assert!(
            PushToken::parse(bad).is_err(),
            "blank token {bad:?} is rejected"
        );
    }
}

#[test]
fn push_token_parse_rejects_control_chars() {
    // The exact control-char battery from relay PR #524's push_registry.
    for bad in [
        "tok\nen",
        "tok\ten",
        "tok\r\n",
        "tok\u{0}en",
        "\u{7f}",
        "\n",
    ] {
        assert!(
            PushToken::parse(bad).is_err(),
            "control-char token {bad:?} is rejected"
        );
    }
}

#[test]
fn push_token_parse_accepts_exactly_4096_chars() {
    let big = "x".repeat(4096);
    let tok = PushToken::parse(&big).expect("length == 4096 is the boundary — accepted");
    assert_eq!(tok.as_str().chars().count(), 4096, "stored verbatim");
}

#[test]
fn push_token_parse_rejects_4097_chars() {
    assert!(
        PushToken::parse(&"x".repeat(4097)).is_err(),
        "one char over the boundary is rejected"
    );
}

#[test]
fn push_token_parse_bound_counts_chars_not_bytes() {
    // 4096 multi-byte chars = 8192 bytes: CHARS is the bound, not bytes.
    let multi = "é".repeat(4096);
    assert_eq!(multi.len(), 8192, "sanity: 4096 é chars are 8192 bytes");
    assert!(
        PushToken::parse(&multi).is_ok(),
        "a 8192-byte / 4096-char token is ACCEPTED — the bound is chars"
    );
    assert!(
        PushToken::parse(&"é".repeat(4097)).is_err(),
        "4097 chars is rejected even though the byte bound would allow it"
    );
}

#[test]
fn push_token_parse_accepts_visible_unicode_verbatim() {
    // "Without pretending to know FCM's future token format": any visible
    // string is a token, including non-ASCII (relay PR #524 parity).
    let secret = "fcm-toké-🔥-日本";
    let tok = PushToken::parse(secret).expect("visible unicode is a token");
    assert_eq!(tok.as_str(), secret, "stored verbatim — no transliteration");
}

#[test]
fn push_token_parse_invents_no_charset_and_trims_nothing() {
    // Spaces, colons, slashes, tildes are visible chars: no charset filter,
    // and no trimming of visible-but-whitespace-y edges.
    let secret = "a b:c.d-e_f/g~!";
    let tok = PushToken::parse(secret).expect("punctuation and inner spaces are visible");
    assert_eq!(
        tok.as_str(),
        secret,
        "verbatim — nothing trimmed or rewritten"
    );
}

#[test]
fn push_token_debug_redacts_the_secret() {
    // §C pattern: like Seed/SessionToken, Debug never leaks the material.
    let secret = "super-secret-fcm-token";
    let tok = PushToken::parse(secret).expect("token");
    let dbg = format!("{tok:?}");
    assert!(
        !dbg.contains(secret),
        "Debug must not leak the token: {dbg}"
    );
    assert!(
        dbg.contains("PushToken"),
        "Debug still identifies the type: {dbg}"
    );
}

// ── push_op truth table ─────────────────────────────────────────────────────

#[test]
fn push_op_inactive_always_none_even_with_token() {
    let tok = token();
    for (enabled, granted) in [(false, false), (false, true), (true, false), (true, true)] {
        assert_eq!(
            push_op(false, enabled, granted, Some(&tok)),
            None,
            "inactive cloud ⇒ None (the token is NOT queued)"
        );
        assert_eq!(
            push_op(false, enabled, granted, None),
            None,
            "inactive cloud, no token ⇒ None"
        );
    }
}

#[test]
fn push_op_active_without_token_is_none() {
    for (enabled, granted) in [(false, false), (false, true), (true, false), (true, true)] {
        assert_eq!(
            push_op(true, enabled, granted, None),
            None,
            "no token ⇒ nothing to register or unregister"
        );
    }
}

#[test]
fn push_op_active_enabled_and_granted_is_register() {
    let tok = token();
    assert_eq!(
        push_op(true, true, true, Some(&tok)),
        Some(PushOp::Register),
        "active + token + enabled + granted ⇒ Register"
    );
}

#[test]
fn push_op_disabled_or_ungranted_is_unregister() {
    let tok = token();
    assert_eq!(
        push_op(true, false, true, Some(&tok)),
        Some(PushOp::Unregister),
        "toggle off ⇒ Unregister"
    );
    assert_eq!(
        push_op(true, true, false, Some(&tok)),
        Some(PushOp::Unregister),
        "permission denied ⇒ Unregister"
    );
    assert_eq!(
        push_op(true, false, false, Some(&tok)),
        Some(PushOp::Unregister),
        "both off ⇒ Unregister"
    );
}

#[test]
fn push_op_full_truth_table() {
    // All 2⁴ combinations: (cloud_active, enabled, permission_granted,
    // has_token) ⇒ expected op. The 8 inactive/no-token rows are `None` —
    // there is no persisted pending state and no queue anywhere.
    let rows: Vec<(bool, bool, bool, bool, Option<PushOp>)> = vec![
        (false, false, false, false, None),
        (false, false, false, true, None),
        (false, false, true, false, None),
        (false, false, true, true, None),
        (false, true, false, false, None),
        (false, true, false, true, None),
        (false, true, true, false, None),
        (false, true, true, true, None),
        (true, false, false, false, None),
        (true, false, false, true, Some(PushOp::Unregister)),
        (true, false, true, false, None),
        (true, false, true, true, Some(PushOp::Unregister)),
        (true, true, false, false, None),
        (true, true, false, true, Some(PushOp::Unregister)),
        (true, true, true, false, None),
        (true, true, true, true, Some(PushOp::Register)),
    ];
    for (active, enabled, granted, has_token, want) in rows {
        let tok = token();
        let arg = if has_token { Some(&tok) } else { None };
        assert_eq!(
            push_op(active, enabled, granted, arg),
            want,
            "push_op({active}, {enabled}, {granted}, token={has_token}) must be {want:?}"
        );
    }
}

// ── parse-once ownership (the borrow signature) ────────────────────────────

/// `push_op` must take `Option<&PushToken>` — `PushToken` is deliberately
/// NOT Clone — so ONE parse serves both the decision and the
/// `push_register`/`push_unregister` wire call. A by-value signature forces
/// a second parse (or a Clone that must not exist); this test pins the
/// borrow end to end: the same parsed token drives the decision AND both
/// wire calls, verbatim.
#[tokio::test]
async fn push_op_borrows_one_parsed_token_decision_and_wire() {
    let (fake, dev) = active_device(12, "Borrow").await;
    let tok = token(); // parsed ONCE — reused below, never re-parsed

    // The decision borrows the same parsed token…
    assert_eq!(
        push_op(true, true, true, Some(&tok)),
        Some(PushOp::Register),
        "active + token + enabled + granted ⇒ Register (borrowed token)"
    );
    // …and the wire call takes the same one by reference.
    dev.handle.push_register(&tok).await.expect("register");

    assert_eq!(
        push_op(true, false, true, Some(&tok)),
        Some(PushOp::Unregister),
        "toggled off ⇒ Unregister (the same borrowed token)"
    );
    dev.handle.push_unregister(&tok).await.expect("unregister");

    let reqs = fake.push_requests();
    assert_eq!(
        reqs.len(),
        2,
        "one request per call, both with the same token"
    );
    for r in &reqs {
        let body = r.body.as_ref().expect("a JSON body");
        assert_eq!(
            body,
            &serde_json::json!({ "token": FCM }),
            "the same token, verbatim, on every call"
        );
    }
}

// ── CloudHandle::push_register / push_unregister (HTTP wire) ────────────────

#[tokio::test]
async fn push_register_posts_to_push_token_with_bearer_and_exact_json() {
    let (fake, dev) = active_device(1, "Pusher").await;
    let origin = fake.origin();
    let bearer = stored_bearer(&dev);
    let tok = token();

    dev.handle.push_register(&tok).await.expect("204 ⇒ Ok");

    let reqs = fake.push_requests();
    assert_eq!(reqs.len(), 1, "exactly one /push/token request");
    let r = &reqs[0];
    assert_eq!(r.method, "POST", "register is a POST");
    assert_eq!(
        r.path, "/push/token",
        "the request goes to {origin}/push/token"
    );
    let want_auth = format!("Bearer {bearer}");
    assert_eq!(
        r.authorization.as_deref(),
        Some(want_auth.as_str()),
        "Bearer = the stored session token, verbatim"
    );
    let body = r.body.as_ref().expect("a JSON body");
    assert_eq!(
        body,
        &serde_json::json!({ "token": FCM }),
        "the body is the exact JSON object"
    );
    assert_eq!(
        body.as_object().expect("object").len(),
        1,
        "no extra keys — the body carries the token and nothing else"
    );
    assert_eq!(fake.push_hits(), 1);
}

#[tokio::test]
async fn push_unregister_sends_delete_with_bearer_and_exact_json() {
    let (fake, dev) = active_device(2, "Pusher2").await;
    let origin = fake.origin();
    let bearer = stored_bearer(&dev);
    let tok = token();

    dev.handle.push_unregister(&tok).await.expect("204 ⇒ Ok");

    let reqs = fake.push_requests();
    assert_eq!(reqs.len(), 1, "exactly one /push/token request");
    let r = &reqs[0];
    assert_eq!(r.method, "DELETE", "unregister is a DELETE");
    assert_eq!(r.path, "/push/token", "the path is {origin}/push/token");
    let want_auth = format!("Bearer {bearer}");
    assert_eq!(
        r.authorization.as_deref(),
        Some(want_auth.as_str()),
        "Bearer = the stored session token, verbatim"
    );
    let body = r.body.as_ref().expect("a JSON body");
    assert_eq!(
        body,
        &serde_json::json!({ "token": FCM }),
        "the body is the exact JSON object"
    );
    assert_eq!(
        body.as_object().expect("object").len(),
        1,
        "no extra keys — the body carries the token and nothing else"
    );
}

#[tokio::test]
async fn push_register_accepts_any_2xx_status() {
    let (fake, dev) = active_device(3, "TwoOh").await;
    fake.set_push_status(200);
    let tok = token();

    dev.handle
        .push_register(&tok)
        .await
        .expect("200 is a 2xx ⇒ Ok");
    assert_eq!(fake.push_hits(), 1, "the request was made exactly once");
}

#[tokio::test]
async fn push_register_401_errors_without_leaking_secrets() {
    let (fake, dev) = active_device(4, "Unauth").await;
    let bearer = stored_bearer(&dev);
    fake.set_push_status(401);
    let tok = token();

    let err = dev
        .handle
        .push_register(&tok)
        .await
        .expect_err("401 is an error");
    assert!(
        matches!(err, CloudError::Io(_)),
        "an answered HTTP error is an existing CloudError::Io: {err:?}"
    );
    assert!(
        err.to_string().contains("401"),
        "the error names the status, like /logout does: {err}"
    );
    assert_no_secret_leak(&err, FCM, &bearer);
}

#[tokio::test]
async fn push_register_409_errors_without_leaking_secrets() {
    let (fake, dev) = active_device(5, "Capped").await;
    let bearer = stored_bearer(&dev);
    fake.set_push_status(409); // the relay's 10-token cap
    let tok = token();

    let err = dev
        .handle
        .push_register(&tok)
        .await
        .expect_err("409 is an error");
    assert!(matches!(err, CloudError::Io(_)), "{err:?}");
    assert!(err.to_string().contains("409"), "{err}");
    assert_no_secret_leak(&err, FCM, &bearer);
}

#[tokio::test]
async fn push_register_500_errors_and_retries_nothing() {
    let (fake, dev) = active_device(6, "Boom").await;
    fake.set_push_status(500);
    let tok = token();

    let err = dev
        .handle
        .push_register(&tok)
        .await
        .expect_err("500 is an error");
    assert!(matches!(err, CloudError::Io(_)), "{err:?}");
    assert_eq!(
        fake.push_hits(),
        1,
        "a failing status is NOT retried — one arrival, one error"
    );
}

#[tokio::test]
async fn push_unregister_401_errors_without_leaking_secrets() {
    let (fake, dev) = active_device(7, "Del401").await;
    let bearer = stored_bearer(&dev);
    fake.set_push_status(401);
    let tok = token();

    let err = dev
        .handle
        .push_unregister(&tok)
        .await
        .expect_err("401 on DELETE is an error");
    assert!(matches!(err, CloudError::Io(_)), "{err:?}");
    assert_no_secret_leak(&err, FCM, &bearer);
}

// ── the Active gate + the SeedStore dependency ──────────────────────────────

#[tokio::test]
async fn push_register_while_logged_out_is_not_active_and_hits_nothing() {
    let fake = FakeRelay::spawn().await;
    // No login: the initial state is LoggedOut{Never} (no stored token).
    let dev = rig::spawn_device(8, "LoggedOut", &fake, None);
    let tok = token();

    let err = dev
        .handle
        .push_register(&tok)
        .await
        .expect_err("logged out ⇒ error");
    assert!(
        matches!(err, CloudError::NotActive(CloudStateKind::LoggedOut)),
        "the exact state kind is reported: {err:?}"
    );
    let err = dev
        .handle
        .push_unregister(&tok)
        .await
        .expect_err("logged out ⇒ error on DELETE too");
    assert!(
        matches!(err, CloudError::NotActive(CloudStateKind::LoggedOut)),
        "{err:?}"
    );
    assert_eq!(fake.push_hits(), 0, "no request while not Active");
}

#[tokio::test]
async fn push_register_while_pending_is_not_active_and_hits_nothing() {
    let fake = FakeRelay::spawn().await;
    let dev = rig::spawn_device(9, "Pending", &fake, None);
    let h = dev.handle.clone();
    let fk = fake.clone();
    h.login(move |url| {
        tokio::spawn(async move { rig::drive_login(&fk, url).await });
    })
    .await
    .expect("login");
    let rx = dev.handle.state();
    let s = rig::wait_state(rx.clone(), |s| matches!(s, CloudState::Pending { .. })).await;
    assert!(
        matches!(s, CloudState::Pending { .. }),
        "logged in, before genesis: {s:?}"
    );
    let tok = token();
    let err = dev
        .handle
        .push_register(&tok)
        .await
        .expect_err("pending ⇒ error");
    assert!(
        matches!(err, CloudError::NotActive(CloudStateKind::Pending)),
        "{err:?}"
    );
    assert_eq!(fake.push_hits(), 0, "no request while Pending");
}

#[tokio::test]
async fn push_register_while_active_without_stored_token_errors_and_hits_nothing() {
    let (fake, dev) = active_device(10, "Wiped").await;
    dev.store.wipe().expect("wipe the store");
    let tok = token();

    let err = dev
        .handle
        .push_register(&tok)
        .await
        .expect_err("no stored token ⇒ error");
    assert!(
        matches!(err, CloudError::Io(_)),
        "the missing session token is an existing CloudError::Io: {err:?}"
    );
    assert_eq!(
        fake.push_hits(),
        0,
        "no request is made without a bearer to send"
    );
}

// ── the 5 s timeout ─────────────────────────────────────────────────────────

#[tokio::test]
async fn push_register_times_out_at_five_seconds() {
    let (fake, dev) = active_device(11, "Slow").await;
    fake.hold_push(); // every /push/token arrival blocks forever
    let tok = token();

    let err = dev
        .handle
        .push_register(&tok)
        .await
        .expect_err("held relay ⇒ timeout");
    assert!(
        matches!(err, CloudError::Io(_)),
        "the timeout is an existing CloudError::Io: {err:?}"
    );
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("timeout") || msg.contains("timed out"),
        "the error names the timeout, like /logout does: {err}"
    );
    // The request DID arrive (recorded before the handler blocks) — the
    // timeout fires while the relay holds the response.
    assert_eq!(fake.push_hits(), 1, "the request was sent and arrived");
    fake.release_push();
}

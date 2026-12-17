#![allow(dead_code)] // shared harness: each test binary uses a slice of it

//! Push-token registry tests — the first production slice of Android push: an
//! ACCOUNT-scoped FCM token registry behind `POST/DELETE /push/token`.
//!
//! RED on purpose: the `/push/token` routes and the `push_tokens` table do
//! not exist yet, so every test here fails on a 404 (route missing) until the
//! implementation lands.
//!
//! Since the push-notify slice, the push routes are gated on a configured
//! `PushSender`, so every test here spawns via `TestRelay::spawn_with_push()`
//! (harness-setup adaptation only — the assertions are the #524 contract
//! unchanged).
//!
//! The auth under test is the existing **account bearer session**
//! (`Authorization: Bearer <token>` resolving a `sessions(token_hash,
//! account_id, expires_at)` row) — NOT the linked-device Hello auth: the push
//! routes never see a device, only the account. Additive HTTP routes outside
//! the E2E Pipe: no cloud protocol frame or version changes.

mod common;

use axum::http::StatusCode;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use common::*;
use sha2::{Digest, Sha256};

/// Distinct tokens an account may register (spec: cap at 10/account).
const MAX_TOKENS_PER_ACCOUNT: usize = 10;
/// Generous max token length. Primary FCM guidance documents no strict max
/// (tokens are opaque; Android's today run ~163 chars), so the tests pin a
/// generous boundary with headroom for FCM's future token formats.
const MAX_TOKEN_LEN: usize = 4096;

/// One row of the `push_tokens` registry (design: PK `(account_id, token)`,
/// `session_hash` = the registering session's hash).
struct PushRow {
    account_id: i64,
    token: String,
    session_hash: Vec<u8>,
}

/// sha256 of a bearer token's 32 raw bytes — the `sessions.token_hash` value
/// a `push_tokens.session_hash` must carry.
fn session_hash(bearer: &str) -> Vec<u8> {
    let raw = B64U.decode(bearer).expect("bearer is b64url of 32 bytes");
    Sha256::digest(raw).as_slice().to_vec()
}

/// Stop the relay and read every registry row (DB inspection after shutdown —
/// the chain.rs revoke-test pattern; the store holds the file under an
/// exclusive lock while the relay runs).
async fn push_rows(t: &mut TestRelay) -> Vec<PushRow> {
    t.shutdown_all().await;
    let conn = rusqlite::Connection::open(t.db_path()).expect("open db");
    let mut stmt = conn
        .prepare("SELECT account_id, token, session_hash FROM push_tokens ORDER BY rowid")
        .expect("push_tokens table exists");
    stmt.query_map([], |row| {
        Ok(PushRow {
            account_id: row.get(0)?,
            token: row.get(1)?,
            session_hash: row.get(2)?,
        })
    })
    .expect("query push_tokens")
    .collect::<Result<Vec<_>, _>>()
    .expect("read push_tokens rows")
}

/// Delete the account row of `subject` with FK enforcement ON, so the
/// `ON DELETE CASCADE` contracts actually fire.
async fn delete_account(t: &mut TestRelay, subject: &str) {
    t.shutdown_all().await;
    let conn = rusqlite::Connection::open(t.db_path()).expect("open db");
    // FK enforcement is per-connection: without this the cascade is a no-op.
    conn.pragma_update(None, "foreign_keys", "ON")
        .expect("foreign_keys ON");
    conn.execute("DELETE FROM accounts WHERE subject = ?1", [subject])
        .expect("delete account");
}

// --------------------------------------------------------------------- 1. auth

#[tokio::test]
async fn push_post_without_bearer_401() {
    let t = TestRelay::spawn_with_push().await.0;
    let r = t
        .push_post(None, serde_json::json!({ "token": "tok" }))
        .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "no bearer → 401");
}

#[tokio::test]
async fn push_post_malformed_bearer_401() {
    let t = TestRelay::spawn_with_push().await.0;
    let r = t
        .push_post(Some("not-a-bearer"), serde_json::json!({ "token": "tok" }))
        .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "garbage bearer → 401");
    // Well-formed but never issued: still not a valid session.
    let unknown = b64u(&rand_bytes(32));
    let r = t
        .push_post(Some(&unknown), serde_json::json!({ "token": "tok" }))
        .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "unknown bearer → 401");
}

#[tokio::test]
async fn push_delete_without_bearer_401() {
    let t = TestRelay::spawn_with_push().await.0;
    let r = t
        .push_delete(None, serde_json::json!({ "token": "tok" }))
        .await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "no bearer → 401");
}

#[tokio::test]
async fn push_post_expired_session_401() {
    let t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-expired").await;
    // 14 d idle + 1 s ⇒ the sweeper deletes the session row.
    t.sweep_at(now() + peakbot_relay::limits::SESSION_TTL + 1)
        .await;
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "tok" }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::UNAUTHORIZED,
        "expired session → 401"
    );
}

// ----------------------------------------------------------- 2. happy path POST

#[tokio::test]
async fn push_post_stores_account_token_and_session_hash() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-store").await;
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "fcm-tok-abc" }))
        .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "valid POST → 204");
    let rows = push_rows(&mut t).await;
    assert_eq!(rows.len(), 1, "exactly one registry row");
    assert_eq!(rows[0].token, "fcm-tok-abc", "token stored verbatim");
    assert_eq!(
        rows[0].session_hash,
        session_hash(&bearer),
        "row carries the registering session's hash"
    );
}

#[tokio::test]
async fn push_same_token_from_two_accounts_stays_two_rows() {
    // Account scoping: the PK is (account_id, token) — the same token string
    // under two accounts is two independent rows.
    let mut t = TestRelay::spawn_with_push().await.0;
    let a = t.login("push-acct-a").await;
    let b = t.login("push-acct-b").await;
    t.push_post(Some(&a), serde_json::json!({ "token": "shared-tok" }))
        .await;
    t.push_post(Some(&b), serde_json::json!({ "token": "shared-tok" }))
        .await;
    let rows = push_rows(&mut t).await;
    assert_eq!(rows.len(), 2, "one row per account");
    assert!(
        rows.iter().any(|r| r.session_hash == session_hash(&a)),
        "account a's row kept"
    );
    assert!(
        rows.iter().any(|r| r.session_hash == session_hash(&b)),
        "account b's row kept"
    );
}

// ------------------------------------------------------------ 3. idempotent upsert

#[tokio::test]
async fn push_duplicate_post_is_idempotent() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-dup").await;
    let r1 = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "tok-dup" }))
        .await;
    assert_eq!(r1.status(), StatusCode::NO_CONTENT, "first POST → 204");
    let r2 = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "tok-dup" }))
        .await;
    assert_eq!(
        r2.status(),
        StatusCode::NO_CONTENT,
        "duplicate POST → 204, not an error"
    );
    let rows = push_rows(&mut t).await;
    assert_eq!(
        rows.len(),
        1,
        "upsert by (account_id, token): never a duplicate row"
    );
}

#[tokio::test]
async fn push_re_registration_updates_session_hash_without_duplicate() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let s1 = t.login("push-relogin").await;
    let s2 = t.login("push-relogin").await; // a second session of the same account
    t.push_post(Some(&s1), serde_json::json!({ "token": "tok-move" }))
        .await;
    let r = t
        .push_post(Some(&s2), serde_json::json!({ "token": "tok-move" }))
        .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "re-registration → 204");
    let rows = push_rows(&mut t).await;
    assert_eq!(rows.len(), 1, "no duplicate row on re-registration");
    assert_eq!(
        rows[0].session_hash,
        session_hash(&s2),
        "session_hash follows the latest registering session"
    );
}

// ------------------------------------------------- 4. validation + the cap of 10

#[tokio::test]
async fn push_post_blank_token_400() {
    let t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-blank").await;
    for bad in ["", " ", "   "] {
        let r = t
            .push_post(Some(&bearer), serde_json::json!({ "token": bad }))
            .await;
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "blank token {bad:?} → 400"
        );
    }
}

#[tokio::test]
async fn push_post_control_char_token_400() {
    let t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-ctl").await;
    for bad in [
        "tok\nen",
        "tok\ten",
        "tok\r\n",
        "tok\u{0}en",
        "\u{7f}",
        "\n",
    ] {
        let r = t
            .push_post(Some(&bearer), serde_json::json!({ "token": bad }))
            .await;
        assert_eq!(
            r.status(),
            StatusCode::BAD_REQUEST,
            "control-char token {bad:?} → 400"
        );
    }
}

#[tokio::test]
async fn push_post_token_at_max_length_accepted() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-max").await;
    let tok = "x".repeat(MAX_TOKEN_LEN);
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": tok.clone() }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "length == boundary → 204"
    );
    let rows = push_rows(&mut t).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].token, tok, "boundary-length token stored verbatim");
}

#[tokio::test]
async fn push_post_oversized_token_400() {
    let t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-oversize").await;
    let r = t
        .push_post(
            Some(&bearer),
            serde_json::json!({ "token": "x".repeat(MAX_TOKEN_LEN + 1) }),
        )
        .await;
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "one char over the boundary → 400"
    );
}

#[tokio::test]
async fn push_post_unicode_token_accepted() {
    // "Without pretending to know FCM's future token format": any visible
    // string is a valid token, including non-ASCII.
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-unicode").await;
    let tok = "fcm-toké-🔥-日本";
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": tok }))
        .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "unicode token → 204");
    let rows = push_rows(&mut t).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].token, tok, "unicode token stored verbatim");
}

#[tokio::test]
async fn push_post_missing_or_nonstring_token_400() {
    let t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-fields").await;
    let r = t.push_post(Some(&bearer), serde_json::json!({})).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "missing token → 400");
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": 42 }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "non-string token → 400"
    );
}

#[tokio::test]
async fn push_post_non_json_body_400() {
    let t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-body").await;
    // No body at all: the route must say which token, not swallow it.
    let client = reqwest::Client::new();
    let r = client
        .post(format!("{}/push/token", t.url()))
        .header("Authorization", format!("Bearer {bearer}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "empty body → 400");
    // Non-JSON bytes under a JSON content type.
    let r = client
        .post(format!("{}/push/token", t.url()))
        .header("Authorization", format!("Bearer {bearer}"))
        .header("Content-Type", "application/json")
        .body("token=not-json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "garbage body → 400");
}

#[tokio::test]
async fn push_eleventh_distinct_token_409() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-cap").await;
    for i in 0..MAX_TOKENS_PER_ACCOUNT {
        let r = t
            .push_post(
                Some(&bearer),
                serde_json::json!({ "token": format!("tok-{i}") }),
            )
            .await;
        assert_eq!(
            r.status(),
            StatusCode::NO_CONTENT,
            "token {i}/{} accepted",
            MAX_TOKENS_PER_ACCOUNT
        );
    }
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "tok-extra" }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::CONFLICT,
        "11th distinct token → 409 (the deterministic cap error)"
    );
    let rows = push_rows(&mut t).await;
    assert_eq!(
        rows.len(),
        MAX_TOKENS_PER_ACCOUNT,
        "the rejected 11th token added no row"
    );
}

#[tokio::test]
async fn push_re_register_existing_token_at_cap_204() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-cap-re").await;
    for i in 0..MAX_TOKENS_PER_ACCOUNT {
        t.push_post(
            Some(&bearer),
            serde_json::json!({ "token": format!("tok-{i}") }),
        )
        .await;
    }
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "tok-0" }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "existing token at cap → 204 (the upsert precedes the cap check)"
    );
    let rows = push_rows(&mut t).await;
    assert_eq!(rows.len(), MAX_TOKENS_PER_ACCOUNT, "no row added at cap");
}

// ------------------------------------------------------------------ 5. DELETE half

#[tokio::test]
async fn push_delete_removes_caller_account_row() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-del").await;
    t.push_post(Some(&bearer), serde_json::json!({ "token": "tok-del" }))
        .await;
    let r = t
        .push_delete(Some(&bearer), serde_json::json!({ "token": "tok-del" }))
        .await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "DELETE existing → 204");
    let rows = push_rows(&mut t).await;
    assert!(rows.is_empty(), "row removed");
}

#[tokio::test]
async fn push_delete_repeat_204() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-del-repeat").await;
    t.push_post(Some(&bearer), serde_json::json!({ "token": "tok-x" }))
        .await;
    t.push_delete(Some(&bearer), serde_json::json!({ "token": "tok-x" }))
        .await;
    let r = t
        .push_delete(Some(&bearer), serde_json::json!({ "token": "tok-x" }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "repeat DELETE → 204, no oracle"
    );
    let rows = push_rows(&mut t).await;
    assert!(rows.is_empty(), "still gone");
}

#[tokio::test]
async fn push_delete_other_account_token_204_non_probing() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let a = t.login("push-probe-a").await;
    let b = t.login("push-probe-b").await; // a different account
    t.push_post(Some(&a), serde_json::json!({ "token": "tok-a" }))
        .await;
    // Account B never registered "tok-a": the DELETE must be indistinguishable
    // from a hit — same status, and B's row set stays untouched.
    let r = t
        .push_delete(Some(&b), serde_json::json!({ "token": "tok-a" }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "other-account/absent token → 204, no oracle"
    );
    let rows = push_rows(&mut t).await;
    assert_eq!(
        rows.len(),
        1,
        "the other account could not read/remove the row"
    );
    assert_eq!(rows[0].token, "tok-a", "row untouched");
}

#[tokio::test]
async fn push_delete_malformed_body_400() {
    let t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-del-bad").await;
    // The DELETE half validates like the POST half: it must say which token.
    let r = t.push_delete(Some(&bearer), serde_json::json!({})).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "missing token → 400");
    let r = t
        .push_delete(Some(&bearer), serde_json::json!({ "token": "   " }))
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "blank token → 400");
    let client = reqwest::Client::new();
    let r = client
        .delete(format!("{}/push/token", t.url()))
        .header("Authorization", format!("Bearer {bearer}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "no body → 400");
}

// ---------------------------------------------------------------- 6. cascade on delete

#[tokio::test]
async fn push_account_deletion_cascades_token_rows() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-cascade").await;
    t.push_post(Some(&bearer), serde_json::json!({ "token": "tok-cascade" }))
        .await;
    delete_account(&mut t, "push-cascade").await;
    let rows = push_rows(&mut t).await;
    assert!(
        rows.is_empty(),
        "account deletion cascades to push_tokens (FK ON DELETE CASCADE)"
    );
}

// ------------------------------------------------ 6b. account reset boundary

#[tokio::test]
async fn push_reset_account_removes_all_its_tokens_only() {
    // `reset_account` is the revocation/reset boundary: it deletes the
    // sessions but RETAINS the account row, so the FK cascade never fires —
    // the reset itself must delete the tokens, or they stay orphaned and
    // keep pinging a phone the user just reset.
    let mut t = TestRelay::spawn_with_push().await.0;
    let x1 = t.login("push-reset-x").await; // account X, session 1
    let x2 = t.login("push-reset-x").await; // account X, session 2
    t.push_post(Some(&x1), serde_json::json!({ "token": "tok-x1" }))
        .await;
    t.push_post(Some(&x2), serde_json::json!({ "token": "tok-x2" }))
        .await;
    let y = t.login("push-reset-y").await; // account Y — must stay untouched
    t.push_post(Some(&y), serde_json::json!({ "token": "tok-y" }))
        .await;
    t.shutdown_all().await; // reset needs the relay stopped (exclusive DB lock)
    peakbot_relay::reset_account(t.db_path(), &t.idp.url, "push-reset-x").expect("reset ok");
    let rows = push_rows(&mut t).await;
    let tokens: Vec<&str> = rows.iter().map(|r| r.token.as_str()).collect();
    assert_eq!(
        tokens,
        vec!["tok-y"],
        "reset deletes ALL of account X's tokens (both sessions); other accounts untouched"
    );
}

// --------------------------------------------------- 7. logout removes its own rows

#[tokio::test]
async fn push_logout_removes_only_that_sessions_tokens() {
    // Logout is this relay's only explicit revocation path (`revoke_session`),
    // so this test covers revocation too: rows tied to the revoked
    // `session_hash` go; every other session's and account's rows stay.
    let mut t = TestRelay::spawn_with_push().await.0;
    let a1 = t.login("push-logout").await; // account X, session 1
    let a2 = t.login("push-logout").await; // account X, session 2
    let b1 = t.login("push-other-acct").await; // account Y
    t.push_post(Some(&a1), serde_json::json!({ "token": "tok-a1" }))
        .await;
    t.push_post(Some(&a2), serde_json::json!({ "token": "tok-a2" }))
        .await;
    t.push_post(Some(&b1), serde_json::json!({ "token": "tok-b1" }))
        .await;
    let r = t.logout(Some(&a1)).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT, "logout → 204");
    let rows = push_rows(&mut t).await;
    let tokens: Vec<&str> = rows.iter().map(|r| r.token.as_str()).collect();
    assert_eq!(tokens.len(), 2, "only the logged-out session's row removed");
    assert!(
        !tokens.contains(&"tok-a1"),
        "logged-out session's token removed"
    );
    assert!(
        tokens.contains(&"tok-a2"),
        "same account, other session: kept"
    );
    assert!(tokens.contains(&"tok-b1"), "other account: kept");
}

// ------------------------------------------------------ 8. expiry alone keeps tokens

#[tokio::test]
async fn push_session_expiry_keeps_tokens() {
    let mut t = TestRelay::spawn_with_push().await.0;
    let bearer = t.login("push-expiry").await;
    t.push_post(Some(&bearer), serde_json::json!({ "token": "tok-keep" }))
        .await;
    // Ordinary idle expiry (the sweeper path, NOT `revoke_session`): the
    // session dies but the closed phone must still receive push later.
    t.sweep_at(now() + peakbot_relay::limits::SESSION_TTL + 1)
        .await;
    // The expired session can no longer register: 401.
    let r = t
        .push_post(Some(&bearer), serde_json::json!({ "token": "tok-2" }))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::UNAUTHORIZED,
        "expired session cannot register new tokens"
    );
    let rows = push_rows(&mut t).await;
    assert_eq!(rows.len(), 1, "session expiry alone does not remove tokens");
    assert_eq!(rows[0].token, "tok-keep", "token survived expiry");
}

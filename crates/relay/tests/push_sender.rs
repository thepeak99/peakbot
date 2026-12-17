#![allow(dead_code)] // shared fake helpers used by a subset of tests (sibling convention)

//! Relay push-sender slice — the real service-account OAuth + FCM HTTP v1
//! sender (contract items 1–6 of the "relay push sender" slice).
//!
//! RED on purpose: none of the production items this file touches exist yet —
//! `push::{FcmPushSender, PushSender, PushError, OUTBOUND_TIMEOUT, FCM_BASE}`
//! (plus the root re-exports common already pins), `config::FcmCredentials`
//! (+ `from_json`), `store::Store::list_push_tokens`, and the
//! `serve_with_push` construct-from-`cfg.fcm` wiring. Until they land this
//! file (and `common`, whose `spawn_with_fcm` feeds the route test) fails to
//! compile — a valid RED for the absent feature.
//!
//! Everything runs against a local fake Google (OAuth token endpoint + FCM v1
//! messages endpoint) and a synthetic in-test RSA keypair — never the real
//! credential file, no network, no sleeps: observation goes through bounded
//! `next_*_call` barriers (harness convention), expiry through scripted
//! `expires_in` values.

mod common;

use common::*;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::extract::Form;
use axum::extract::State;
use axum::extract::rejection::FormRejection;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64U;
use peakbot_relay::FcmPushSender;
use peakbot_relay::PushSender;
use peakbot_relay::config::FcmCredentials;
use peakbot_relay::store;
use sha2::Sha256;
use tokio::sync::mpsc;

/// The one OAuth scope the sender may request — exact, nothing else.
const MESSAGING_SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";
/// The JWT-bearer grant type (RFC 7523 §2.1).
const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
/// Synthetic project / service-account values used by every credential here.
const PROJECT_ID: &str = "test-project";
const CLIENT_EMAIL: &str = "push@test-project.iam.gserviceaccount.com";
/// Test-only sender timeout: the loopback fakes answer in ms, so 500 ms keeps
/// every test fast without touching the production 5 s constant.
const TEST_TIMEOUT: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------- FakeGoogle

/// One recorded OAuth token-endpoint request (form-decoded).
#[derive(Debug, Clone)]
struct OAuthCall {
    /// Every form key received — pins the request to exactly
    /// {grant_type, assertion}, no extra params.
    keys: Vec<String>,
    grant_type: String,
    assertion: String,
}

/// One recorded FCM `messages:send` request.
#[derive(Debug, Clone)]
struct FcmCall {
    path: String,
    authorization: String,
    content_type: Option<String>,
    body: String,
}

/// What the fake OAuth endpoint answers with next.
#[derive(Clone)]
enum OAuthReply {
    /// `{"access_token": …, "token_type": "Bearer", "expires_in": …}`.
    Token(String, u64),
    /// A non-2xx status + JSON body (error paths).
    Error(StatusCode, serde_json::Value),
}

/// What the fake FCM endpoint answers with next.
enum FcmReply {
    Ok(StatusCode, serde_json::Value),
    /// Never answers — parks the handler so the sender's own timeout fires.
    Hold,
}

struct GoogleInner {
    oauth_replies: Mutex<VecDeque<OAuthReply>>,
    fcm_replies: Mutex<VecDeque<FcmReply>>,
}

/// Local fake Google: OAuth token endpoint (`/token`) + FCM v1 messages
/// endpoint (`/v1/*`). Records every request through unbounded channels (the
/// deterministic barrier — no sleeps); scripts replies per test.
#[derive(Clone)]
struct FakeGoogle {
    url: String,
    inner: Arc<GoogleInner>,
    oauth_tx: mpsc::UnboundedSender<OAuthCall>,
    oauth_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<OAuthCall>>>,
    fcm_tx: mpsc::UnboundedSender<FcmCall>,
    fcm_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<FcmCall>>>,
}

impl FakeGoogle {
    /// Start on `127.0.0.1:0`. Default replies: OAuth issues
    /// `at-default` (expires_in 3600); FCM answers 200.
    async fn spawn() -> Self {
        let (oauth_tx, oauth_rx) = mpsc::unbounded_channel();
        let (fcm_tx, fcm_rx) = mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let me = Self {
            url: format!("http://{addr}"),
            inner: Arc::new(GoogleInner {
                oauth_replies: Mutex::new(VecDeque::new()),
                fcm_replies: Mutex::new(VecDeque::new()),
            }),
            oauth_tx,
            oauth_rx: Arc::new(tokio::sync::Mutex::new(oauth_rx)),
            fcm_tx,
            fcm_rx: Arc::new(tokio::sync::Mutex::new(fcm_rx)),
        };
        let app = axum::Router::new()
            .route("/token", post(oauth_token))
            // Wildcard: the `messages:send` colon must not meet matchit.
            .route("/v1/{*rest}", post(fcm_send))
            .with_state(me.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        me
    }

    /// Script the next OAuth reply (empty queue → the default).
    fn push_oauth_reply(&self, reply: OAuthReply) {
        self.inner.oauth_replies.lock().unwrap().push_back(reply);
    }

    /// Script the next FCM reply (empty queue → the default 200).
    fn push_fcm_reply(&self, reply: FcmReply) {
        self.inner.fcm_replies.lock().unwrap().push_back(reply);
    }

    /// The next recorded OAuth request; 5 s timeout = failure (harness convention).
    async fn next_oauth_call(&self) -> OAuthCall {
        let mut rx = self.oauth_rx.lock().await;
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("next_oauth_call: 5 s timeout — the OAuth endpoint was not called")
            .expect("oauth channel closed")
    }

    /// Assert no further OAuth call arrives — the cache / no-extra-auth pin.
    async fn expect_no_more_oauth_calls(&self) {
        let mut rx = self.oauth_rx.lock().await;
        if let Ok(call) = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            panic!("unexpected extra OAuth call: {call:?}");
        }
    }

    /// The next recorded FCM request; 5 s timeout = failure.
    async fn next_fcm_call(&self) -> FcmCall {
        let mut rx = self.fcm_rx.lock().await;
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("next_fcm_call: 5 s timeout — the FCM endpoint was not called")
            .expect("fcm channel closed")
    }

    /// Assert no further FCM request arrives — the one-request-per-send pin.
    async fn expect_no_more_fcm_calls(&self) {
        let mut rx = self.fcm_rx.lock().await;
        if let Ok(call) = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            panic!("unexpected extra FCM call: {call:?}");
        }
    }
}

async fn oauth_token(
    State(st): State<FakeGoogle>,
    form: Result<Form<HashMap<String, String>>, FormRejection>,
) -> Response {
    // An unparseable body still records (empty fields), so the failing test
    // names the assertion mismatch instead of timing out.
    let (keys, grant_type, assertion) = match &form {
        Ok(Form(m)) => (
            m.keys().cloned().collect::<Vec<_>>(),
            m.get("grant_type").cloned().unwrap_or_default(),
            m.get("assertion").cloned().unwrap_or_default(),
        ),
        Err(_) => (Vec::new(), String::new(), String::new()),
    };
    let _ = st.oauth_tx.send(OAuthCall {
        keys,
        grant_type,
        assertion,
    });
    let reply = st
        .inner
        .oauth_replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| OAuthReply::Token("at-default".to_string(), 3600));
    match reply {
        OAuthReply::Token(token, expires_in) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "access_token": token,
                "token_type": "Bearer",
                "expires_in": expires_in,
            })),
        )
            .into_response(),
        OAuthReply::Error(status, body) => (status, Json(body)).into_response(),
    }
}

// No `#[axum::debug_handler]`: this crate builds axum without the `macros`
// feature, and the unresolved attribute also breaks the Handler bound.
async fn fcm_send(
    State(st): State<FakeGoogle>,
    uri: Uri,
    headers: HeaderMap,
    body: String,
) -> Response {
    let _ = st.fcm_tx.send(FcmCall {
        path: uri.path().to_string(),
        authorization: headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string(),
        content_type: headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        body,
    });
    // Scoped lock: std's MutexGuard is !Send, and the Hold arm awaits below —
    // a guard held across that await would make the handler future !Send and
    // break the axum Handler bound.
    let reply = st.inner.fcm_replies.lock().unwrap().pop_front();
    match reply {
        Some(FcmReply::Hold) => {
            // Park forever: only the sender's own timeout can end this.
            let _ = std::future::pending::<()>().await;
            StatusCode::OK.into_response()
        }
        Some(FcmReply::Ok(status, body)) => (status, Json(body)).into_response(),
        None => (
            StatusCode::OK,
            Json(serde_json::json!({"name": "projects/test-project/messages/0"})),
        )
            .into_response(),
    }
}

// ------------------------------------------------------------ test fixtures

/// The synthetic service-account keypair, generated once per test binary.
/// The private key is PEM-encoded into every credential; the fake verifies
/// the sender's JWT signature against the derived public key.
fn test_key() -> &'static (String, rsa::RsaPrivateKey) {
    static KEY: OnceLock<(String, rsa::RsaPrivateKey)> = OnceLock::new();
    KEY.get_or_init(|| {
        // rsa 0.9 uses rand_core 0.6; its re-exported OsRng satisfies it
        // (the FakeIdp pattern).
        let priv_key =
            rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).expect("rsa-2048 keygen");
        use rsa::pkcs8::EncodePrivateKey as _;
        let pem = priv_key
            .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
            .expect("pkcs8 PEM")
            .to_string();
        (pem, priv_key)
    })
}

/// Synthetic service-account credential JSON: real shape, test-local values,
/// `token_uri` pointed at the fake OAuth endpoint. NEVER the real credential
/// file — this suite reads no key material from disk.
fn creds_json(token_uri: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "service_account",
        "project_id": PROJECT_ID,
        "private_key_id": "kid-test-1",
        "private_key": test_key().0,
        "client_email": CLIENT_EMAIL,
        "token_uri": token_uri,
    })
}

/// A fresh temp-dir DB for one test. `Store::open` takes the file under an
/// exclusive lock, so each test owns its own file (one handle per test).
fn open_db() -> (tempfile::TempDir, store::Db) {
    let tmp = tempfile::tempdir().unwrap();
    let store = store::Store::open(&tmp.path().join("relay.db")).expect("open db");
    let db = store::Db::new(store);
    (tmp, db)
}

async fn seed_account(db: &store::Db, subject: &str) -> store::AccountId {
    // Owned: Db::run's closure must be 'static, so the borrow can't escape.
    let subject = subject.to_string();
    db.run(move |s| s.upsert_account("fake", &subject))
        .await
        .expect("db run")
        .expect("upsert_account")
}

/// The account's current token rows (insertion order — deterministic).
async fn rows(db: &store::Db, acct: store::AccountId) -> Vec<String> {
    db.run(move |s| s.list_push_tokens(acct))
        .await
        .expect("db run")
        .expect("list_push_tokens")
}

/// A base URL whose port has no listener: connection refused, immediately.
fn dead_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    format!("http://{addr}")
}

/// The production constructor under test: parsed credentials + the store +
/// a bounded outbound timeout + the FCM base URL (the fake, in tests).
fn build_sender(fake: &FakeGoogle, db: store::Db) -> FcmPushSender {
    let creds = FcmCredentials::from_json(&creds_json(&format!("{}/token", fake.url)).to_string())
        .expect("valid synthetic credentials");
    FcmPushSender::new(creds, db, TEST_TIMEOUT, &fake.url).expect("sender construction")
}

/// The decoded JWT header + claims and whether the RS256 signature verifies
/// against the test keypair's public key (existing deps: rsa + sha2).
fn verify_assertion(assertion: &str) -> (serde_json::Value, serde_json::Value, bool) {
    let mut parts = assertion.split('.');
    let header_b64 = parts.next().unwrap_or("");
    let claims_b64 = parts.next().unwrap_or("");
    let sig_b64 = parts.next().unwrap_or("");
    let header: serde_json::Value =
        serde_json::from_slice(&B64U.decode(header_b64).expect("b64 header")).unwrap();
    let claims: serde_json::Value =
        serde_json::from_slice(&B64U.decode(claims_b64).expect("b64 claims")).unwrap();
    let sig_bytes = B64U.decode(sig_b64).expect("b64 signature");
    let sig = rsa::pkcs1v15::Signature::try_from(sig_bytes.as_slice()).expect("signature shape");
    let key = test_key();
    let vk = rsa::pkcs1v15::VerifyingKey::<Sha256>::new(rsa::RsaPublicKey::from(&key.1));
    use rsa::signature::Verifier as _;
    let input = format!("{header_b64}.{claims_b64}");
    let ok = vk.verify(input.as_bytes(), &sig).is_ok();
    (header, claims, ok)
}

// ------------------------------------------------------- 1. credential parsing

#[test]
fn service_account_missing_required_field_fails_startup() {
    // The four required fields; each one absent must fail before serving.
    for missing in ["project_id", "client_email", "private_key", "token_uri"] {
        let mut value = creds_json("https://oauth.example.com/token");
        value.as_object_mut().unwrap().remove(missing);
        assert!(
            FcmCredentials::from_json(&value.to_string()).is_err(),
            "credential JSON without {missing} must fail"
        );
    }
    // Non-object JSON is malformed, same as the stage-1 file-level tests.
    for body in ["[]", "\"a string\"", "42", "null"] {
        assert!(
            FcmCredentials::from_json(body).is_err(),
            "credential JSON {body} must fail"
        );
    }
}

#[test]
fn service_account_blank_required_field_fails_startup() {
    for blank in ["project_id", "client_email", "private_key", "token_uri"] {
        let mut value = creds_json("https://oauth.example.com/token");
        value[blank] = serde_json::json!("");
        assert!(
            FcmCredentials::from_json(&value.to_string()).is_err(),
            "credential JSON with blank {blank} must fail"
        );
    }
}

#[test]
fn valid_service_account_exposes_project_id_client_email_token_uri() {
    let token_uri = "https://oauth.example.com/token";
    let creds = FcmCredentials::from_json(&creds_json(token_uri).to_string())
        .expect("valid service account parses");
    assert_eq!(creds.project_id, PROJECT_ID);
    assert_eq!(creds.client_email, CLIENT_EMAIL);
    assert_eq!(creds.token_uri, token_uri);
    assert!(
        !creds.private_key.is_empty(),
        "the private key is retained for signing"
    );
}

#[test]
fn credentials_debug_redacts_private_key() {
    let creds =
        FcmCredentials::from_json(&creds_json("https://oauth.example.com/token").to_string())
            .expect("valid service account parses");
    let dbg = format!("{:?}", creds);
    assert!(
        !dbg.contains("BEGIN PRIVATE KEY"),
        "Debug must redact the private key, got: {dbg}"
    );
    // A mid-PEM fragment is the secret: no base64 body line may leak either.
    let body_line = test_key().0.lines().nth(1).unwrap();
    assert!(
        !dbg.contains(body_line),
        "Debug must not leak key material: {dbg}"
    );
}

#[test]
fn malformed_private_key_fails_sender_construction() {
    // Stage 1 pins non-blank at the config boundary; PEM validity is a
    // sender-construction concern (the key is only parsed when signing).
    let mut value = creds_json("https://oauth.example.com/token");
    value["private_key"] = serde_json::json!("not a pem at all");
    let creds = FcmCredentials::from_json(&value.to_string()).expect("non-blank key passes config");
    let (_tmp, db) = open_db();
    let err = FcmPushSender::new(creds, db, TEST_TIMEOUT, "http://127.0.0.1:1").unwrap_err();
    let shown = format!("{err:?}");
    assert!(
        !shown.contains("not a pem at all") && !shown.contains("BEGIN"),
        "the construction error must not echo key material: {shown}"
    );
}

// ------------------------------------------------------------------- 2. OAuth

#[tokio::test]
async fn oauth_request_is_form_encoded_jwt_bearer_grant_with_exactly_two_fields() {
    let fake = FakeGoogle::spawn().await;
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-grant").await;
    let sender = build_sender(&fake, db);
    sender.send(acct, "tok-grant").await.expect("send succeeds");
    let call = fake.next_oauth_call().await;
    let mut keys = call.keys;
    keys.sort();
    assert_eq!(
        keys,
        ["assertion", "grant_type"],
        "the OAuth request carries exactly the two JWT-bearer form fields"
    );
    assert_eq!(
        call.grant_type, JWT_BEARER_GRANT,
        "grant_type must be the JWT-bearer grant"
    );
    fake.expect_no_more_oauth_calls().await;
}

#[tokio::test]
async fn oauth_assertion_is_rs256_with_iss_aud_exact_scope_and_sane_times() {
    let fake = FakeGoogle::spawn().await;
    let token_uri = format!("{}/token", fake.url);
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-claims").await;
    let sender = build_sender(&fake, db);
    sender
        .send(acct, "tok-claims")
        .await
        .expect("send succeeds");
    let call = fake.next_oauth_call().await;
    let (header, claims, sig_ok) = verify_assertion(&call.assertion);
    assert_eq!(
        header["alg"],
        serde_json::json!("RS256"),
        "the assertion is an RS256 JWT"
    );
    assert_eq!(header["typ"], serde_json::json!("JWT"));
    assert!(
        sig_ok,
        "the RS256 signature must verify against the credential's public key"
    );
    assert_eq!(
        claims["iss"],
        serde_json::json!(CLIENT_EMAIL),
        "iss is the service account"
    );
    assert_eq!(
        claims["aud"],
        serde_json::json!(token_uri),
        "aud is the token_uri"
    );
    assert_eq!(
        claims["scope"],
        serde_json::json!(MESSAGING_SCOPE),
        "scope is exactly the Firebase messaging scope"
    );
    let now = now();
    let iat = claims["iat"].as_u64().expect("iat claim");
    assert!(
        iat + 120 >= now && iat <= now + 120,
        "iat must be ~now, got {iat} (now {now})"
    );
    let exp = claims["exp"].as_u64().expect("exp claim");
    assert!(exp > iat, "exp must be after iat, got exp={exp} iat={iat}");
    assert!(exp - iat <= 86_400, "exp must not exceed 24 h past iat");
    assert!(exp - iat >= 60, "exp must give at least a minute of life");
}

#[tokio::test]
async fn oauth_access_token_is_cached_and_reused_across_sends() {
    let fake = FakeGoogle::spawn().await;
    fake.push_oauth_reply(OAuthReply::Token("at-cached-1".to_string(), 3600));
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-cache").await;
    let sender = build_sender(&fake, db);
    sender.send(acct, "tok-c1").await.expect("send 1");
    sender.send(acct, "tok-c2").await.expect("send 2");
    let c1 = fake.next_fcm_call().await;
    let c2 = fake.next_fcm_call().await;
    assert_eq!(c1.authorization, "Bearer at-cached-1");
    assert_eq!(
        c2.authorization, "Bearer at-cached-1",
        "the valid cached token is reused across sends"
    );
    let o1 = fake.next_oauth_call().await;
    assert!(!o1.assertion.is_empty(), "the cache miss did authenticate");
    fake.expect_no_more_oauth_calls().await; // exactly one OAuth round-trip
    fake.expect_no_more_fcm_calls().await;
}

#[tokio::test]
async fn oauth_access_token_refreshed_when_expired() {
    // expires_in 0: any margin (≥ 0) makes the token expired the moment it
    // is cached, so the next send must re-authenticate — no sleep needed.
    let fake = FakeGoogle::spawn().await;
    fake.push_oauth_reply(OAuthReply::Token("at-exp-1".to_string(), 0));
    fake.push_oauth_reply(OAuthReply::Token("at-exp-2".to_string(), 3600));
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-expired").await;
    let sender = build_sender(&fake, db);
    sender.send(acct, "tok-e1").await.expect("send 1");
    sender.send(acct, "tok-e2").await.expect("send 2");
    let c1 = fake.next_fcm_call().await;
    let c2 = fake.next_fcm_call().await;
    assert_eq!(c1.authorization, "Bearer at-exp-1");
    assert_eq!(
        c2.authorization, "Bearer at-exp-2",
        "the expired token is refreshed on the next send"
    );
    let o1 = fake.next_oauth_call().await;
    let o2 = fake.next_oauth_call().await;
    assert!(!o1.assertion.is_empty() && !o2.assertion.is_empty());
    fake.expect_no_more_oauth_calls().await;
}

#[tokio::test]
async fn oauth_access_token_refreshed_when_near_expiry() {
    // expires_in 1: inside any sane expiry margin (≥ 1 s) the token is
    // near-expiry at cache time, so the next send must re-authenticate.
    let fake = FakeGoogle::spawn().await;
    fake.push_oauth_reply(OAuthReply::Token("at-near-1".to_string(), 1));
    fake.push_oauth_reply(OAuthReply::Token("at-near-2".to_string(), 3600));
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-near").await;
    let sender = build_sender(&fake, db);
    sender.send(acct, "tok-n1").await.expect("send 1");
    sender.send(acct, "tok-n2").await.expect("send 2");
    let c1 = fake.next_fcm_call().await;
    let c2 = fake.next_fcm_call().await;
    assert_eq!(c1.authorization, "Bearer at-near-1");
    assert_eq!(
        c2.authorization, "Bearer at-near-2",
        "the near-expiry token is refreshed on the next send"
    );
    // Both sends had to authenticate; drain the two expected grants before
    // asserting there are no further calls.
    let o1 = fake.next_oauth_call().await;
    let o2 = fake.next_oauth_call().await;
    assert!(!o1.assertion.is_empty() && !o2.assertion.is_empty());
    fake.expect_no_more_oauth_calls().await;
}

#[tokio::test]
async fn sender_debug_redacts_access_token_private_key_and_fcm_token() {
    let fake = FakeGoogle::spawn().await;
    fake.push_oauth_reply(OAuthReply::Token("at-debug-secret".to_string(), 3600));
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-dbg").await;
    let sender = build_sender(&fake, db);
    sender
        .send(acct, "fcm-tok-debug-secret")
        .await
        .expect("send succeeds");
    let dbg = format!("{:?}", sender);
    assert!(
        !dbg.contains("at-debug-secret"),
        "Debug must redact the cached access token, got: {dbg}"
    );
    assert!(
        !dbg.contains("fcm-tok-debug-secret"),
        "Debug must not echo the FCM registration token: {dbg}"
    );
    assert!(
        !dbg.contains("BEGIN PRIVATE KEY"),
        "Debug must redact the private key: {dbg}"
    );
}

// ----------------------------------------------------------------------- 3. FCM

#[tokio::test]
async fn fcm_post_targets_projects_path_with_bearer_and_exact_message_shape() {
    let fake = FakeGoogle::spawn().await;
    fake.push_oauth_reply(OAuthReply::Token("at-shape".to_string(), 3600));
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-shape").await;
    let sender = build_sender(&fake, db);
    sender
        .send(acct, "fcm-tok-shape")
        .await
        .expect("send succeeds");
    let call = fake.next_fcm_call().await;
    assert_eq!(
        call.path, "/v1/projects/test-project/messages:send",
        "FCM HTTP v1 messages:send path"
    );
    assert_eq!(call.authorization, "Bearer at-shape");
    assert_eq!(
        call.content_type.as_deref(),
        Some("application/json"),
        "the FCM POST is JSON"
    );
    // The whole body: one generic message for the supplied token, nothing
    // else — no data, no account/convo/outcome/extra metadata (exact
    // equality pins all of that at once).
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&call.body).expect("json body"),
        serde_json::json!({
            "message": {
                "token": "fcm-tok-shape",
                "notification": {
                    "title": "PeakBot",
                    "body": "Turn ended",
                    "channel_id": "peakbot_push"
                },
                "android": { "priority": "HIGH" },
                "ttl": "300s",
                "collapse_key": "turn-end"
            }
        })
    );
    fake.expect_no_more_fcm_calls().await; // exactly one request per send
    // The single send authenticated once; drain that expected grant before
    // asserting there are no further OAuth calls.
    let o = fake.next_oauth_call().await;
    assert!(!o.assertion.is_empty());
    fake.expect_no_more_oauth_calls().await;
}

#[tokio::test]
async fn fcm_2xx_returns_ok_without_retry() {
    let fake = FakeGoogle::spawn().await;
    fake.push_fcm_reply(FcmReply::Ok(
        StatusCode::OK,
        serde_json::json!({"name": "projects/test-project/messages/1"}),
    ));
    fake.push_fcm_reply(FcmReply::Ok(
        StatusCode::NO_CONTENT,
        serde_json::Value::Null,
    ));
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-2xx").await;
    let sender = build_sender(&fake, db);
    sender.send(acct, "tok-2xx-1").await.expect("200 → Ok");
    sender.send(acct, "tok-2xx-2").await.expect("204 → Ok");
    let c1 = fake.next_fcm_call().await;
    let c2 = fake.next_fcm_call().await;
    assert!(c1.body.contains("tok-2xx-1"));
    assert!(c2.body.contains("tok-2xx-2"));
    fake.expect_no_more_fcm_calls().await; // no retry after success
}

// --------------------------------------------------------------- 4. error paths

#[tokio::test]
async fn fcm_401_403_429_500_return_err_without_retry_or_delete() {
    let fake = FakeGoogle::spawn().await;
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::INTERNAL_SERVER_ERROR,
    ] {
        fake.push_fcm_reply(FcmReply::Ok(
            status,
            serde_json::json!({"error": {"message": "echo fcm-tok-err at-err"}}),
        ));
    }
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-err").await;
    db.run(move |s| s.upsert_push_token(acct, "tok-err", [0u8; 32]))
        .await
        .expect("db run")
        .expect("upsert_push_token");
    let sender = build_sender(&fake, db.clone());
    for _ in 0..4 {
        sender
            .send(acct, "tok-err")
            .await
            .expect_err("non-2xx FCM → Err");
    }
    // Exactly one FCM request per send — no retry on any status.
    for _ in 0..4 {
        let _ = fake.next_fcm_call().await;
    }
    fake.expect_no_more_fcm_calls().await;
    // None of these deletes: the row survives every one.
    assert_eq!(rows(&db, acct).await, vec!["tok-err".to_string()]);
}

#[tokio::test]
async fn fcm_network_error_returns_err_and_retains_row() {
    let fake = FakeGoogle::spawn().await;
    // A base URL whose port has no listener: connection refused, immediately.
    let dead = dead_port();
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-net").await;
    db.run(move |s| s.upsert_push_token(acct, "tok-net", [0u8; 32]))
        .await
        .expect("db run")
        .expect("upsert_push_token");
    let creds = FcmCredentials::from_json(&creds_json(&format!("{}/token", fake.url)).to_string())
        .expect("valid credentials");
    let sender = FcmPushSender::new(creds, db.clone(), TEST_TIMEOUT, &dead).expect("sender");
    sender
        .send(acct, "tok-net")
        .await
        .expect_err("network error → Err");
    assert_eq!(
        rows(&db, acct).await,
        vec!["tok-net".to_string()],
        "a network error retains the row"
    );
}

#[tokio::test]
async fn outbound_timeout_is_bounded_by_constructor_timeout() {
    let fake = FakeGoogle::spawn().await;
    fake.push_fcm_reply(FcmReply::Hold); // never answers
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-to").await;
    let sender = build_sender(&fake, db);
    // The sender's own 500 ms bound must fire — the outer 3 s bound only
    // catches a sender that ignores its constructor timeout.
    let err = tokio::time::timeout(Duration::from_secs(3), sender.send(acct, "tok-to"))
        .await
        .expect("the sender honours its constructor timeout")
        .expect_err("a held response → Err via the outbound timeout");
    let _ = err;
}

#[test]
fn production_outbound_timeout_is_five_seconds() {
    assert_eq!(
        peakbot_relay::push::OUTBOUND_TIMEOUT,
        Duration::from_secs(5),
        "the production outbound timeout is 5 s"
    );
    assert_eq!(
        peakbot_relay::push::FCM_BASE,
        "https://fcm.googleapis.com",
        "the production FCM base is fcm.googleapis.com"
    );
}

#[tokio::test]
async fn error_never_echoes_fcm_token_access_token_or_private_key() {
    let fake = FakeGoogle::spawn().await;
    fake.push_oauth_reply(OAuthReply::Token("at-echo".to_string(), 3600));
    // The 500 body echoes every secret the sender knows — none may surface.
    fake.push_fcm_reply(FcmReply::Ok(
        StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::json!({
            "error": {"message": "fcm-tok-echo failed with at-echo and -----BEGIN PRIVATE KEY-----"}
        }),
    ));
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-echo").await;
    let sender = build_sender(&fake, db);
    let err = sender
        .send(acct, "fcm-tok-echo")
        .await
        .expect_err("500 → Err");
    let shown = format!("{err:?}");
    let inner = err.0.clone();
    for needle in ["fcm-tok-echo", "at-echo", "BEGIN PRIVATE KEY"] {
        assert!(
            !shown.contains(needle),
            "PushError Debug must not echo {needle:?}, got: {shown}"
        );
        assert!(
            !inner.contains(needle),
            "PushError must not echo {needle:?}, got: {inner}"
        );
    }
    // The credential JSON itself never appears in the error either.
    let creds_str = creds_json(&format!("{}/token", fake.url)).to_string();
    assert!(
        !shown.contains(&creds_str),
        "the error must not echo the credential JSON: {shown}"
    );
}

#[tokio::test]
async fn oauth_error_body_is_not_blindly_propagated() {
    let fake = FakeGoogle::spawn().await;
    fake.push_oauth_reply(OAuthReply::Error(
        StatusCode::BAD_REQUEST,
        serde_json::json!({
            "error": "invalid_grant",
            "error_description": "marker-at-secret bad assertion"
        }),
    ));
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-oauth-err").await;
    let sender = build_sender(&fake, db);
    let err = sender
        .send(acct, "tok-oe")
        .await
        .expect_err("OAuth 400 → Err");
    let shown = format!("{err:?}");
    assert!(
        !shown.contains("marker-at-secret"),
        "the OAuth error body must not be blindly propagated, got: {shown}"
    );
    assert!(!shown.contains("BEGIN PRIVATE KEY"));
    fake.expect_no_more_fcm_calls().await; // FCM never reached
}

// ------------------------------------------------------------------- 5. deletes

#[tokio::test]
async fn unregistered_response_deletes_only_that_account_token_row() {
    let fake = FakeGoogle::spawn().await;
    fake.push_fcm_reply(FcmReply::Ok(
        StatusCode::BAD_REQUEST,
        serde_json::json!({"error": {"code": 400, "message": "Token is unregistered", "status": "UNREGISTERED"}}),
    ));
    let (_tmp, db) = open_db();
    let acct_a = seed_account(&db, "n-unreg-a").await;
    let acct_b = seed_account(&db, "n-unreg-b").await;
    for (acct, tok) in [
        (acct_a, "tok-unreg-del"),
        (acct_a, "tok-unreg-keep"),
        (acct_b, "tok-unreg-b"),
    ] {
        let tok = tok.to_string();
        db.run(move |s| s.upsert_push_token(acct, &tok, [0u8; 32]))
            .await
            .expect("db run")
            .expect("upsert_push_token");
    }
    let sender = build_sender(&fake, db.clone());
    sender
        .send(acct_a, "tok-unreg-del")
        .await
        .expect_err("UNREGISTERED → Err (the route still answers 204)");
    assert_eq!(
        rows(&db, acct_a).await,
        vec!["tok-unreg-keep".to_string()],
        "UNREGISTERED deletes exactly that (account_id, token)"
    );
    assert_eq!(
        rows(&db, acct_b).await,
        vec!["tok-unreg-b".to_string()],
        "other accounts' rows survive"
    );
}

#[tokio::test]
async fn invalid_argument_response_deletes_only_that_account_token_row() {
    let fake = FakeGoogle::spawn().await;
    fake.push_fcm_reply(FcmReply::Ok(
        StatusCode::BAD_REQUEST,
        serde_json::json!({"error": {"code": 400, "message": "Invalid token", "status": "INVALID_ARGUMENT"}}),
    ));
    let (_tmp, db) = open_db();
    let acct_a = seed_account(&db, "n-invarg-a").await;
    let acct_b = seed_account(&db, "n-invarg-b").await;
    for (acct, tok) in [
        (acct_a, "tok-invarg-del"),
        (acct_a, "tok-invarg-keep"),
        (acct_b, "tok-invarg-b"),
    ] {
        let tok = tok.to_string();
        db.run(move |s| s.upsert_push_token(acct, &tok, [0u8; 32]))
            .await
            .expect("db run")
            .expect("upsert_push_token");
    }
    let sender = build_sender(&fake, db.clone());
    sender
        .send(acct_a, "tok-invarg-del")
        .await
        .expect_err("INVALID_ARGUMENT → Err");
    assert_eq!(
        rows(&db, acct_a).await,
        vec!["tok-invarg-keep".to_string()],
        "INVALID_ARGUMENT deletes exactly that (account_id, token)"
    );
    assert_eq!(
        rows(&db, acct_b).await,
        vec!["tok-invarg-b".to_string()],
        "other accounts' rows survive"
    );
}

#[tokio::test]
async fn other_400_status_retains_row() {
    let fake = FakeGoogle::spawn().await;
    // A 400 that is neither UNREGISTERED nor INVALID_ARGUMENT retains:
    // INTERNAL, OUT_OF_RANGE, a status-less 400 and an empty 400 all behave
    // the same.
    for body in [
        serde_json::json!({"error": {"status": "INTERNAL"}}),
        serde_json::json!({"error": {"status": "OUT_OF_RANGE"}}),
        serde_json::json!({"error": {"message": "no status here"}}),
        serde_json::json!({}),
    ] {
        fake.push_fcm_reply(FcmReply::Ok(StatusCode::BAD_REQUEST, body));
    }
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-other400").await;
    db.run(move |s| s.upsert_push_token(acct, "tok-other", [0u8; 32]))
        .await
        .expect("db run")
        .expect("upsert_push_token");
    let sender = build_sender(&fake, db.clone());
    for _ in 0..4 {
        sender
            .send(acct, "tok-other")
            .await
            .expect_err("non-token-specific 400 → Err");
    }
    assert_eq!(
        rows(&db, acct).await,
        vec!["tok-other".to_string()],
        "other 400 statuses retain the row"
    );
}

// -------------------------------------------------------------------- 6. wiring

#[tokio::test]
async fn real_sender_satisfies_dyn_push_sender_trait() {
    let fake = FakeGoogle::spawn().await;
    let (_tmp, db) = open_db();
    let acct = seed_account(&db, "n-dyn").await;
    let sender = build_sender(&fake, db.clone());
    // The pinned dyn-compatible shape: Arc<dyn PushSender> coerces and the
    // trait object sends (this is how serve_with_push holds senders).
    let dyn_sender: Arc<dyn peakbot_relay::PushSender> = Arc::new(sender);
    dyn_sender
        .send(acct, "tok-dyn")
        .await
        .expect("send through the trait object");
    let call = fake.next_fcm_call().await;
    assert!(call.body.contains("tok-dyn"));
    fake.expect_no_more_fcm_calls().await;
}

#[tokio::test]
async fn notify_route_with_cfg_fcm_serves_204_and_sender_runs_oauth() {
    let fake = FakeGoogle::spawn().await;
    // Production wiring: cfg.fcm set, NO injected sender — serve_with_push
    // constructs the real FcmPushSender from cfg.fcm. The FCM side uses the
    // production constant base (unreachable from tests) and the route answers
    // 204 whatever it does; the OAuth side hits the fake and must carry a
    // valid RS256 assertion.
    let creds = creds_json(&format!("{}/token", fake.url)).to_string();
    let mut t = TestRelay::spawn_with_fcm(&creds).await;
    let a = t.login("n-real-sender").await;
    let r = t
        .push_post(Some(&a), serde_json::json!({"token": "fcm-tok-route"}))
        .await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "push routes exist once cfg.fcm configures a sender"
    );
    let r = t.push_notify(Some(&a), None).await;
    assert_eq!(
        r.status(),
        StatusCode::NO_CONTENT,
        "notify answers 204 whatever the FCM side does"
    );
    let call = fake.next_oauth_call().await;
    let (header, claims, sig_ok) = verify_assertion(&call.assertion);
    assert_eq!(header["alg"], serde_json::json!("RS256"));
    assert!(
        sig_ok,
        "the route-driven sender signs with the credential key"
    );
    assert_eq!(
        claims["scope"],
        serde_json::json!(MESSAGING_SCOPE),
        "the route-driven sender requests the messaging scope"
    );
    fake.expect_no_more_oauth_calls().await;
    t.shutdown_all().await;
}

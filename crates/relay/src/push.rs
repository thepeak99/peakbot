//! Generic Android push sending: service-account OAuth + FCM HTTP v1.
//!
//! One notification shape only ("PeakBot / Turn ended"), one request per
//! token, no retries and no persisted event log. Errors are typed and carry
//! no tokens, key material or upstream response bodies.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::Duration;

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde::Serialize;
use zeroize::Zeroizing;

use crate::config::FcmCredentials;
use crate::store::{AccountId, Db};

/// Production outbound ceiling for one send (OAuth + FCM combined).
pub const OUTBOUND_TIMEOUT: Duration = Duration::from_secs(5);
/// Production FCM HTTP v1 base URL.
pub const FCM_BASE: &str = "https://fcm.googleapis.com";

const MESSAGING_SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";
const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const ASSERTION_LIFETIME: Duration = Duration::from_secs(3600);
/// Refresh a little before Google's stated expiry to avoid racing it.
const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// A failed push send. The message is always safe to log: it never carries
/// the FCM token, access token, private key or upstream body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushError(pub String);

impl std::fmt::Display for PushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PushError {}

/// Dyn-compatible sender held by the HTTP state (boxed future so tests can
/// inject a fake behind `Arc<dyn PushSender>`).
pub trait PushSender: Send + Sync {
    fn send<'a>(
        &'a self,
        account: AccountId,
        token: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), PushError>> + Send + 'a>>;
}

struct CachedToken {
    value: Zeroizing<String>,
    expires_at: tokio::time::Instant,
}

/// Real FCM HTTP v1 sender: signs a JWT-bearer OAuth assertion with the
/// service-account key, caches the access token, and posts one generic
/// notification per FCM token.
pub struct FcmPushSender {
    project_id: String,
    client_email: String,
    token_uri: String,
    base_url: String,
    signing_key: EncodingKey,
    http: reqwest::Client,
    db: Db,
    timeout: Duration,
    cached: Mutex<Option<CachedToken>>,
}

impl std::fmt::Debug for FcmPushSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FcmPushSender")
            .field("project_id", &self.project_id)
            .field("client_email", &self.client_email)
            .field("token_uri", &self.token_uri)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct AssertionClaims<'a> {
    iss: &'a str,
    aud: &'a str,
    scope: &'a str,
    iat: u64,
    exp: u64,
}

impl FcmPushSender {
    /// Parse the signing key and build the HTTP client. Fails for a malformed
    /// PEM without echoing it.
    pub fn new(
        creds: FcmCredentials,
        db: Db,
        timeout: Duration,
        base_url: &str,
    ) -> Result<Self, PushError> {
        let FcmCredentials {
            project_id,
            client_email,
            private_key,
            token_uri,
        } = creds;
        let private_key = Zeroizing::new(private_key);
        let signing_key = EncodingKey::from_rsa_pem(private_key.as_bytes())
            .map_err(|_| PushError("invalid fcm private key".into()))?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| PushError("fcm http client".into()))?;
        Ok(Self {
            project_id,
            client_email,
            token_uri,
            base_url: base_url.trim_end_matches('/').to_string(),
            signing_key,
            http,
            db,
            timeout,
            cached: Mutex::new(None),
        })
    }

    fn assertion(&self) -> Result<String, PushError> {
        let now = crate::now_secs();
        let claims = AssertionClaims {
            iss: &self.client_email,
            aud: &self.token_uri,
            scope: MESSAGING_SCOPE,
            iat: now,
            exp: now + ASSERTION_LIFETIME.as_secs(),
        };
        jsonwebtoken::encode(&Header::new(Algorithm::RS256), &claims, &self.signing_key)
            .map_err(|_| PushError("fcm assertion signing failed".into()))
    }

    async fn access_token(&self) -> Result<Zeroizing<String>, PushError> {
        {
            let guard = self.cached.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.as_ref()
                && tokio::time::Instant::now() + EXPIRY_MARGIN < cached.expires_at
            {
                return Ok(cached.value.clone());
            }
        }
        let assertion = Zeroizing::new(self.assertion()?);
        let resp = self
            .http
            .post(&self.token_uri)
            .form(&[
                ("grant_type", JWT_BEARER_GRANT),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|_| PushError("oauth transport error".into()))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(PushError(format!("oauth status {}", status.as_u16())));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|_| PushError("oauth response error".into()))?;
        let token = body
            .get("access_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| PushError("oauth response missing access_token".into()))?;
        let expires_in = body
            .get("expires_in")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| PushError("oauth response missing expires_in".into()))?;
        let value = Zeroizing::new(token.to_string());
        let expires_at = tokio::time::Instant::now() + Duration::from_secs(expires_in);
        *self.cached.lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedToken {
            value: value.clone(),
            expires_at,
        });
        Ok(value)
    }

    async fn send_now(&self, account: AccountId, token: &str) -> Result<(), PushError> {
        let access = self.access_token().await?;
        let url = format!(
            "{}/v1/projects/{}/messages:send",
            self.base_url, self.project_id
        );
        let body = serde_json::json!({
            "message": {
                "token": token,
                "notification": {
                    "title": "PeakBot",
                    "body": "Turn ended",
                    "channel_id": "peakbot_push"
                },
                "android": { "priority": "HIGH" },
                "ttl": "300s",
                "collapse_key": "turn-end"
            }
        });
        let resp = self
            .http
            .post(&url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", access.as_str()),
            )
            .json(&body)
            .send()
            .await
            .map_err(|_| PushError("fcm transport error".into()))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        // Only the machine-readable status is inspected; the body may echo
        // secrets and is never surfaced.
        let body: serde_json::Value = resp.json().await.unwrap_or(serde_json::Value::Null);
        let error_status = body
            .get("error")
            .and_then(|e| e.get("status"))
            .and_then(|s| s.as_str());
        match error_status {
            Some("UNREGISTERED") | Some("INVALID_ARGUMENT") => {
                let db = self.db.clone();
                let token = token.to_string();
                if !matches!(
                    db.run(move |s| s.delete_push_token(account, &token)).await,
                    Ok(Ok(()))
                ) {
                    tracing::error!("push: token delete failed");
                }
                Err(PushError("fcm token rejected".into()))
            }
            _ => Err(PushError(format!("fcm status {}", status.as_u16()))),
        }
    }
}

impl PushSender for FcmPushSender {
    fn send<'a>(
        &'a self,
        account: AccountId,
        token: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), PushError>> + Send + 'a>> {
        Box::pin(async move {
            match tokio::time::timeout(self.timeout, self.send_now(account, token)).await {
                Ok(r) => r,
                Err(_) => Err(PushError("fcm outbound timeout".into())),
            }
        })
    }
}

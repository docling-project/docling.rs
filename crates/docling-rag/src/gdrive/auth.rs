//! Google credentials (#1361): the OAuth 2.0 authorization-code flow with
//! PKCE behind "Connect Google Drive", and service-account keys (a signed
//! JWT exchanged for a token) for shared drives and unattended servers.
//!
//! Only the long-lived secret is stored — the refresh token, or the
//! service account's private key — sealed under `RAG_MASTER_KEY`
//! ([`crate::connections`]); access tokens live in memory for their hour.

use crate::{RagError, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Read-only access to the files the account can see: what indexing needs,
/// nothing that could change the Drive.
pub const SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";

/// A connection's stored secret.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credentials {
    /// From the consent flow. The client secret is not stored with it: the
    /// configured one (`google.client_secret`) is used at refresh time.
    OAuth {
        client_id: String,
        refresh_token: String,
    },
    /// A service account's JSON key (the fields used from it).
    ServiceAccount {
        client_email: String,
        private_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_uri: Option<String>,
        /// Domain-wide delegation: the user to act as.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<String>,
    },
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Credentials::OAuth { client_id, .. } => f
                .debug_struct("OAuth")
                .field("client_id", client_id)
                .finish_non_exhaustive(),
            Credentials::ServiceAccount { client_email, .. } => f
                .debug_struct("ServiceAccount")
                .field("client_email", client_email)
                .finish_non_exhaustive(),
        }
    }
}

impl Credentials {
    /// A service account from its downloaded JSON key, checked to sign.
    pub fn service_account(key: &serde_json::Value, subject: Option<String>) -> Result<Self> {
        let field = |name: &str| {
            key.get(name)
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| RagError::config(format!("service account key has no '{name}'")))
        };
        if key.get("type").and_then(|v| v.as_str()) != Some("service_account") {
            return Err(RagError::config(
                "not a service account key (its \"type\" must be \"service_account\")",
            ));
        }
        let creds = Credentials::ServiceAccount {
            client_email: field("client_email")?,
            private_key: field("private_key")?,
            token_uri: key
                .get("token_uri")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            subject: subject.filter(|s| !s.trim().is_empty()),
        };
        if let Credentials::ServiceAccount { private_key, .. } = &creds {
            rsa_key(private_key)?;
        }
        Ok(creds)
    }

    /// `oauth` or `service_account`.
    pub fn kind(&self) -> &'static str {
        match self {
            Credentials::OAuth { .. } => "oauth",
            Credentials::ServiceAccount { .. } => "service_account",
        }
    }
}

/// Where tokens come from, and the OAuth client in force.
#[derive(Clone, Debug)]
pub struct OAuthClient {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub auth_url: String,
    pub token_url: String,
    /// `{public url}/oauth/callback`.
    pub redirect_uri: String,
}

impl OAuthClient {
    /// The client of `cfg`.
    pub fn from_config(cfg: &crate::RagConfig) -> Self {
        OAuthClient {
            client_id: cfg.google_client_id.clone(),
            client_secret: cfg.google_client_secret.clone(),
            auth_url: cfg.google_auth_url.clone(),
            token_url: cfg.google_token_url.clone(),
            redirect_uri: format!("{}/oauth/callback", cfg.public_base_url()),
        }
    }

    fn id(&self) -> Result<&str> {
        self.client_id.as_deref().ok_or_else(|| {
            RagError::config(
                "no Google OAuth client: set google.client_id and google.client_secret \
                 (RAG_GOOGLE_CLIENT_ID / RAG_GOOGLE_CLIENT_SECRET)",
            )
        })
    }

    fn secret(&self) -> Result<&str> {
        self.client_secret
            .as_deref()
            .ok_or_else(|| RagError::config("no Google OAuth client secret (google.client_secret)"))
    }

    /// The consent page URL for a pending authorization.
    pub fn consent_url(&self, state: &str, challenge: &str) -> Result<String> {
        let mut url = reqwest::Url::parse(&self.auth_url)
            .map_err(|e| RagError::config(format!("bad Google auth URL: {e}")))?;
        url.query_pairs_mut()
            .append_pair("client_id", self.id()?)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", SCOPE)
            // A refresh token every time, also for an account that consented
            // before (Google only sends one on the first consent otherwise).
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent")
            .append_pair("include_granted_scopes", "true")
            .append_pair("state", state)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url.into())
    }

    /// Exchange the callback's code for the connection's credentials.
    pub async fn exchange(
        &self,
        http: &reqwest::Client,
        code: &str,
        verifier: &str,
    ) -> Result<Credentials> {
        let client_id = self.id()?.to_string();
        let resp = http
            .post(&self.token_url)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("client_id", &client_id),
                ("client_secret", self.secret()?),
                ("redirect_uri", &self.redirect_uri),
                ("code_verifier", verifier),
            ])
            .send()
            .await?;
        let token: TokenResponse = token_response(resp).await?;
        let refresh_token = token.refresh_token.ok_or_else(|| {
            RagError::Auth("Google returned no refresh token; connect again".into())
        })?;
        Ok(Credentials::OAuth {
            client_id,
            refresh_token,
        })
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    expires_in: Option<u64>,
    refresh_token: Option<String>,
}

/// A token endpoint's answer, its errors classified: `invalid_grant` (a
/// revoked or expired grant) and `invalid_client` / `unauthorized_client`
/// are [`RagError::Auth`] — retrying will not help.
async fn token_response(resp: reqwest::Response) -> Result<TokenResponse> {
    let status = resp.status();
    let body = resp.text().await?;
    if status.is_success() {
        return serde_json::from_str(&body)
            .map_err(|e| RagError::Http(format!("Google token response: {e}")));
    }
    let err: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let code = err["error"].as_str().unwrap_or("");
    let detail = err["error_description"].as_str().unwrap_or(code);
    match code {
        "invalid_grant" | "invalid_client" | "unauthorized_client" | "access_denied" => {
            Err(RagError::Auth(format!(
                "Google refused the credentials ({code}: {detail}); connect the account again"
            )))
        }
        _ => Err(RagError::Http(format!(
            "Google token endpoint answered {status}: {}",
            if detail.is_empty() { &body } else { detail }
        ))),
    }
}

/// Access tokens of one connection, refreshed when they expire.
pub struct TokenSource {
    creds: Credentials,
    client: OAuthClient,
    http: reqwest::Client,
    cached: Mutex<Option<(String, Instant)>>,
}

impl TokenSource {
    pub fn new(creds: Credentials, client: OAuthClient, http: reqwest::Client) -> Self {
        TokenSource {
            creds,
            client,
            http,
            cached: Mutex::new(None),
        }
    }

    /// A valid access token (cached until a minute before it expires).
    pub async fn token(&self) -> Result<String> {
        if let Some((t, until)) = self.cached.lock().unwrap().as_ref() {
            if Instant::now() < *until {
                return Ok(t.clone());
            }
        }
        let resp = match &self.creds {
            Credentials::OAuth {
                client_id,
                refresh_token,
            } => {
                self.http
                    .post(&self.client.token_url)
                    .form(&[
                        ("grant_type", "refresh_token"),
                        ("refresh_token", refresh_token),
                        ("client_id", client_id),
                        ("client_secret", self.client.secret()?),
                    ])
                    .send()
                    .await?
            }
            Credentials::ServiceAccount {
                client_email,
                private_key,
                token_uri,
                subject,
            } => {
                // The key's own token_uri is Google's; the configured one
                // wins so a test double or a proxy sees it too.
                let aud = if self.client.token_url.is_empty() {
                    token_uri.as_deref().unwrap_or_default().to_string()
                } else {
                    self.client.token_url.clone()
                };
                let assertion =
                    service_account_jwt(client_email, private_key, subject.as_deref(), &aud)?;
                self.http
                    .post(&aud)
                    .form(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                        ("assertion", &assertion),
                    ])
                    .send()
                    .await?
            }
        };
        let token = token_response(resp).await?;
        let access = token
            .access_token
            .ok_or_else(|| RagError::Http("Google token response has no access_token".into()))?;
        let life = Duration::from_secs(token.expires_in.unwrap_or(3600).saturating_sub(60).max(30));
        *self.cached.lock().unwrap() = Some((access.clone(), Instant::now() + life));
        Ok(access)
    }

    /// Forget the cached token (the API refused it).
    pub fn invalidate(&self) {
        *self.cached.lock().unwrap() = None;
    }
}

/// The RSA key of a PKCS#8 PEM (`-----BEGIN PRIVATE KEY-----`).
fn rsa_key(pem: &str) -> Result<ring::signature::RsaKeyPair> {
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|e| RagError::config(format!("service account private_key is not PEM: {e}")))?;
    ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|e| {
        RagError::config(format!(
            "service account private_key is not a PKCS#8 RSA key: {e}"
        ))
    })
}

/// The signed assertion a service account trades for a token (RFC 7523).
fn service_account_jwt(
    email: &str,
    private_key: &str,
    subject: Option<&str>,
    audience: &str,
) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let mut claims = serde_json::json!({
        "iss": email,
        "scope": SCOPE,
        "aud": audience,
        "iat": now,
        "exp": now + 3600,
    });
    if let Some(sub) = subject {
        claims["sub"] = serde_json::json!(sub);
    }
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims)?);
    let signing_input = format!("{header}.{payload}");
    let key = rsa_key(private_key)?;
    let mut sig = vec![0u8; key.public().modulus_len()];
    key.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signing_input.as_bytes(),
        &mut sig,
    )
    .map_err(|_| RagError::config("signing the service account assertion failed"))?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

/// `n` random bytes, URL-safe base64.
pub fn random_token(n: usize) -> String {
    use ring::rand::SecureRandom;
    let mut bytes = vec![0u8; n];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system RNG works");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// A PKCE verifier and its S256 challenge (RFC 7636).
pub fn pkce() -> (String, String) {
    let verifier = random_token(48);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// How long a started authorization waits for its callback.
const PENDING_TTL: Duration = Duration::from_secs(15 * 60);

/// An authorization started and not yet called back.
pub struct Pending {
    /// The name the connection will get.
    pub name: String,
    pub verifier: String,
    started: Instant,
}

/// The authorizations in flight, by their `state`.
#[derive(Default)]
pub struct PendingAuths {
    map: Mutex<HashMap<String, Pending>>,
}

impl PendingAuths {
    /// Start one: its `state` and PKCE challenge.
    pub fn start(&self, name: String) -> (String, String) {
        let state = random_token(24);
        let (verifier, challenge) = pkce();
        let mut map = self.map.lock().unwrap();
        map.retain(|_, p| p.started.elapsed() < PENDING_TTL);
        map.insert(
            state.clone(),
            Pending {
                name,
                verifier,
                started: Instant::now(),
            },
        );
        (state, challenge)
    }

    /// Take the authorization a callback's `state` names (once).
    pub fn take(&self, state: &str) -> Option<Pending> {
        let mut map = self.map.lock().unwrap();
        map.remove(state)
            .filter(|p| p.started.elapsed() < PENDING_TTL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_the_s256_of_the_verifier() {
        let (v, c) = pkce();
        assert!(v.len() >= 43, "RFC 7636: 43..128 characters");
        assert_eq!(c, URL_SAFE_NO_PAD.encode(Sha256::digest(v.as_bytes())));
    }

    #[test]
    fn a_pending_authorization_is_taken_once() {
        let p = PendingAuths::default();
        let (state, _) = p.start("drive".into());
        assert_eq!(p.take(&state).unwrap().name, "drive");
        assert!(p.take(&state).is_none());
        assert!(p.take("forged").is_none());
    }

    #[test]
    fn credentials_do_not_print_their_secret() {
        let c = Credentials::OAuth {
            client_id: "id".into(),
            refresh_token: "very-secret".into(),
        };
        assert!(!format!("{c:?}").contains("very-secret"));
    }
}

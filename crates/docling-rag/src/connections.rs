//! Connections (#1361): an account a collection reads its source through —
//! a Google Drive account authorized in the browser, or a service account.
//! The entry ([`Connection`]) is plain; its secret (the refresh token, the
//! private key) is stored apart and sealed under `RAG_MASTER_KEY`, and is
//! never returned by the API.

use crate::gdrive::auth::{Credentials, OAuthClient};
use crate::gdrive::DriveClient;
use crate::meta::{self, MetaStore};
use crate::secrets::Cipher;
use crate::{RagError, Result};
use serde::{Deserialize, Serialize};

/// Meta kind of the connection entries.
pub const KIND: &str = "connection";
/// Meta kind of their sealed secrets.
const SECRET_KIND: &str = "connection_secret";

/// The connectors a connection may be for.
pub const KINDS: &[&str] = &["gdrive"];

/// An authorized account.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub name: String,
    /// `gdrive`.
    pub kind: String,
    /// `oauth` or `service_account`.
    pub auth: String,
    /// The account it acts as (its e-mail), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// `ok`, or `error` once its credentials were refused.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Connection {
    /// A new Drive connection.
    pub fn new(name: &str, creds: &Credentials, account: Option<String>) -> Self {
        let now = crate::model::now_rfc3339();
        Connection {
            id: crate::model::new_id(),
            name: name.trim().to_string(),
            kind: "gdrive".into(),
            auth: creds.kind().into(),
            account,
            state: "ok".into(),
            last_error: None,
            created_at: now.clone(),
            updated_at: now,
        }
    }
}

fn cipher_or_refuse(cipher: Option<&Cipher>) -> Result<&Cipher> {
    cipher.ok_or_else(|| {
        RagError::config(
            "RAG_MASTER_KEY is not set: connection credentials are stored sealed under it",
        )
    })
}

/// Store a connection with its credentials.
pub async fn create(
    meta: &dyn MetaStore,
    cipher: Option<&Cipher>,
    c: &Connection,
    creds: &Credentials,
) -> Result<()> {
    let sealed = cipher_or_refuse(cipher)?.seal(&serde_json::to_string(creds)?)?;
    meta.meta_put(SECRET_KIND, &c.id, &serde_json::json!(sealed))
        .await?;
    meta::put_typed(meta, KIND, &c.id, c).await
}

pub async fn list(meta: &dyn MetaStore) -> Result<Vec<Connection>> {
    meta::list_typed(meta, KIND).await
}

pub async fn get(meta: &dyn MetaStore, id: &str) -> Result<Option<Connection>> {
    meta::get_typed(meta, KIND, id).await
}

pub async fn put(meta: &dyn MetaStore, c: &Connection) -> Result<()> {
    meta::put_typed(meta, KIND, &c.id, c).await
}

/// Remove a connection and its secret.
pub async fn delete(meta: &dyn MetaStore, id: &str) -> Result<()> {
    meta.meta_delete(SECRET_KIND, id).await?;
    meta.meta_delete(KIND, id).await
}

/// A connection's credentials, opened.
pub async fn credentials(
    meta: &dyn MetaStore,
    cipher: Option<&Cipher>,
    id: &str,
) -> Result<Credentials> {
    let sealed = meta
        .meta_get(SECRET_KIND, id)
        .await?
        .and_then(|v| v.as_str().map(str::to_string))
        .ok_or_else(|| RagError::config(format!("connection '{id}' has no stored credentials")))?;
    let plain = cipher_or_refuse(cipher)?.open(&sealed)?;
    Ok(serde_json::from_str(&plain)?)
}

/// Record whether a connection's credentials work; `true` when its state
/// changed (so the caller announces it).
pub async fn set_state(meta: &dyn MetaStore, id: &str, error: Option<&str>) -> Result<bool> {
    let Some(mut c) = get(meta, id).await? else {
        return Ok(false);
    };
    let state = if error.is_some() { "error" } else { "ok" };
    if c.state == state && c.last_error.as_deref() == error {
        return Ok(false);
    }
    c.state = state.into();
    c.last_error = error.map(str::to_string);
    c.updated_at = crate::model::now_rfc3339();
    put(meta, &c).await?;
    Ok(true)
}

/// A Drive client for a stored connection, under the settings in force.
pub async fn drive_client(app: &crate::app::App, id: &str) -> Result<DriveClient> {
    let Some(c) = get(app.meta.as_ref(), id).await? else {
        return Err(RagError::config(format!("no connection '{id}'")));
    };
    if c.kind != "gdrive" {
        return Err(RagError::config(format!(
            "connection '{id}' is not a Google Drive connection"
        )));
    }
    let creds = credentials(app.meta.as_ref(), app.settings.cipher(), id).await?;
    let cfg = app.pipeline().config().clone();
    let bus = app.bus.clone();
    let cid = id.to_string();
    Ok(
        DriveClient::new(creds, OAuthClient::from_config(&cfg), &cfg.google_api_url)?
            .with_throttle_hook(std::sync::Arc::new(move |path, delay| {
                bus.publish(crate::events::Event::new(
                    "source.throttled",
                    serde_json::json!({
                        "connection": cid,
                        "request": path,
                        "wait_ms": delay.as_millis() as u64,
                    }),
                ));
            })),
    )
}

/// Note the outcome of a call made with a connection: a refused credential
/// marks it `error` and is announced (`connection.error`); a success after
/// that marks it `ok` again (`connection.restored`).
pub async fn record<T>(app: &crate::app::App, id: &str, outcome: &Result<T>) {
    let error = match outcome {
        Err(RagError::Auth(msg)) => Some(msg.clone()),
        Err(_) => return, // not about the credentials
        Ok(_) => None,
    };
    match set_state(app.meta.as_ref(), id, error.as_deref()).await {
        Ok(true) => {
            let ev = match &error {
                Some(e) => crate::events::Event::new(
                    "connection.error",
                    serde_json::json!({ "connection": id, "error": e }),
                ),
                None => crate::events::Event::new(
                    "connection.restored",
                    serde_json::json!({ "connection": id }),
                ),
            };
            app.bus.publish(ev);
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(connection = id, error = %e, "connection state not stored"),
    }
}

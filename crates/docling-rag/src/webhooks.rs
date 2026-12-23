//! Outgoing webhooks (#1359): every event of the bus ([`crate::events`])
//! POSTed as JSON to the URLs that subscribed to its type, signed so the
//! receiver can tell it came from this server.
//!
//! A delivery carries:
//!
//! - `X-Docling-Event`: the event type;
//! - `X-Docling-Delivery`: the delivery id (unique per attempt series);
//! - `X-Docling-Timestamp`: Unix seconds;
//! - `X-Docling-Signature`: `sha256=` + hex HMAC-SHA256 over
//!   `"{timestamp}.{body}"` with the webhook's secret ([`sign`]). Check it
//!   with a constant-time compare, and reject old timestamps to stop
//!   replays.
//!
//! A response other than 2xx, or no response within 10 s, is retried with
//! exponential backoff — five attempts in all — and then recorded as failed.
//! The last [`KEEP_DELIVERIES`] deliveries of each webhook are kept
//! (`GET /api/webhooks/{id}/deliveries`). Secrets are stored sealed
//! ([`crate::secrets`]), so webhooks need `RAG_MASTER_KEY`.

use crate::events::{self, Event, EventBus};
use crate::meta::{self, MetaStore};
use crate::secrets::Cipher;
use crate::{RagError, Result};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Meta kind of the webhook entries.
const KIND: &str = "webhook";

/// Deliveries kept per webhook.
pub const KEEP_DELIVERIES: usize = 50;

/// Attempts per delivery.
pub const ATTEMPTS: u32 = 5;

/// A stored webhook. `secret` is sealed.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredWebhook {
    id: String,
    url: String,
    events: Vec<String>,
    secret: String,
    enabled: bool,
    #[serde(default)]
    description: Option<String>,
    created_at: String,
    updated_at: String,
}

/// A webhook as the API shows it: never its secret.
#[derive(Debug, Clone, Serialize)]
pub struct Webhook {
    pub id: String,
    pub url: String,
    pub events: Vec<String>,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<&StoredWebhook> for Webhook {
    fn from(s: &StoredWebhook) -> Self {
        Webhook {
            id: s.id.clone(),
            url: s.url.clone(),
            events: s.events.clone(),
            enabled: s.enabled,
            description: s.description.clone(),
            created_at: s.created_at.clone(),
            updated_at: s.updated_at.clone(),
        }
    }
}

/// Create / update fields; absent ones keep their value (on create: `events`
/// defaults to `["*"]`, a missing `secret` is generated and returned once).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct WebhookInput {
    pub url: Option<String>,
    pub events: Option<Vec<String>>,
    pub secret: Option<String>,
    pub enabled: Option<bool>,
    pub description: Option<String>,
}

/// One delivery's outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delivery {
    pub id: String,
    pub event_id: String,
    pub event_type: String,
    /// `delivered` or `failed`.
    pub status: String,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: String,
}

/// `sha256=` + hex HMAC-SHA256 of `"{timestamp}.{body}"` under `secret`.
pub fn sign(secret: &str, timestamp: u64, body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256=");
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn delivery_kind(webhook_id: &str) -> String {
    format!("webhook_delivery:{webhook_id}")
}

fn validate_url(url: &str) -> Result<String> {
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(RagError::config(
            "webhook url must start with http:// or https://",
        ));
    }
    reqwest::Url::parse(url).map_err(|e| RagError::config(format!("invalid webhook url: {e}")))?;
    Ok(url.to_string())
}

fn validate_events(events: Vec<String>) -> Result<Vec<String>> {
    let events: Vec<String> = events
        .into_iter()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty())
        .collect();
    if events.is_empty() {
        return Err(RagError::config(
            "webhook events must not be empty (use \"*\" for all)",
        ));
    }
    Ok(events)
}

/// The webhooks of a server: stored in [`MetaStore`], held decrypted in
/// memory for the dispatcher.
pub struct Webhooks {
    meta: Arc<dyn MetaStore>,
    cipher: Option<Cipher>,
    /// Each webhook with its opened secret.
    active: RwLock<Vec<(StoredWebhook, String)>>,
    client: reqwest::Client,
    /// The first retry's wait; it doubles per attempt.
    backoff: Duration,
}

impl Webhooks {
    /// Load the stored webhooks. One whose secret does not open (the master
    /// key changed) is kept but never delivered to, with a warning.
    pub async fn load(meta: Arc<dyn MetaStore>, cipher: Option<Cipher>) -> Result<Self> {
        let stored: Vec<StoredWebhook> = meta::list_typed(meta.as_ref(), KIND).await?;
        let hooks = Self::empty(meta, cipher);
        let mut active = Vec::new();
        for w in stored {
            match hooks.cipher.as_ref().map(|c| c.open(&w.secret)) {
                Some(Ok(secret)) => active.push((w, secret)),
                Some(Err(e)) => tracing::warn!(webhook = %w.id, error = %e, "webhook disabled"),
                None => tracing::warn!(
                    webhook = %w.id,
                    "webhook disabled: RAG_MASTER_KEY is not set, its secret cannot be opened"
                ),
            }
        }
        *hooks.active.write().unwrap() = active;
        Ok(hooks)
    }

    /// No webhook loaded yet (a fresh table).
    pub fn empty(meta: Arc<dyn MetaStore>, cipher: Option<Cipher>) -> Self {
        let backoff = docling_core::env::parse::<u64>("RAG_WEBHOOK_BACKOFF_MS")
            .map(Duration::from_millis)
            .unwrap_or(Duration::from_secs(1));
        Webhooks {
            meta,
            cipher,
            active: RwLock::new(Vec::new()),
            // No redirects: the address an API-key holder registered is the
            // one that is called. Followed, a public receiver could answer
            // `302` to an address inside the network (a metadata service, an
            // admin port) and have the server POST there instead — and a 3xx
            // is no delivery anyway, so it is recorded as a failed attempt.
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
            backoff,
        }
    }

    /// Every stored webhook.
    pub async fn list(&self) -> Result<Vec<Webhook>> {
        let stored: Vec<StoredWebhook> = meta::list_typed(self.meta.as_ref(), KIND).await?;
        Ok(stored.iter().map(Webhook::from).collect())
    }

    /// One webhook.
    pub async fn get(&self, id: &str) -> Result<Option<Webhook>> {
        let w: Option<StoredWebhook> = meta::get_typed(self.meta.as_ref(), KIND, id).await?;
        Ok(w.as_ref().map(Webhook::from))
    }

    fn cipher(&self) -> Result<&Cipher> {
        self.cipher.as_ref().ok_or_else(|| {
            RagError::config(
                "webhooks need RAG_MASTER_KEY: their signing secrets are stored encrypted",
            )
        })
    }

    /// Create a webhook; returns it and its secret (shown once).
    pub async fn create(&self, input: WebhookInput) -> Result<(Webhook, String)> {
        let cipher = self.cipher()?;
        let url = validate_url(input.url.as_deref().unwrap_or_default())?;
        let events = validate_events(input.events.unwrap_or_else(|| vec!["*".into()]))?;
        let secret = match input.secret.filter(|s| !s.trim().is_empty()) {
            Some(s) => s,
            None => format!(
                "whsec_{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ),
        };
        let now = crate::model::now_rfc3339();
        let stored = StoredWebhook {
            id: crate::model::new_id(),
            url,
            events,
            secret: cipher.seal(&secret)?,
            enabled: input.enabled.unwrap_or(true),
            description: input.description,
            created_at: now.clone(),
            updated_at: now,
        };
        meta::put_typed(self.meta.as_ref(), KIND, &stored.id, &stored).await?;
        let view = Webhook::from(&stored);
        self.active.write().unwrap().push((stored, secret.clone()));
        Ok((view, secret))
    }

    /// Update a webhook; `None` when it does not exist.
    pub async fn update(&self, id: &str, input: WebhookInput) -> Result<Option<Webhook>> {
        let Some(mut stored): Option<StoredWebhook> =
            meta::get_typed(self.meta.as_ref(), KIND, id).await?
        else {
            return Ok(None);
        };
        let cipher = self.cipher()?;
        let mut secret = cipher.open(&stored.secret)?;
        if let Some(url) = input.url {
            stored.url = validate_url(&url)?;
        }
        if let Some(events) = input.events {
            stored.events = validate_events(events)?;
        }
        if let Some(s) = input.secret.filter(|s| !s.trim().is_empty()) {
            stored.secret = cipher.seal(&s)?;
            secret = s;
        }
        if let Some(enabled) = input.enabled {
            stored.enabled = enabled;
        }
        if input.description.is_some() {
            stored.description = input.description;
        }
        stored.updated_at = crate::model::now_rfc3339();
        meta::put_typed(self.meta.as_ref(), KIND, id, &stored).await?;
        let view = Webhook::from(&stored);
        let mut active = self.active.write().unwrap();
        active.retain(|(w, _)| w.id != id);
        active.push((stored, secret));
        Ok(Some(view))
    }

    /// Delete a webhook and its delivery log; `false` when it did not exist.
    pub async fn delete(&self, id: &str) -> Result<bool> {
        let existed = self.meta.meta_get(KIND, id).await?.is_some();
        self.meta.meta_delete(KIND, id).await?;
        self.meta.meta_delete_kind(&delivery_kind(id)).await?;
        self.active.write().unwrap().retain(|(w, _)| w.id != id);
        Ok(existed)
    }

    /// A webhook's recent deliveries, newest first.
    pub async fn deliveries(&self, id: &str) -> Result<Vec<Delivery>> {
        let mut list: Vec<Delivery> =
            meta::list_typed(self.meta.as_ref(), &delivery_kind(id)).await?;
        list.reverse();
        Ok(list)
    }

    /// Send one `webhook.test` event to a webhook now — once, no retries —
    /// and record the delivery (#1362's "Test" button); `None` for an
    /// unknown id. A paused webhook is tested too.
    pub async fn test(&self, id: &str) -> Result<Option<Delivery>> {
        let target = self
            .active
            .read()
            .unwrap()
            .iter()
            .find(|(w, _)| w.id == id)
            .cloned();
        let Some((hook, secret)) = target else {
            return Ok(None);
        };
        let event = Event::new(
            "webhook.test",
            serde_json::json!({ "webhook": id, "message": "a test delivery from docling-rag" }),
        );
        let body = serde_json::to_vec(&event)?;
        let delivery = self.deliver(&hook, &secret, &event, &body, 1).await;
        self.record(id, &delivery).await?;
        Ok(Some(delivery))
    }

    /// Forward every event of `bus` to the matching webhooks until the bus
    /// closes. Each delivery runs on its own task, so a slow endpoint holds
    /// up neither the bus nor the other webhooks.
    pub fn spawn_dispatcher(self: &Arc<Self>, bus: &EventBus) -> tokio::task::JoinHandle<()> {
        let mut rx = bus.subscribe();
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(event) => this.dispatch(event),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(missed = n, "webhook dispatcher fell behind; events dropped")
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    fn dispatch(self: &Arc<Self>, event: Event) {
        let targets: Vec<(StoredWebhook, String)> = self
            .active
            .read()
            .unwrap()
            .iter()
            .filter(|(w, _)| w.enabled && w.events.iter().any(|p| events::matches(p, &event.kind)))
            .cloned()
            .collect();
        if targets.is_empty() {
            return;
        }
        let body = match serde_json::to_vec(&event) {
            Ok(b) => Arc::new(b),
            Err(_) => return,
        };
        for (hook, secret) in targets {
            let this = self.clone();
            let body = body.clone();
            let event = event.clone();
            tokio::spawn(async move {
                let delivery = this.deliver(&hook, &secret, &event, &body, ATTEMPTS).await;
                if let Err(e) = this.record(&hook.id, &delivery).await {
                    tracing::warn!(webhook = %hook.id, error = %e, "failed to record delivery");
                }
            });
        }
    }

    async fn deliver(
        &self,
        hook: &StoredWebhook,
        secret: &str,
        event: &Event,
        body: &[u8],
        max_attempts: u32,
    ) -> Delivery {
        let id = crate::model::new_id();
        let started_at = crate::model::now_rfc3339();
        let (mut status_code, mut error) = (None, None);
        let mut attempts = 0;
        let mut wait = self.backoff;
        while attempts < max_attempts {
            attempts += 1;
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let sent = self
                .client
                .post(&hook.url)
                .header("Content-Type", "application/json")
                .header("User-Agent", "docling-rag-webhooks")
                .header("X-Docling-Event", &event.kind)
                .header("X-Docling-Delivery", &id)
                .header("X-Docling-Timestamp", ts.to_string())
                .header("X-Docling-Signature", sign(secret, ts, body))
                .body(body.to_vec())
                .send()
                .await;
            match sent {
                Ok(resp) if resp.status().is_success() => {
                    return Delivery {
                        id,
                        event_id: event.id.clone(),
                        event_type: event.kind.clone(),
                        status: "delivered".into(),
                        attempts,
                        status_code: Some(resp.status().as_u16()),
                        error: None,
                        started_at,
                        finished_at: crate::model::now_rfc3339(),
                    };
                }
                Ok(resp) => {
                    status_code = Some(resp.status().as_u16());
                    error = Some(format!("endpoint answered {}", resp.status()));
                }
                Err(e) => {
                    status_code = None;
                    error = Some(e.to_string());
                }
            }
            if attempts < max_attempts {
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
        }
        tracing::warn!(webhook = %hook.id, event = %event.kind, error = ?error, "webhook delivery failed");
        Delivery {
            id,
            event_id: event.id.clone(),
            event_type: event.kind.clone(),
            status: "failed".into(),
            attempts,
            status_code,
            error,
            started_at,
            finished_at: crate::model::now_rfc3339(),
        }
    }

    async fn record(&self, webhook_id: &str, d: &Delivery) -> Result<()> {
        let kind = delivery_kind(webhook_id);
        // Keyed by finish time first so the list sorts chronologically.
        meta::put_typed(
            self.meta.as_ref(),
            &kind,
            &format!("{}-{}", d.finished_at, d.id),
            d,
        )
        .await?;
        let all = self.meta.meta_list(&kind).await?;
        if all.len() > KEEP_DELIVERIES {
            for (key, _) in &all[..all.len() - KEEP_DELIVERIES] {
                self.meta.meta_delete(&kind, key).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_is_hmac_sha256_over_timestamp_and_body() {
        // RFC 4231 test case 2 shape: HMAC-SHA256("Jefe", "what do ya want for nothing?").
        let sig = sign("Jefe", 0, b"what do ya want for nothing?");
        // The message signed is "0." + body, so it differs from the RFC vector,
        // but it is stable and hex.
        assert!(sig.starts_with("sha256="));
        assert_eq!(sig.len(), 7 + 64);
        assert_eq!(sig, sign("Jefe", 0, b"what do ya want for nothing?"));
        assert_ne!(sig, sign("Jefe", 1, b"what do ya want for nothing?"));
        assert_ne!(sig, sign("Jeff", 0, b"what do ya want for nothing?"));
    }

    #[test]
    fn signature_is_the_hmac_of_timestamp_dot_body() {
        // The Wikipedia HMAC-SHA256 vector checks the primitive …
        let mut mac = Hmac::<Sha256>::new_from_slice(b"key").unwrap();
        mac.update(b"The quick brown fox jumps over the lazy dog");
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        assert_eq!(
            hex(&mac.finalize().into_bytes()),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
        // … and `sign` is it over "{ts}.{body}", hex, behind `sha256=`.
        let mut mac = Hmac::<Sha256>::new_from_slice(b"key").unwrap();
        mac.update(b"1700000000.{\"type\":\"x\"}");
        assert_eq!(
            sign("key", 1_700_000_000, br#"{"type":"x"}"#),
            format!("sha256={}", hex(&mac.finalize().into_bytes()))
        );
    }

    #[tokio::test]
    async fn webhooks_need_the_master_key_and_validate_input() {
        let meta: Arc<dyn MetaStore> = Arc::new(crate::meta::MemoryMeta::new());
        let none = Webhooks::load(meta.clone(), None).await.unwrap();
        assert!(none
            .create(WebhookInput {
                url: Some("https://example.com/hook".into()),
                ..Default::default()
            })
            .await
            .is_err());

        let cipher = Cipher::from_passphrase("a sufficiently long key").unwrap();
        let hooks = Webhooks::load(meta.clone(), Some(cipher)).await.unwrap();
        assert!(hooks
            .create(WebhookInput {
                url: Some("ftp://example.com".into()),
                ..Default::default()
            })
            .await
            .is_err());
        let (w, secret) = hooks
            .create(WebhookInput {
                url: Some("https://example.com/hook".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(w.events, ["*"]);
        assert!(secret.starts_with("whsec_"));
        // Stored sealed, never in clear.
        let raw = meta.meta_get(KIND, &w.id).await.unwrap().unwrap();
        assert!(!raw.to_string().contains(&secret));
        assert!(hooks.delete(&w.id).await.unwrap());
        assert!(hooks.list().await.unwrap().is_empty());
    }
}

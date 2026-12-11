//! Google Drive (#1361): the REST v3 calls a Drive collection needs —
//! folder listings, the change feed, downloads and Google-format exports —
//! with the account's token, and the backoff Drive asks for.
//!
//! Requests that Drive throttles (429, 403 `rateLimitExceeded` /
//! `userRateLimitExceeded`) and transient 5xx answers are retried with
//! exponential backoff, `Retry-After` honoured; each wait is reported to
//! [`DriveClient::on_throttle`] so the server publishes it as an event. A
//! 401 refreshes the token once.

pub mod auth;

use crate::{RagError, Result};
use auth::{Credentials, OAuthClient, TokenSource};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

/// The fields a listing asks for, per file.
const FILE_FIELDS: &str = "id,name,mimeType,parents,size,md5Checksum,modifiedTime,\
                           webViewLink,owners(displayName,emailAddress),trashed,driveId";

/// A folder's MIME type.
pub const FOLDER: &str = "application/vnd.google-apps.folder";

/// Google's own formats and what they are exported as: Docs, Sheets and
/// Slides as their Office equivalents, which docling converts. Other Google
/// types (Forms, Drawings, Sites, shortcuts…) have no document to index.
pub fn export_format(mime: &str) -> Option<(&'static str, &'static str)> {
    match mime {
        "application/vnd.google-apps.document" => Some((
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "docx",
        )),
        "application/vnd.google-apps.spreadsheet" => Some((
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "xlsx",
        )),
        "application/vnd.google-apps.presentation" => Some((
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "pptx",
        )),
        _ => None,
    }
}

/// One file as Drive describes it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveFile {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub parents: Vec<String>,
    /// A decimal string; none for Google formats and folders.
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub md5_checksum: Option<String>,
    #[serde(default)]
    pub modified_time: Option<String>,
    #[serde(default)]
    pub web_view_link: Option<String>,
    #[serde(default)]
    pub owners: Vec<Owner>,
    #[serde(default)]
    pub trashed: bool,
    #[serde(default)]
    pub drive_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Owner {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub email_address: Option<String>,
}

impl DriveFile {
    pub fn is_folder(&self) -> bool {
        self.mime_type == FOLDER
    }

    pub fn size_bytes(&self) -> Option<u64> {
        self.size.as_deref().and_then(|s| s.parse().ok())
    }
}

/// One entry of the change feed.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    #[serde(default)]
    pub file_id: Option<String>,
    #[serde(default)]
    pub removed: bool,
    #[serde(default)]
    pub file: Option<DriveFile>,
}

/// A page of changes and where the feed continues.
pub struct ChangePage {
    pub changes: Vec<Change>,
    /// The next page of this pass.
    pub next_page: Option<String>,
    /// The cursor to keep once the pass is done.
    pub new_start: Option<String>,
}

/// A folder the picker shows.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FolderEntry {
    pub id: String,
    pub name: String,
    /// `folder` or `shared_drive`.
    pub kind: &'static str,
}

/// What the client reports when Drive makes it wait.
pub type ThrottleHook = Arc<dyn Fn(&str, Duration) + Send + Sync>;

/// A Drive API client for one connection.
#[derive(Clone)]
pub struct DriveClient {
    http: reqwest::Client,
    base: String,
    tokens: Arc<TokenSource>,
    on_throttle: Option<ThrottleHook>,
    /// The first backoff (doubled each retry).
    backoff: Duration,
    retries: u32,
}

impl DriveClient {
    /// A client for `creds` against `api_url` (`https://www.googleapis.com`).
    pub fn new(creds: Credentials, client: OAuthClient, api_url: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(600))
            .build()?;
        Ok(DriveClient {
            tokens: Arc::new(TokenSource::new(creds, client, http.clone())),
            http,
            base: api_url.trim_end_matches('/').to_string(),
            on_throttle: None,
            backoff: Duration::from_millis(
                docling_core::env::parse::<u64>("RAG_GDRIVE_BACKOFF_MS").unwrap_or(1000),
            ),
            retries: 6,
        })
    }

    /// Report every throttled wait to `hook`.
    pub fn with_throttle_hook(mut self, hook: ThrottleHook) -> Self {
        self.on_throttle = Some(hook);
        self
    }

    /// A token now: checks the credentials (and surfaces a revoked grant).
    pub async fn token(&self) -> Result<String> {
        self.tokens.token().await
    }

    /// GET `path` with `query`, retried as Drive asks.
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<reqwest::Response> {
        let url = format!("{}{path}", self.base);
        let mut refreshed = false;
        let mut attempt = 0u32;
        loop {
            let token = self.tokens.token().await?;
            let resp = self
                .http
                .get(&url)
                .query(query)
                .bearer_auth(&token)
                .send()
                .await;
            let resp = match resp {
                Ok(r) => r,
                Err(e) if attempt < self.retries && (e.is_timeout() || e.is_connect()) => {
                    attempt += 1;
                    self.wait(path, attempt, None).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            if status.as_u16() == 401 && !refreshed {
                self.tokens.invalidate();
                refreshed = true;
                continue;
            }
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(Duration::from_secs);
            let body = resp.text().await.unwrap_or_default();
            let throttled = status.as_u16() == 429
                || (status.as_u16() == 403
                    && (body.contains("ateLimitExceeded") || body.contains("rateLimit")));
            if (throttled || status.is_server_error()) && attempt < self.retries {
                attempt += 1;
                self.wait(path, attempt, retry_after).await;
                continue;
            }
            let reason = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or(body);
            return Err(match status.as_u16() {
                401 => RagError::Auth(format!("Google Drive refused the token: {reason}")),
                _ if throttled => RagError::Source(format!(
                    "Google Drive quota exhausted after {attempt} retries ({status}): {reason}"
                )),
                _ => RagError::Source(format!("Google Drive {path}: {status}: {reason}")),
            });
        }
    }

    async fn wait(&self, path: &str, attempt: u32, retry_after: Option<Duration>) {
        let backoff = self.backoff * 2u32.saturating_pow(attempt - 1);
        let delay = retry_after.unwrap_or(backoff).min(Duration::from_secs(64));
        if let Some(hook) = &self.on_throttle {
            hook(path, delay);
        }
        tracing::warn!(path, ?delay, attempt, "Google Drive asked to back off");
        tokio::time::sleep(delay).await;
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let body = self.get(path, query).await?.text().await?;
        serde_json::from_str(&body)
            .map_err(|e| RagError::Source(format!("Google Drive {path}: unexpected answer: {e}")))
    }

    /// The signed-in account: `(email, display name)`.
    pub async fn about(&self) -> Result<(Option<String>, Option<String>)> {
        let v: serde_json::Value = self
            .get_json(
                "/drive/v3/about",
                &[("fields", "user(emailAddress,displayName)")],
            )
            .await?;
        Ok((
            v["user"]["emailAddress"].as_str().map(str::to_string),
            v["user"]["displayName"].as_str().map(str::to_string),
        ))
    }

    /// One file's metadata (`root` = My Drive's root folder).
    pub async fn file(&self, id: &str) -> Result<DriveFile> {
        let fields = FILE_FIELDS;
        self.get_json(
            &format!("/drive/v3/files/{id}"),
            &[("fields", fields), ("supportsAllDrives", "true")],
        )
        .await
    }

    /// A folder's direct children (not trashed), every page.
    pub async fn children(
        &self,
        folder: &str,
        drive_id: Option<&str>,
        folders_only: bool,
    ) -> Result<Vec<DriveFile>> {
        let mut q = format!(
            "'{}' in parents and trashed = false",
            folder.replace('\'', "")
        );
        if folders_only {
            q.push_str(&format!(" and mimeType = '{FOLDER}'"));
        }
        let fields = format!("nextPageToken,files({FILE_FIELDS})");
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut query: Vec<(&str, &str)> = vec![
                ("q", &q),
                ("fields", &fields),
                ("pageSize", "1000"),
                ("supportsAllDrives", "true"),
                ("includeItemsFromAllDrives", "true"),
                ("orderBy", "folder,name"),
            ];
            match drive_id {
                Some(d) => {
                    query.push(("corpora", "drive"));
                    query.push(("driveId", d));
                }
                None => query.push(("corpora", "user")),
            }
            if let Some(p) = &page {
                query.push(("pageToken", p));
            }
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct Page {
                #[serde(default)]
                files: Vec<DriveFile>,
                next_page_token: Option<String>,
            }
            let p: Page = self.get_json("/drive/v3/files", &query).await?;
            out.extend(p.files);
            match p.next_page_token {
                Some(t) => page = Some(t),
                None => return Ok(out),
            }
        }
    }

    /// The shared drives the account is a member of.
    pub async fn shared_drives(&self) -> Result<Vec<FolderEntry>> {
        let mut out = Vec::new();
        let mut page: Option<String> = None;
        loop {
            let mut query: Vec<(&str, &str)> = vec![
                ("pageSize", "100"),
                ("fields", "nextPageToken,drives(id,name)"),
            ];
            if let Some(p) = &page {
                query.push(("pageToken", p));
            }
            let v: serde_json::Value = self.get_json("/drive/v3/drives", &query).await?;
            for d in v["drives"].as_array().into_iter().flatten() {
                if let (Some(id), Some(name)) = (d["id"].as_str(), d["name"].as_str()) {
                    out.push(FolderEntry {
                        id: id.into(),
                        name: name.into(),
                        kind: "shared_drive",
                    });
                }
            }
            match v["nextPageToken"].as_str() {
                Some(t) => page = Some(t.to_string()),
                None => return Ok(out),
            }
        }
    }

    /// The folder picker's view of `parent`: its subfolders; at the top
    /// (`None`), My Drive's folders and then the shared drives.
    pub async fn folders(&self, parent: Option<&str>) -> Result<Vec<FolderEntry>> {
        let folder = |f: DriveFile| FolderEntry {
            id: f.id,
            name: f.name,
            kind: "folder",
        };
        match parent {
            Some(p) => {
                let drive = self.file(p).await?.drive_id;
                Ok(self
                    .children(p, drive.as_deref(), true)
                    .await?
                    .into_iter()
                    .map(folder)
                    .collect())
            }
            None => {
                let mut out: Vec<FolderEntry> = self
                    .children("root", None, true)
                    .await?
                    .into_iter()
                    .map(folder)
                    .collect();
                // A service account has no shared-drive membership to list
                // unless it was added; an error here is not the picker's.
                match self.shared_drives().await {
                    Ok(d) => out.extend(d),
                    Err(e) => tracing::debug!(error = %e, "no shared drives listed"),
                }
                Ok(out)
            }
        }
    }

    /// The change feed's cursor as of now.
    pub async fn start_page_token(&self, drive_id: Option<&str>) -> Result<String> {
        let mut query: Vec<(&str, &str)> = vec![("supportsAllDrives", "true")];
        if let Some(d) = drive_id {
            query.push(("driveId", d));
        }
        let v: serde_json::Value = self
            .get_json("/drive/v3/changes/startPageToken", &query)
            .await?;
        v["startPageToken"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| RagError::Source("Google Drive gave no startPageToken".into()))
    }

    /// One page of changes from `token`.
    pub async fn changes(&self, token: &str, drive_id: Option<&str>) -> Result<ChangePage> {
        let fields =
            format!("nextPageToken,newStartPageToken,changes(fileId,removed,file({FILE_FIELDS}))");
        let mut query: Vec<(&str, &str)> = vec![
            ("pageToken", token),
            ("fields", &fields),
            ("pageSize", "1000"),
            ("includeRemoved", "true"),
            ("supportsAllDrives", "true"),
            ("includeItemsFromAllDrives", "true"),
            ("restrictToMyDrive", "false"),
        ];
        if let Some(d) = drive_id {
            query.push(("driveId", d));
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            #[serde(default)]
            changes: Vec<Change>,
            next_page_token: Option<String>,
            new_start_page_token: Option<String>,
        }
        let p: Page = self.get_json("/drive/v3/changes", &query).await?;
        Ok(ChangePage {
            changes: p.changes,
            next_page: p.next_page_token,
            new_start: p.new_start_page_token,
        })
    }

    /// A file's bytes: the content of a stored file, or the Office export
    /// of a Google Doc / Sheet / Slides.
    pub async fn download(&self, id: &str, mime: &str) -> Result<Vec<u8>> {
        let resp = match export_format(mime) {
            Some((target, _)) => {
                self.get(
                    &format!("/drive/v3/files/{id}/export"),
                    &[("mimeType", target)],
                )
                .await?
            }
            None => {
                self.get(
                    &format!("/drive/v3/files/{id}"),
                    &[("alt", "media"), ("supportsAllDrives", "true")],
                )
                .await?
            }
        };
        Ok(resp.bytes().await?.to_vec())
    }
}

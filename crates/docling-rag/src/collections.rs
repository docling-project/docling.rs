//! Collections (#1359): one watched source each — a connector, the folder it
//! is rooted at, which files to take, how often to look — and the documents
//! indexed from it ([`crate::model::Document::collection_id`]). The scheduler
//! in [`crate::watch`] keeps each enabled collection in step with its source.
//!
//! Connectors: `folder` (a directory on the server, or any mount) and
//! `gdrive` (a Google Drive folder, read through a stored
//! [`crate::connections::Connection`], #1361). S3, OneDrive and Dropbox
//! follow on the same model (#1358).

use crate::meta::{self, MetaStore};
use crate::{RagError, Result};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Meta kind of the collection entries.
pub const KIND: &str = "collection";
/// Meta kind of the collection status entries.
pub const STATUS_KIND: &str = "collection_status";

/// The shortest poll interval accepted, in seconds.
pub const MIN_POLL_SECS: u64 = 10;
/// The poll interval when none is given, in seconds.
pub const DEFAULT_POLL_SECS: u64 = 300;

/// A watched source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Collection {
    pub id: String,
    pub name: String,
    /// The connector: `folder` or `gdrive`.
    pub kind: String,
    /// Where the collection is rooted: a directory for `folder`, a folder
    /// or shared-drive id for `gdrive` (`root` = My Drive), its subfolders
    /// included.
    pub root: String,
    /// The connection a `gdrive` collection reads through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    /// MIME types a file must have (any; `type/*` matches a family), for a
    /// source that knows them (`gdrive`); empty = every type.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mime_types: Vec<String>,
    /// Globs over the path relative to `root` a file must match (any);
    /// empty = every file.
    #[serde(default)]
    pub include: Vec<String>,
    /// Globs that exclude a file even when included.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Seconds between polls.
    pub poll_secs: u64,
    /// A paused collection is not polled; its documents stay searchable.
    pub enabled: bool,
    /// How its PDFs and images are converted (OCR language, TableFormer,
    /// layout, forced OCR); applies to files indexed after a change.
    #[serde(default)]
    pub conversion: Conversion,
    pub created_at: String,
    pub updated_at: String,
}

/// Create / update fields; absent ones keep their value.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CollectionInput {
    pub name: Option<String>,
    pub kind: Option<String>,
    pub root: Option<String>,
    pub connection: Option<String>,
    pub mime_types: Option<Vec<String>>,
    pub include: Option<Vec<String>>,
    pub exclude: Option<Vec<String>>,
    pub poll_secs: Option<u64>,
    pub enabled: Option<bool>,
    /// Replaces the conversion settings as a whole.
    pub conversion: Option<Conversion>,
}

/// A collection's conversion settings — the web app's "OCR language",
/// "TableFormer tables", "PDF structure" and "Force OCR".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Conversion {
    /// `en`, `ch`, `cyrillic` (Tesseract `rus+eng`), `cyrillic-old`
    /// (Tesseract's Cyrillic script model: pre-1918 orthography, Ukrainian,
    /// Belarusian), or empty for the server's `RAG_OCR_LANG`.
    pub ocr_lang: String,
    /// Recover table structure with TableFormer (on: the server default).
    pub table_former: bool,
    /// Run the layout model on PDFs that carry a text layer, so headings,
    /// tables and pictures come out (on: the default). Off reads such a
    /// PDF from its text layer alone — far faster, flat paragraphs; a
    /// scanned PDF still gets the full pipeline.
    pub pdf_structure: bool,
    /// OCR every PDF page, ignoring the text layer.
    pub force_ocr: bool,
}

impl Default for Conversion {
    fn default() -> Self {
        Conversion {
            ocr_lang: String::new(),
            table_former: true,
            pdf_structure: true,
            force_ocr: false,
        }
    }
}

impl Conversion {
    /// Validated: a known OCR language, spelled canonically.
    fn validated(mut self) -> Result<Self> {
        self.ocr_lang = match crate::pipeline::OcrLanguage::parse(&self.ocr_lang)? {
            crate::pipeline::OcrLanguage::Server => "",
            crate::pipeline::OcrLanguage::En => "en",
            crate::pipeline::OcrLanguage::Ch => "ch",
            crate::pipeline::OcrLanguage::Cyrillic => "cyrillic",
            crate::pipeline::OcrLanguage::CyrillicScript => "cyrillic-old",
        }
        .to_string();
        Ok(self)
    }

    /// Why these settings cannot read what they promise on this server:
    /// Cyrillic OCR needs the `tesseract` binary (`DOCLING_TESSERACT`) with
    /// its language data, which the docling-rag images bundle but a bare
    /// host may lack — without them the scans index as empty text. Runs
    /// `tesseract --list-langs` (blocking).
    pub fn problem(&self) -> Option<String> {
        let (want, package): (&[&str], &str) = match self.ocr_lang.as_str() {
            "cyrillic" => (&["rus"], "tesseract-ocr-rus"),
            "cyrillic-old" => (
                &["script/Cyrillic", "Cyrillic"],
                "tesseract-ocr-script-cyrl",
            ),
            _ => return None,
        };
        let Some(langs) = crate::pipeline::tesseract_langs() else {
            return Some(format!(
                "Cyrillic OCR uses Tesseract, which does not run on this server: install \
                 tesseract-ocr and {package} (or set DOCLING_TESSERACT) — until then scanned \
                 pages index without text"
            ));
        };
        if !langs.iter().any(|l| want.contains(&l.as_str())) {
            return Some(format!(
                "Tesseract runs, but lacks the {} language data: install {package} (or set \
                 DOCLING_RS_TESSDATA_DIR) and restart — until then Cyrillic is not read",
                want[0]
            ));
        }
        None
    }

    /// The pipeline's options for a file of this collection.
    pub fn options(&self) -> crate::pipeline::ConvertOptions {
        crate::pipeline::ConvertOptions {
            ocr: crate::pipeline::OcrLanguage::parse(&self.ocr_lang).unwrap_or_default(),
            no_table_former: !self.table_former,
            text_layer_auto: !self.pdf_structure,
            force_ocr: self.force_ocr,
            ..Default::default()
        }
    }
}

/// Where a collection's sync stands.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CollectionStatus {
    /// `idle`, `syncing`, `paused` or `error`.
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_started: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sync_finished: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Files the source lists (after include / exclude).
    pub files: usize,
    /// Of them, indexed.
    pub indexed: usize,
    /// Of them, failed (they are retried when they change).
    pub failed: usize,
}

/// The connectors a collection may use.
pub const KINDS: &[&str] = &["folder", "gdrive"];

/// `RAG_FOLDER_ROOTS`: when set, `folder` collections must be rooted inside
/// one of these comma-separated directories.
pub(crate) fn allowed_roots() -> Option<Vec<std::path::PathBuf>> {
    docling_core::env::nonempty("RAG_FOLDER_ROOTS").map(|v| {
        v.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| std::fs::canonicalize(s).unwrap_or_else(|_| s.into()))
            .collect()
    })
}

fn validate_root(kind: &str, root: &str) -> Result<String> {
    let root = root.trim();
    if root.is_empty() {
        return Err(RagError::config("collection root must not be empty"));
    }
    match kind {
        "folder" => {
            let canonical = resolve_server_dir(root, allowed_roots().as_deref())?;
            Ok(canonical.to_string_lossy().into_owned())
        }
        // A Drive id: letters, digits, `-` and `_` (or the alias `root`).
        "gdrive" => {
            if root
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                Ok(root.to_string())
            } else {
                Err(RagError::config(format!(
                    "'{root}' is not a Google Drive folder id (pick one with \
                     GET /api/sources/gdrive/{{connection}}/folders)"
                )))
            }
        }
        other => Err(RagError::config(format!(
            "unknown collection kind '{other}' (expected one of: {})",
            KINDS.join(", ")
        ))),
    }
}

/// A server directory an API caller named (a folder collection's root, the
/// folder picker's `path`), resolved: canonical — `..` and symbolic links
/// resolved — and, when `roots` (`RAG_FOLDER_ROOTS`) confine them, inside
/// one of them.
///
/// The confinement is decided on the canonical path *before* anything
/// about the path is reported, and every refusal under `roots` is the same
/// error: a missing path, a file, an unreadable one and one outside the
/// roots cannot be told apart, so the API is no oracle for what exists
/// outside `RAG_FOLDER_ROOTS` (CodeQL `rust/path-injection`, alert 698:
/// `is_dir` used to run, and answer, before the roots were checked).
/// Without `roots` the server is unconfined by configuration, and the
/// error says what is wrong.
pub(crate) fn resolve_server_dir(
    path: &str,
    roots: Option<&[std::path::PathBuf]>,
) -> Result<std::path::PathBuf> {
    let refused = || match roots {
        Some(_) => RagError::config(format!(
            "'{path}' is not a directory under RAG_FOLDER_ROOTS on the server"
        )),
        None => RagError::config(format!("'{path}' is not a directory on the server")),
    };
    let canonical = std::fs::canonicalize(Path::new(path)).map_err(|_| refused())?;
    if let Some(roots) = roots {
        if !roots.iter().any(|r| canonical.starts_with(r)) {
            return Err(refused());
        }
    }
    if !canonical.is_dir() {
        return Err(refused());
    }
    Ok(canonical)
}

fn validate_mime_types(types: Vec<String>) -> Result<Vec<String>> {
    let types: Vec<String> = types
        .into_iter()
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    for t in &types {
        if !t.contains('/') {
            return Err(RagError::config(format!(
                "'{t}' is not a MIME type (type/subtype, or type/*)"
            )));
        }
    }
    Ok(types)
}

/// Whether `mime` is among `accepted` (`type/*` matching a family); every
/// type when `accepted` is empty.
pub fn mime_accepted(accepted: &[String], mime: &str) -> bool {
    accepted.is_empty()
        || accepted.iter().any(|a| match a.strip_suffix("/*") {
            Some(family) => mime
                .split_once('/')
                .is_some_and(|(f, _)| f.eq_ignore_ascii_case(family)),
            None => a.eq_ignore_ascii_case(mime),
        })
}

fn validate_globs(globs: Vec<String>) -> Result<Vec<String>> {
    let globs: Vec<String> = globs
        .into_iter()
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .collect();
    for g in &globs {
        Glob::new(g).map_err(|e| RagError::config(format!("invalid glob '{g}': {e}")))?;
    }
    Ok(globs)
}

impl Collection {
    /// A new collection from create input.
    pub fn create(input: CollectionInput) -> Result<Self> {
        let kind = input.kind.unwrap_or_else(|| "folder".into());
        let root = validate_root(&kind, input.root.as_deref().unwrap_or_default())?;
        let name = input
            .name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                Path::new(&root)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.clone())
            });
        let connection = input
            .connection
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty());
        if kind == "gdrive" && connection.is_none() {
            return Err(RagError::config(
                "a gdrive collection needs a connection (POST /api/connections, or \
                 GET /api/oauth/google/start)",
            ));
        }
        let now = crate::model::now_rfc3339();
        Ok(Collection {
            id: crate::model::new_id(),
            name,
            kind,
            root,
            connection,
            mime_types: validate_mime_types(input.mime_types.unwrap_or_default())?,
            include: validate_globs(input.include.unwrap_or_default())?,
            exclude: validate_globs(input.exclude.unwrap_or_default())?,
            poll_secs: input
                .poll_secs
                .unwrap_or(DEFAULT_POLL_SECS)
                .max(MIN_POLL_SECS),
            enabled: input.enabled.unwrap_or(true),
            conversion: input.conversion.unwrap_or_default().validated()?,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Apply update input. Changing the root or the filters keeps the
    /// documents; the next sync drops those no longer in scope.
    pub fn update(&mut self, input: CollectionInput) -> Result<()> {
        if let Some(kind) = input.kind {
            if kind != self.kind {
                return Err(RagError::config(
                    "a collection's kind cannot change; create a new collection",
                ));
            }
        }
        if let Some(root) = input.root {
            self.root = validate_root(&self.kind, &root)?;
        }
        if let Some(name) = input.name.map(|n| n.trim().to_string()) {
            if name.is_empty() {
                return Err(RagError::config("collection name must not be empty"));
            }
            self.name = name;
        }
        if let Some(c) = input.connection.map(|c| c.trim().to_string()) {
            if c.is_empty() && self.kind == "gdrive" {
                return Err(RagError::config("a gdrive collection needs a connection"));
            }
            self.connection = (!c.is_empty()).then_some(c);
        }
        if let Some(m) = input.mime_types {
            self.mime_types = validate_mime_types(m)?;
        }
        if let Some(include) = input.include {
            self.include = validate_globs(include)?;
        }
        if let Some(exclude) = input.exclude {
            self.exclude = validate_globs(exclude)?;
        }
        if let Some(p) = input.poll_secs {
            self.poll_secs = p.max(MIN_POLL_SECS);
        }
        if let Some(e) = input.enabled {
            self.enabled = e;
        }
        if let Some(c) = input.conversion {
            self.conversion = c.validated()?;
        }
        self.updated_at = crate::model::now_rfc3339();
        Ok(())
    }

    /// The include / exclude filter over relative paths.
    pub fn filter(&self) -> Result<PathFilter> {
        PathFilter::new(&self.include, &self.exclude)
    }
}

/// Include / exclude globs over paths relative to a collection's root.
pub struct PathFilter {
    include: Option<GlobSet>,
    exclude: GlobSet,
}

impl PathFilter {
    /// Build from glob lists (an empty include list takes every file).
    pub fn new(include: &[String], exclude: &[String]) -> Result<Self> {
        let build = |globs: &[String]| -> Result<GlobSet> {
            let mut b = GlobSetBuilder::new();
            for g in globs {
                b.add(Glob::new(g).map_err(|e| RagError::config(format!("glob '{g}': {e}")))?);
            }
            b.build()
                .map_err(|e| RagError::config(format!("globs: {e}")))
        };
        Ok(PathFilter {
            include: (!include.is_empty()).then(|| build(include)).transpose()?,
            exclude: build(exclude)?,
        })
    }

    /// Whether a relative path is in scope. Paths use `/` separators.
    pub fn accepts(&self, rel_path: &str) -> bool {
        self.include.as_ref().is_none_or(|g| g.is_match(rel_path))
            && !self.exclude.is_match(rel_path)
    }
}

/// Every stored collection.
pub async fn list(meta: &dyn MetaStore) -> Result<Vec<Collection>> {
    meta::list_typed(meta, KIND).await
}

/// One collection.
pub async fn get(meta: &dyn MetaStore, id: &str) -> Result<Option<Collection>> {
    meta::get_typed(meta, KIND, id).await
}

/// Store a collection.
pub async fn put(meta: &dyn MetaStore, c: &Collection) -> Result<()> {
    meta::put_typed(meta, KIND, &c.id, c).await
}

/// A collection's status (default when it has never synced).
pub async fn status(meta: &dyn MetaStore, id: &str) -> Result<CollectionStatus> {
    Ok(meta::get_typed(meta, STATUS_KIND, id)
        .await?
        .unwrap_or_default())
}

/// Store a collection's status.
pub async fn put_status(meta: &dyn MetaStore, id: &str, s: &CollectionStatus) -> Result<()> {
    meta::put_typed(meta, STATUS_KIND, id, s).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_includes_and_excludes() {
        let f = PathFilter::new(
            &["**/*.pdf".into(), "**/*.md".into()],
            &["drafts/**".into()],
        )
        .unwrap();
        assert!(f.accepts("a.pdf"));
        assert!(f.accepts("x/y/b.md"));
        assert!(!f.accepts("c.docx"));
        assert!(!f.accepts("drafts/d.pdf"));
        let all = PathFilter::new(&[], &["*.tmp".into()]).unwrap();
        assert!(all.accepts("anything.docx"));
        assert!(!all.accepts("x.tmp"));
    }

    #[test]
    fn mime_filters_take_families() {
        let types = vec!["application/pdf".to_string(), "image/*".to_string()];
        assert!(mime_accepted(&types, "application/pdf"));
        assert!(mime_accepted(&types, "image/png"));
        assert!(!mime_accepted(&types, "text/markdown"));
        assert!(mime_accepted(&[], "text/markdown"));
        assert!(validate_mime_types(vec!["pdf".into()]).is_err());
    }

    #[test]
    fn a_gdrive_collection_needs_a_connection_and_a_drive_id() {
        let input = |root: &str, connection: Option<&str>| CollectionInput {
            kind: Some("gdrive".into()),
            root: Some(root.into()),
            connection: connection.map(str::to_string),
            ..Default::default()
        };
        assert!(Collection::create(input("1AbC-d_e", None)).is_err());
        assert!(Collection::create(input("../etc", Some("c1"))).is_err());
        let c = Collection::create(input("1AbC-d_e", Some("c1"))).unwrap();
        assert_eq!(
            (c.root.as_str(), c.connection.as_deref()),
            ("1AbC-d_e", Some("c1"))
        );
    }

    #[test]
    fn conversion_settings_default_validate_and_map() {
        // A collection stored before the field existed reads the defaults.
        let c: Conversion = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(c, Conversion::default());
        assert_eq!(c.options(), crate::pipeline::ConvertOptions::default());
        let c = Conversion {
            ocr_lang: " Cyrillic ".into(),
            table_former: false,
            pdf_structure: false,
            force_ocr: true,
        }
        .validated()
        .unwrap();
        assert_eq!(c.ocr_lang, "cyrillic");
        let o = c.options();
        assert_eq!(o.ocr, crate::pipeline::OcrLanguage::Cyrillic);
        assert!(o.no_table_former && o.text_layer_auto && o.force_ocr);
        let old = Conversion {
            ocr_lang: "script/Cyrillic".into(),
            ..Conversion::default()
        }
        .validated()
        .unwrap();
        assert_eq!(old.ocr_lang, "cyrillic-old");
        assert_eq!(
            old.options().ocr,
            crate::pipeline::OcrLanguage::CyrillicScript
        );
        let bad = Conversion {
            ocr_lang: "de".into(),
            ..Conversion::default()
        };
        assert!(bad.validated().is_err());
    }

    /// Under `RAG_FOLDER_ROOTS` a missing directory, a file and a directory
    /// outside the roots are refused alike, so nothing about the paths
    /// outside them is revealed; inside, `..` and symbolic links resolve
    /// before the check.
    #[test]
    fn server_dirs_outside_the_roots_are_refused_alike() {
        let base = std::env::temp_dir().join(format!("rag-roots-{}", crate::model::new_id()));
        let inside = base.join("library");
        let outside = base.join("secret");
        std::fs::create_dir_all(inside.join("books")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(inside.join("file.txt"), b"x").unwrap();
        let roots = vec![std::fs::canonicalize(&inside).unwrap()];
        let roots = Some(roots.as_slice());
        let msg = |p: &std::path::Path| {
            let p = p.display().to_string();
            match resolve_server_dir(&p, roots) {
                Ok(_) => "ok".to_string(),
                Err(e) => e.to_string().replace(&p, "<path>"),
            }
        };
        assert_eq!(msg(&inside.join("books")), "ok");
        let refusal = msg(&outside);
        assert!(refusal.contains("under RAG_FOLDER_ROOTS"), "{refusal}");
        for p in [
            outside.join("missing"),
            base.join("missing"),
            inside.join("missing"),
            inside.join("file.txt"),
            inside.join("..").join("secret"),
        ] {
            assert_eq!(msg(&p), refusal, "{}", p.display());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, inside.join("escape")).unwrap();
            assert_eq!(msg(&inside.join("escape")), refusal);
        }
        // Unconfined: the error names the problem plainly.
        let p = base.join("missing").display().to_string();
        let e = resolve_server_dir(&p, None).unwrap_err().to_string();
        assert!(e.contains("not a directory on the server"), "{e}");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn create_validates_root_and_globs() {
        let dir = std::env::temp_dir().join(format!("rag-coll-{}", crate::model::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = Collection::create(CollectionInput {
            root: Some(dir.display().to_string()),
            poll_secs: Some(1),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(c.kind, "folder");
        assert_eq!(c.poll_secs, MIN_POLL_SECS);
        assert!(!c.name.is_empty());
        assert!(Collection::create(CollectionInput {
            root: Some(dir.join("missing").display().to_string()),
            ..Default::default()
        })
        .is_err());
        assert!(Collection::create(CollectionInput {
            root: Some(dir.display().to_string()),
            include: Some(vec!["[".into()]),
            ..Default::default()
        })
        .is_err());
        assert!(Collection::create(CollectionInput {
            kind: Some("gopher".into()),
            root: Some(dir.display().to_string()),
            ..Default::default()
        })
        .is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}

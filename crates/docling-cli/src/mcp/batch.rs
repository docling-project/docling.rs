//! `convert_batch` (#1694): many documents converted to files on disk, the
//! reply a short summary — a folder of reports or a long PDF would fill the
//! model's context as a tool result.
//!
//! Writing is the operator's decision, like every other reach of the
//! server: the tool exists only when the server was started with
//! `--allow-write DIR` (it is not even listed otherwise), and
//!
//! - every output lands under that directory — the requested `output_dir`
//!   is checked lexically first (nothing outside is touched, not even
//!   created), then each directory is created one level at a time under
//!   the canonical parent, so a symlink inside the write directory cannot
//!   lead a write out of it;
//! - a file that exists is not replaced unless the call says
//!   `overwrite: true`, and never through a symlink, never a file the
//!   batch reads;
//! - the inputs are local only — paths, directories (their files with a
//!   known extension, recursively) and glob patterns, all held to `--root`
//!   as the other tools' are.
//!
//! One failed file does not stop the batch: the summary lists what was
//! written (path and size) and an error per file that was not.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{local_path, normalize, plain, Request, Root, State};

/// The most files one call converts: a glob over a whole tree should not
/// occupy the server for hours. The rest are reported, not converted.
pub(super) const MAX_FILES: usize = 1000;

/// One validated `convert_batch` call.
pub(super) struct BatchRequest {
    pub sources: Vec<String>,
    pub output_dir: String,
    /// `to`, `images`, `options` as `convert` validates them; `uri` unused.
    pub request: Request,
    pub overwrite: bool,
}

/// The file extension an output format is written with — the CLI batch's
/// (`docling-rs --input … --output DIR`).
fn extension(to: &str) -> &'static str {
    match to {
        "json" => "json",
        "html" => "html",
        "chunks" => "chunks.json",
        "latex" => "tex",
        "typst" => "typ",
        "text" => "txt",
        "vtt" => "vtt",
        "pandoc" => "pandoc.json",
        _ => "md",
    }
}

/// The write directory in its two spellings, as a [`Root`] is.
fn under_write_root(root: &Root, path: &Path) -> bool {
    let p = plain(path);
    p.starts_with(plain(&root.given)) || p.starts_with(plain(&root.canonical))
}

/// `dir` (relative to the write directory, or absolute under it) created
/// and returned canonical. Refused when it is outside — lexically, before
/// anything is created, and again for the deepest directory that exists,
/// so a symlink cannot point the creation elsewhere.
pub(super) fn output_dir(root: &Root, dir: &str) -> Result<PathBuf, String> {
    let dir = dir.trim();
    if dir.is_empty() {
        return Err("output_dir is empty".into());
    }
    let requested = Path::new(dir);
    let joined = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        root.canonical.join(requested)
    };
    let lexical = normalize(&joined);
    let outside = || {
        format!(
            "output_dir {dir} is outside the server's write directory ({}); only paths \
             under --allow-write may be written",
            root.given.display()
        )
    };
    if !under_write_root(root, &lexical) {
        return Err(outside());
    }
    // The part below the write directory, in either spelling.
    let plain_lexical = plain(&lexical);
    let rel = plain_lexical
        .strip_prefix(plain(&root.canonical))
        .or_else(|_| plain_lexical.strip_prefix(plain(&root.given)))
        .map(Path::to_path_buf)
        .map_err(|_| outside())?;
    create_under(&root.canonical, &rel).map_err(|e| match e {
        Escape::Outside => outside(),
        Escape::Io(e) => format!("output_dir {dir}: {e}"),
    })
}

enum Escape {
    Outside,
    Io(String),
}

/// `base/rel` created one directory at a time: an existing component must
/// be a real directory (a symlink is followed only when its target stays
/// under `base`), a missing one is created inside the canonical parent.
fn create_under(base: &Path, rel: &Path) -> Result<PathBuf, Escape> {
    let mut at = base.to_path_buf();
    for part in rel.components() {
        let std::path::Component::Normal(name) = part else {
            return Err(Escape::Outside);
        };
        let next = at.join(name);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::canonicalize(&next).map_err(|e| Escape::Io(e.to_string()))?;
                if !target.starts_with(base) || !target.is_dir() {
                    return Err(Escape::Outside);
                }
                at = target;
            }
            Ok(meta) if meta.is_dir() => at = next,
            Ok(_) => {
                return Err(Escape::Io(format!(
                    "{} exists and is not a directory",
                    next.display()
                )))
            }
            Err(_) => {
                match std::fs::create_dir(&next) {
                    Ok(()) => {}
                    // Created meanwhile: fine when it is a real directory.
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        let meta = std::fs::symlink_metadata(&next)
                            .map_err(|e| Escape::Io(e.to_string()))?;
                        if !meta.is_dir() {
                            return Err(Escape::Outside);
                        }
                    }
                    Err(e) => return Err(Escape::Io(format!("{}: {e}", next.display()))),
                }
                at = next;
            }
        }
    }
    Ok(at)
}

/// One input file and the path below the output directory its result is
/// written to (extension not yet swapped).
struct Item {
    path: PathBuf,
    rel: PathBuf,
}

/// Whether a source string is a glob pattern.
fn is_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// The directory a pattern's matches are named relative to: its components
/// before the first one with a metacharacter (the CLI's `glob_base`).
fn glob_base(pattern: &Path) -> PathBuf {
    let mut base = PathBuf::new();
    for comp in pattern.components() {
        if comp.as_os_str().to_string_lossy().contains(['*', '?', '[']) {
            break;
        }
        base.push(comp);
    }
    base
}

/// The files the sources name, each confined to the roots, in order and
/// once; a source that names nothing convertible is an error of its own.
fn expand(state: &State, sources: &[String]) -> (Vec<Item>, Vec<(String, String)>) {
    let mut items = Vec::new();
    let mut failed = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |items: &mut Vec<Item>, path: PathBuf, rel: PathBuf| {
        if seen.insert(path.clone()) {
            items.push(Item { path, rel });
        }
    };
    for source in sources {
        let source = source.trim();
        if source.is_empty() {
            failed.push((source.to_string(), "empty source".to_string()));
            continue;
        }
        let lower = source.get(..7).unwrap_or(source).to_ascii_lowercase();
        if lower.starts_with("http:") || lower.starts_with("https:") || lower.starts_with("data:") {
            failed.push((
                source.to_string(),
                "convert_batch reads local files only (paths, directories, globs); use \
                 convert for a URL or data: URI"
                    .to_string(),
            ));
            continue;
        }
        let spelled = if lower.starts_with("file:") {
            match docling::fetch::file_url_path(source) {
                Ok(p) => p,
                Err(e) => {
                    failed.push((source.to_string(), e));
                    continue;
                }
            }
        } else {
            PathBuf::from(source)
        };
        if is_glob(source) {
            let pattern = if spelled.is_absolute() {
                spelled.clone()
            } else {
                state.roots[0].canonical.join(&spelled)
            };
            // The pattern's fixed part must itself lie under a root, so a
            // glob cannot even list what is outside.
            let base = normalize(&glob_base(&pattern));
            if let Err(e) = local_path(state, &base) {
                failed.push((source.to_string(), e));
                continue;
            }
            let base = std::fs::canonicalize(&base).unwrap_or(base);
            let matches = match glob::glob(&pattern.to_string_lossy()) {
                Ok(m) => m,
                Err(e) => {
                    failed.push((source.to_string(), format!("bad pattern: {e}")));
                    continue;
                }
            };
            let before = items.len();
            for entry in matches.flatten() {
                match local_path(state, &entry) {
                    Ok(path) if path.is_file() => {
                        let rel = relative(&path, &base);
                        push(&mut items, path, rel);
                    }
                    Ok(_) => {}
                    Err(e) => failed.push((entry.display().to_string(), e)),
                }
            }
            if items.len() == before {
                failed.push((source.to_string(), "the pattern matches no file".into()));
            }
            continue;
        }
        let path = match local_path(state, &spelled) {
            Ok(p) => p,
            Err(e) => {
                failed.push((source.to_string(), e));
                continue;
            }
        };
        if path.is_dir() {
            let before = items.len();
            let mut files = Vec::new();
            walk(state, &path, &mut files);
            files.sort();
            for file in files {
                let rel = relative(&file, &path);
                push(&mut items, file, rel);
            }
            if items.len() == before {
                failed.push((
                    source.to_string(),
                    "the directory holds no file of a known format".into(),
                ));
            }
        } else {
            let rel = PathBuf::from(path.file_name().unwrap_or_default());
            push(&mut items, path, rel);
        }
    }
    (items, failed)
}

fn relative(path: &Path, base: &Path) -> PathBuf {
    path.strip_prefix(base)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| PathBuf::from(path.file_name().unwrap_or_default()))
}

/// The files under `dir` whose extension names a format, recursively; a
/// symlink is followed only while it stays under a root, and a directory
/// reached twice (a link loop) is walked once.
fn walk(state: &State, dir: &Path, out: &mut Vec<PathBuf>) {
    let mut stack = vec![dir.to_path_buf()];
    let mut visited = HashSet::new();
    while let Some(dir) = stack.pop() {
        if !visited.insert(dir.clone()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(path) = local_path(state, &entry.path()) else {
                continue;
            };
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .and_then(docling::InputFormat::from_extension)
                .is_some()
            {
                out.push(path);
            }
        }
    }
}

/// What the summary says about one written file.
#[derive(serde::Serialize)]
struct Written {
    source: String,
    output: String,
    bytes: usize,
}

#[derive(serde::Serialize)]
struct Failed {
    source: String,
    error: String,
}

#[derive(serde::Serialize)]
struct Summary {
    output_dir: String,
    converted: usize,
    failed: usize,
    written: Vec<Written>,
    errors: Vec<Failed>,
}

/// Convert every file the request names into its output directory, the
/// blocking half of the tool call. `done` counts finished files for the
/// progress heartbeat, `total` is set once the sources are expanded.
pub(super) fn run(
    state: &State,
    write_root: &Root,
    batch: &BatchRequest,
    done: &AtomicUsize,
    total: &AtomicUsize,
) -> Result<String, String> {
    if batch.sources.is_empty() {
        return Err("sources is empty: name files, directories or glob patterns".into());
    }
    let out_dir = output_dir(write_root, &batch.output_dir)?;
    let mut options = super::guard_options(state, &batch.request.options)?;
    if batch.request.to == "md" && options.compact_tables.is_none() {
        options.compact_tables = Some(true);
    }
    let (mut items, failures) = expand(state, &batch.sources);
    let mut errors: Vec<Failed> = failures
        .into_iter()
        .map(|(source, error)| Failed { source, error })
        .collect();
    if items.len() > MAX_FILES {
        let skipped = items.split_off(MAX_FILES);
        errors.push(Failed {
            source: format!("{} more files", skipped.len()),
            error: format!(
                "a batch converts at most {MAX_FILES} files; call again for the rest \
                 (first skipped: {})",
                skipped[0].path.display()
            ),
        });
    }
    total.store(items.len(), Ordering::Relaxed);
    // Inputs are never written over, whatever `overwrite` says.
    let inputs: HashSet<PathBuf> = items.iter().map(|i| i.path.clone()).collect();
    let mut outputs: HashSet<PathBuf> = HashSet::new();
    let mut written = Vec::new();
    let ext = extension(&batch.request.to);
    for item in &items {
        let source = item.path.display().to_string();
        let result = convert_one(
            state,
            &options,
            batch,
            item,
            ext,
            &out_dir,
            &inputs,
            &mut outputs,
        );
        match result {
            Ok((output, bytes)) => written.push(Written {
                source,
                output: output.display().to_string(),
                bytes,
            }),
            Err(error) => errors.push(Failed { source, error }),
        }
        docling::memory::release_free_memory();
        done.fetch_add(1, Ordering::Relaxed);
    }
    let summary = Summary {
        output_dir: out_dir.display().to_string(),
        converted: written.len(),
        failed: errors.len(),
        written,
        errors,
    };
    let text = serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?;
    // Nothing written at all is the call failing; the summary says why.
    if summary.converted == 0 {
        return Err(text);
    }
    Ok(text)
}

#[allow(clippy::too_many_arguments)]
fn convert_one(
    state: &State,
    options: &docling::ConvertOptions,
    batch: &BatchRequest,
    item: &Item,
    ext: &str,
    out_dir: &Path,
    inputs: &HashSet<PathBuf>,
    outputs: &mut HashSet<PathBuf>,
) -> Result<(PathBuf, usize), String> {
    let source = super::resolve_source(state, &item.path.to_string_lossy())?;
    let document = super::convert_document(state, &source, options)?;
    let text = super::render(
        &document,
        &batch.request.to,
        batch.request.images,
        batch.request.options.track_changes().ok().flatten(),
    )?;
    let mut rel = item.rel.clone();
    rel.set_extension(ext);
    let parent = match rel.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(sub) => create_under(out_dir, sub).map_err(|e| match e {
            Escape::Outside => format!("{} leads outside the output directory", sub.display()),
            Escape::Io(e) => e,
        })?,
        None => out_dir.to_path_buf(),
    };
    let target = parent.join(rel.file_name().unwrap_or_default());
    if !outputs.insert(target.clone()) {
        return Err(format!(
            "{} was already written by an earlier file of this batch",
            target.display()
        ));
    }
    if inputs.contains(&target) {
        return Err(format!(
            "{} is an input of this batch; it is not written over",
            target.display()
        ));
    }
    write_file(&target, text.as_bytes(), batch.overwrite)?;
    Ok((target, text.len()))
}

/// Write `bytes` to `path`: a new file only, unless `overwrite` — and then
/// never through a symlink.
fn write_file(path: &Path, bytes: &[u8], overwrite: bool) -> Result<(), String> {
    let mut open = std::fs::OpenOptions::new();
    open.write(true);
    if overwrite {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "{} is a symlink; it is not written through",
                    path.display()
                ));
            }
            if meta.is_dir() {
                return Err(format!("{} is a directory", path.display()));
            }
        }
        open.create(true).truncate(true);
    } else {
        // `create_new` fails on anything already there, a dangling symlink
        // included — no check-then-write race.
        open.create_new(true);
    }
    let mut file = open.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!(
                "{} exists; pass overwrite: true to replace it",
                path.display()
            )
        } else {
            format!("{}: {e}", path.display())
        }
    })?;
    file.write_all(bytes)
        .map_err(|e| format!("{}: {e}", path.display()))
}

impl BatchRequest {
    pub(super) fn from_args(args: super::ConvertBatchArgs) -> Result<Self, String> {
        let request = Request::parse(String::new(), args.to, args.images, args.options)?;
        Ok(Self {
            sources: args.sources,
            output_dir: args.output_dir,
            request,
            overwrite: args.overwrite.unwrap_or(false),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{fetch_policy, Launcher};
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    /// A fresh directory with `in/` (what the server reads) and `out/`
    /// (where it may write).
    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("docling-mcp-batch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("in/sub")).unwrap();
        std::fs::create_dir_all(dir.join("out")).unwrap();
        std::fs::write(dir.join("in/a.md"), "# Alpha\n\nFirst.\n").unwrap();
        std::fs::write(dir.join("in/sub/b.md"), "# Beta\n\nSecond.\n").unwrap();
        std::fs::write(dir.join("in/notes.txt.unknownext"), "skip me").unwrap();
        // Not a Word document at all: its conversion fails.
        std::fs::write(dir.join("in/broken.docx"), b"this is not a zip").unwrap();
        dir
    }

    fn state(dir: &Path) -> State {
        State {
            roots: vec![Root::new(dir.join("in").to_str().unwrap()).unwrap()],
            allow_url_fetch: false,
            write_root: Some(Root::new(dir.join("out").to_str().unwrap()).unwrap()),
            fetch_policy: fetch_policy(),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            warned_text_layer: AtomicBool::new(false),
            command: Launcher::CLI.command.to_string(),
            models_hint: Launcher::CLI.models_hint.to_string(),
            warm: docling::WarmPipeline::new(),
        }
    }

    fn batch(sources: &[&str], output_dir: &str, overwrite: bool) -> BatchRequest {
        BatchRequest {
            sources: sources.iter().map(|s| s.to_string()).collect(),
            output_dir: output_dir.to_string(),
            request: Request::parse(String::new(), None, None, None).unwrap(),
            overwrite,
        }
    }

    fn run_batch(state: &State, b: &BatchRequest) -> Result<serde_json::Value, String> {
        let (done, total) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let root = state.write_root.as_ref().unwrap();
        run(state, root, b, &done, &total)
            .map(|text| serde_json::from_str(&text).expect("the summary is JSON"))
    }

    /// One bad file and one missing path do not stop the batch: the good
    /// files are written, each failure is listed.
    #[test]
    fn a_partial_failure_converts_the_rest() {
        let dir = scratch("partial");
        let s = state(&dir);
        let summary = run_batch(&s, &batch(&[".", "missing.pdf"], "md", false)).unwrap();
        assert_eq!(summary["converted"], 2, "{summary}");
        assert_eq!(summary["failed"], 2, "{summary}");
        let out = std::fs::canonicalize(dir.join("out/md")).unwrap();
        assert_eq!(
            std::fs::read_to_string(out.join("a.md")).unwrap(),
            "# Alpha\n\nFirst.\n"
        );
        // A directory source keeps its subfolders.
        assert!(out.join("sub/b.md").is_file());
        let errors = summary["errors"].to_string();
        assert!(errors.contains("broken.docx"), "{errors}");
        assert!(errors.contains("missing.pdf"), "{errors}");
        assert_eq!(summary["written"][0]["bytes"], 16);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Globs, and the output format's extension.
    #[test]
    fn globs_pick_files_and_to_picks_the_extension() {
        let dir = scratch("glob");
        let s = state(&dir);
        let mut b = batch(&["**/*.md"], "json", false);
        b.request = Request::parse(String::new(), Some("json".into()), None, None).unwrap();
        let summary = run_batch(&s, &b).unwrap();
        assert_eq!(summary["converted"], 2, "{summary}");
        let out = std::fs::canonicalize(dir.join("out/json")).unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(out.join("a.json")).unwrap()).unwrap();
        assert_eq!(doc["schema_name"], "DoclingDocument");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Nothing is written, or created, outside the write directory: not by
    /// `..`, not by an absolute path, not through a symlink inside it.
    #[test]
    fn output_outside_the_write_directory_is_refused() {
        let dir = scratch("outside");
        let s = state(&dir);
        for target in [
            "../escape".to_string(),
            dir.join("elsewhere").display().to_string(),
            "/".to_string(),
        ] {
            let err = run_batch(&s, &batch(&["a.md"], &target, false)).unwrap_err();
            assert!(
                err.contains("outside the server's write directory"),
                "{target}: {err}"
            );
        }
        assert!(!dir.join("escape").exists());
        assert!(!dir.join("elsewhere").exists());
        #[cfg(unix)]
        {
            std::fs::create_dir_all(dir.join("away")).unwrap();
            std::os::unix::fs::symlink(dir.join("away"), dir.join("out/link")).unwrap();
            let err = run_batch(&s, &batch(&["a.md"], "link/deeper", false)).unwrap_err();
            assert!(err.contains("outside"), "{err}");
            assert!(!dir.join("away/deeper").exists());
            // A file replaced by a symlink is not written through either.
            std::fs::create_dir_all(dir.join("out/ok")).unwrap();
            std::fs::write(dir.join("away/victim.md"), "keep").unwrap();
            std::os::unix::fs::symlink(dir.join("away/victim.md"), dir.join("out/ok/a.md"))
                .unwrap();
            for overwrite in [false, true] {
                let err = run_batch(&s, &batch(&["a.md"], "ok", overwrite)).unwrap_err();
                assert!(err.contains("a.md"), "{err}");
            }
            assert_eq!(
                std::fs::read_to_string(dir.join("away/victim.md")).unwrap(),
                "keep"
            );
        }
        // The inputs are held to the root as the other tools' are.
        let err = run_batch(&s, &batch(&["../out"], "x", false)).unwrap_err();
        assert!(err.contains("outside the server's root"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An existing file is left alone unless the call says `overwrite`.
    #[test]
    fn existing_files_are_kept_unless_overwrite() {
        let dir = scratch("overwrite");
        let s = state(&dir);
        std::fs::write(dir.join("out/a.md"), "mine").unwrap();
        let err = run_batch(&s, &batch(&["a.md"], ".", false)).unwrap_err();
        assert!(err.contains("overwrite: true"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.join("out/a.md")).unwrap(),
            "mine"
        );
        let summary = run_batch(&s, &batch(&["a.md"], ".", true)).unwrap();
        assert_eq!(summary["converted"], 1, "{summary}");
        assert!(std::fs::read_to_string(dir.join("out/a.md"))
            .unwrap()
            .contains("Alpha"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

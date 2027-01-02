//! Runtime-asset path resolution shared by every crate.
//!
//! All optional runtime assets (ONNX models, OCR dictionaries, the chunker
//! tokenizer) live under one directory, `.models/` — dot-prefixed like
//! `.pdfium/`, so the plain `models` name stays free for source code.
//! Resolution is CWD-relative with an executable-directory fallback.

/// Resolve a default (CWD-relative) asset path. If it doesn't exist relative
/// to the current directory, a `.models/…` path is tried under
/// `$DOCLING_RS_MODELS_DIR` (#285 — a whole-directory override, so the
/// engine's *own* selection logic — the OCR language pair, the int8
/// preference chains — keeps working against a relocated model set; the
/// Python bindings point it at their per-user cache). After that, try next
/// to the executable and one level above it (following symlinks — the layout
/// `scripts/install/install.sh` produces: `/usr/local/bin/docling-rs` →
/// `/usr/local/docling.rs/bin/docling-rs` with `.models/` and `.pdfium/` in
/// `/usr/local/docling.rs`). Returns `rel` unchanged when nothing exists
/// anywhere, so callers' error messages keep the familiar path. Explicit
/// per-file env overrides never reach this.
pub fn resolve(rel: &str) -> String {
    if std::path::Path::new(rel).exists() {
        return rel.to_string();
    }
    if let Some(stripped) = rel.strip_prefix(".models/") {
        if let Some(dir) = crate::env::nonempty("DOCLING_RS_MODELS_DIR") {
            let p = std::path::Path::new(&dir).join(stripped);
            if p.exists() {
                return p.to_string_lossy().into_owned();
            }
        }
    }
    for base in exe_bases() {
        let p = base.join(rel);
        if p.exists() {
            return p.to_string_lossy().into_owned();
        }
    }
    rel.to_string()
}

/// The executable's directory (symlinks followed) and the one above it.
fn exe_bases() -> Vec<std::path::PathBuf> {
    let dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    match dir {
        Some(dir) => {
            let above = dir.parent().map(std::path::Path::to_path_buf);
            std::iter::once(dir).chain(above).collect()
        }
        None => Vec::new(),
    }
}

/// Why [`resolve`] looks in a [`ModelDir`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelDirOrigin {
    /// `.models/` under the working directory.
    WorkingDir,
    /// `$DOCLING_RS_MODELS_DIR`.
    EnvVar,
    /// `.models/` beside the executable (symlinks followed).
    Executable,
    /// `.models/` one level above it: the layout `install.sh` and
    /// `cargo install` leave, `bin/docling-rs` next to `.models/`.
    AboveExecutable,
}

/// One directory [`resolve`] looks in for a `.models/…` path.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ModelDir {
    pub origin: ModelDirOrigin,
    /// As it is looked up: relative for the working directory's.
    pub path: std::path::PathBuf,
}

/// The directories [`resolve`] looks in for a `.models/…` path, in its order
/// — what `docling-rs doctor` prints (#1692). `$DOCLING_RS_MODELS_DIR` is
/// there only when it is set.
pub fn model_dirs() -> Vec<ModelDir> {
    let dir = |origin, path| ModelDir { origin, path };
    let mut dirs = vec![dir(ModelDirOrigin::WorkingDir, ".models".into())];
    if let Some(d) = crate::env::nonempty("DOCLING_RS_MODELS_DIR") {
        dirs.push(dir(ModelDirOrigin::EnvVar, d.into()));
    }
    let origins = [ModelDirOrigin::Executable, ModelDirOrigin::AboveExecutable];
    dirs.extend(
        origins
            .into_iter()
            .zip(exe_bases())
            .map(|(origin, base)| dir(origin, base.join(".models"))),
    );
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_everywhere_returns_input() {
        assert_eq!(
            resolve(".models/definitely/not/there.onnx"),
            ".models/definitely/not/there.onnx"
        );
    }

    /// `.models/…` resolves under `$DOCLING_RS_MODELS_DIR` when the file
    /// exists there (#285) — and only then; a miss falls through unchanged.
    #[test]
    fn models_dir_override_applies_to_dot_models_paths() {
        let dir = std::env::temp_dir().join(format!("docling-assets-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/x.onnx"), b"x").unwrap();
        std::env::set_var("DOCLING_RS_MODELS_DIR", &dir);
        assert_eq!(
            resolve(".models/sub/x.onnx"),
            dir.join("sub/x.onnx").to_string_lossy()
        );
        // The list a diagnostic prints has the directory at its place.
        let dirs = model_dirs();
        assert_eq!(dirs[0].origin, ModelDirOrigin::WorkingDir);
        assert_eq!(dirs[1].origin, ModelDirOrigin::EnvVar);
        assert_eq!(dirs[1].path, dir);
        assert_eq!(dirs[2].origin, ModelDirOrigin::Executable);
        assert!(dirs[2..].iter().all(|d| d.path.ends_with(".models")));
        // Missing under the override → the input comes back unchanged.
        assert_eq!(resolve(".models/sub/y.onnx"), ".models/sub/y.onnx");
        // Non-.models assets are not redirected.
        assert_eq!(resolve(".pdfium/lib/nope.so"), ".pdfium/lib/nope.so");
        std::env::remove_var("DOCLING_RS_MODELS_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

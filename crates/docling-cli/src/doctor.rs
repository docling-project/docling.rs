//! `docling-rs doctor` (#1692): what this installation has — models, ONNX
//! Runtime, external tools —, where it looked, what works now and how to get
//! the rest. Nothing is converted and no model is loaded: the paths come from
//! the functions the pipeline itself picks its files with
//! ([`docling::model_inventory`] and its siblings), so the report cannot say
//! something else than a conversion finds.
//!
//! Every section is printed whatever is installed; only the findings differ.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use docling::ModelEntry;
use docling_core::assets::{self, ModelDirOrigin};
use docling_core::env::nonempty;
use serde_json::{json, Value};

pub const HELP: &str = "\
usage: docling-rs doctor [--json]

Report what this installation has: the build and its ONNX Runtime, every model
with the path it resolves to, the directories searched, ffmpeg and tesseract,
what works now and the command that adds what is missing. Converts nothing.

  --json                  the report as JSON, for scripts
  -h, --help              print this help

Exit code: 0, or 1 when a model the PDF and image pipeline requires (layout,
TableFormer, OCR) or its ONNX Runtime is missing.";

const MODELS_DIR: &str = "DOCLING_RS_MODELS_DIR";

/// The variables that move an asset or a tool, or choose what runs the
/// models — listed when set. None of them holds a secret.
const VARIABLES: [&str; 25] = [
    MODELS_DIR,
    "DOCLING_LAYOUT_ONNX",
    "DOCLING_TABLEFORMER_ENCODER",
    "DOCLING_TABLEFORMER_DECODER",
    "DOCLING_TABLEFORMER_BBOX",
    "DOCLING_OCR_REC_ONNX",
    "DOCLING_OCR_DICT",
    "DOCLING_OCR_DET_ONNX",
    "DOCLING_OCR_TEXTLINE_ORI_ONNX",
    "DOCLING_ASR_ENCODER",
    "DOCLING_ASR_DECODER",
    "DOCLING_ASR_VOCAB",
    "DOCLING_CHUNK_TOKENIZER",
    "DOCLING_PICTURE_CLASSIFIER_ONNX",
    "DOCLING_CODE_FORMULA_DIR",
    "DOCLING_RS_NER_DIR",
    "DOCLING_RS_OCR_LANG",
    "DOCLING_RS_OCR_ENGINE",
    "DOCLING_RS_FP32",
    "DOCLING_RS_EP",
    "ORT_DYLIB_PATH",
    "DOCLING_FFMPEG",
    "DOCLING_TESSERACT",
    "DOCLING_RS_TESSDATA_DIR",
    "DOCLING_RS_CACHE_DIR",
];

pub fn run(args: Vec<String>) -> ExitCode {
    let mut as_json = false;
    for arg in &args {
        match arg.as_str() {
            "--json" => as_json = true,
            "--help" | "-h" => {
                println!("{HELP}");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown doctor argument '{other}'");
                eprintln!("usage: docling-rs doctor [--json]");
                return ExitCode::from(2);
            }
        }
    }
    let report = Report::collect();
    crate::print_report(&if as_json {
        format!("{:#}\n", report.json())
    } else {
        report.text()
    });
    if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// A model: the files it loads together, and what it is for.
struct Model {
    name: String,
    required: bool,
    purpose: &'static str,
    files: Vec<ModelEntry>,
    /// What `download_dependencies.sh` needs beside its defaults to fetch it.
    fetch: String,
    /// The command that gets it, when it is missing.
    fix: Option<String>,
}

impl Model {
    fn new(
        name: &str,
        required: bool,
        purpose: &'static str,
        files: Vec<ModelEntry>,
        fetch: impl Into<String>,
    ) -> Self {
        Self {
            name: name.to_string(),
            required,
            purpose,
            files,
            fetch: fetch.into(),
            fix: None,
        }
    }

    /// A speech model beside the default one that nobody fetched: the text
    /// report has one line for all of them.
    fn unused_preset(&self) -> bool {
        self.fetch.starts_with("--asr-model") && self.files.iter().all(|f| !f.found)
    }

    /// An empty file is a download that broke off, not a model.
    fn found(&self) -> bool {
        self.files.iter().all(usable)
    }
}

fn usable(file: &ModelEntry) -> bool {
    file.found && file.bytes > 0
}

/// Every model the binary can load, as it resolves right now.
fn models() -> Vec<Model> {
    let mut pipeline = docling::model_inventory();
    let mut optional = docling::optional_model_inventory();
    let take = |from: &mut Vec<ModelEntry>, stages: &[&str]| -> Vec<ModelEntry> {
        let (taken, rest) = std::mem::take(from)
            .into_iter()
            .partition(|e| stages.iter().any(|s| e.stage.starts_with(s)));
        *from = rest;
        taken
    };
    let mut list = vec![
        Model::new(
            "layout",
            true,
            "regions, headings and reading order of PDF pages and images",
            take(&mut pipeline, &["layout"]),
            "",
        ),
        Model::new(
            "tableformer",
            true,
            "table structure",
            take(&mut pipeline, &["tableformer."]),
            "",
        ),
        Model::new(
            "ocr",
            true,
            "text of scanned pages and images",
            take(&mut pipeline, &["ocr.rec", "ocr.dict"]),
            "",
        ),
        Model::new(
            "ocr_detector",
            false,
            "finds the text lines OCR reads, outside the layout regions too",
            take(&mut pipeline, &["ocr.det"]),
            "",
        ),
        Model::new(
            "ocr_orientation",
            false,
            "upside-down lines (--ocr-textline-orientation)",
            take(&mut pipeline, &["ocr.textline_ori"]),
            "",
        ),
        Model::new(
            "picture_classifier",
            false,
            "--enrich-picture-classes, --picture-ocr-classes",
            take(&mut optional, &["picture_classifier"]),
            "",
        ),
        Model::new(
            "code_formula",
            false,
            "--enrich-code, --enrich-formula",
            take(&mut optional, &["code_formula."]),
            "--enrich",
        ),
        Model::new(
            "ner",
            false,
            "names, organizations and locations under --redact-pii",
            take(&mut optional, &["ner."]),
            "--with-ner",
        ),
        Model::new(
            "chunk_tokenizer",
            false,
            "token counts of --to chunks --chunker hybrid",
            vec![ModelEntry::at(
                "chunk_tokenizer",
                docling::chunks::default_tokenizer_path(),
            )],
            "",
        ),
    ];
    for preset in docling::ASR_PRESETS {
        let default = *preset == DEFAULT_SPEECH;
        list.push(Model::new(
            &format!("asr.{preset}"),
            false,
            if default {
                "speech to text for audio and video"
            } else {
                "speech to text, chosen with --asr-model"
            },
            docling::asr_model_inventory(Some(preset)),
            if default {
                String::new()
            } else {
                format!("--asr-model={preset}")
            },
        ));
    }
    list
}

const DEFAULT_SPEECH: &str = "whisper_tiny";

/// An external program.
struct Tool {
    name: &'static str,
    command: String,
    /// The first line it answers its version flag with; `None` when it does
    /// not run.
    version: Option<String>,
    purpose: &'static str,
    fix: Option<String>,
}

impl Tool {
    fn probe(
        name: &'static str,
        command: String,
        version_flag: &str,
        variable: &str,
        purpose: &'static str,
    ) -> Self {
        let version = std::process::Command::new(&command)
            .arg(version_flag)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                // Older Windows builds of tesseract answer on stderr.
                [o.stdout, o.stderr]
                    .iter()
                    .filter_map(|b| {
                        let text = String::from_utf8_lossy(b);
                        text.lines()
                            .map(str::trim)
                            .find(|l| !l.is_empty())
                            .map(str::to_string)
                    })
                    .next()
                    .unwrap_or_default()
            });
        let fix = version
            .is_none()
            .then(|| format!("install {name}, or set {variable} to its path"));
        Self {
            name,
            command,
            version,
            purpose,
            fix,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Works {
    Yes,
    Partly,
    No,
}

impl Works {
    fn name(self) -> &'static str {
        match self {
            Works::Yes => "yes",
            Works::Partly => "partly",
            Works::No => "no",
        }
    }
}

struct Capability {
    name: &'static str,
    works: Works,
    note: String,
}

/// The Python package's and the MCP launcher's download cache.
struct Cache {
    path: Option<PathBuf>,
    /// Whether the lookup already covers it.
    searched: bool,
    /// The models missing now that it has.
    has: Vec<String>,
}

struct Report {
    executable: Option<PathBuf>,
    features: Vec<&'static str>,
    runtime_version: Option<String>,
    /// The library an `ort-load-dynamic` build loaded.
    runtime_library: Option<PathBuf>,
    runtime_error: Option<String>,
    provider: String,
    /// `(where, path, exists)` in lookup order.
    searched: Vec<(&'static str, Option<PathBuf>, bool)>,
    cache: Cache,
    variables: Vec<(&'static str, String)>,
    models: Vec<Model>,
    tools: Vec<Tool>,
    capabilities: Vec<Capability>,
}

impl Report {
    fn collect() -> Self {
        let (runtime_library, runtime_error) = match docling::onnx_runtime_library() {
            Ok(path) => (path.map(Path::to_path_buf), None),
            Err(e) => (None, Some(e)),
        };
        let mut models = models();
        let cache = Cache::look(&models);
        let fetch = Fetch::here();
        for m in &mut models {
            if !m.found() {
                m.fix = Some(fix(m, &cache, &fetch));
            }
        }
        let tools = vec![
            Tool::probe(
                "ffmpeg",
                docling::video::ffmpeg_command(),
                "-version",
                "DOCLING_FFMPEG",
                "video frames, and audio codecs the built-in decoder lacks (Opus)",
            ),
            Tool::probe(
                "tesseract",
                docling::tesseract_command(),
                "--version",
                "DOCLING_TESSERACT",
                "--ocr-engine tesseract",
            ),
        ];
        let capabilities = capabilities(&models, &tools, runtime_error.is_none());
        Self {
            executable: std::env::current_exe().ok(),
            features: crate::compiled_features(),
            runtime_version: docling::onnx_runtime_version().map(|(a, b)| format!("{a}.{b}")),
            runtime_library,
            runtime_error,
            provider: docling::execution_provider(),
            searched: searched(),
            cache,
            variables: VARIABLES
                .iter()
                .filter_map(|name| Some((*name, nonempty(name)?)))
                .collect(),
            models,
            tools,
            capabilities,
        }
    }

    fn missing_required(&self) -> Vec<&str> {
        self.models
            .iter()
            .filter(|m| m.required && !m.found())
            .map(|m| m.name.as_str())
            .collect()
    }

    fn ok(&self) -> bool {
        self.runtime_error.is_none() && self.missing_required().is_empty()
    }

    fn runtime_fix(&self) -> Option<String> {
        self.runtime_error
            .is_some()
            .then(|| Fetch::here().command(&["--with-onnxruntime"]))
    }

    fn json(&self) -> Value {
        json!({
            "ok": self.ok(),
            "version": env!("CARGO_PKG_VERSION"),
            "features": self.features,
            "executable": self.executable,
            "onnx_runtime": {
                "version": self.runtime_version,
                "library": self.runtime_library,
                "error": self.runtime_error,
                "fix": self.runtime_fix(),
            },
            "execution_provider": self.provider,
            "searched": self.searched.iter().map(|(origin, path, exists)| json!({
                "origin": origin,
                "path": path,
                "exists": exists,
            })).collect::<Vec<_>>(),
            "python_cache": {
                "path": self.cache.path,
                "searched": self.cache.searched,
                "has_missing_models": self.cache.has,
            },
            "environment": self.variables.iter()
                .map(|(k, v)| (k.to_string(), json!(v)))
                .collect::<serde_json::Map<_, _>>(),
            "models": self.models.iter().map(|m| json!({
                "name": m.name,
                "required": m.required,
                "found": m.found(),
                "purpose": m.purpose,
                "files": m.files.iter().map(|f| json!({
                    "stage": f.stage,
                    "path": f.path,
                    "found": f.found,
                    "bytes": f.bytes,
                })).collect::<Vec<_>>(),
                "fix": m.fix,
            })).collect::<Vec<_>>(),
            "tools": self.tools.iter().map(|t| json!({
                "name": t.name,
                "command": t.command,
                "found": t.version.is_some(),
                "version": t.version,
                "purpose": t.purpose,
                "fix": t.fix,
            })).collect::<Vec<_>>(),
            "capabilities": self.capabilities.iter().map(|c| json!({
                "name": c.name,
                "works": c.works.name(),
                "note": c.note,
            })).collect::<Vec<_>>(),
        })
    }

    fn text(&self) -> String {
        let mut out = String::new();
        // `write!` into a `String` does not fail.
        let _ = self.write_text(&mut out);
        out
    }

    fn write_text(&self, out: &mut String) -> std::fmt::Result {
        writeln!(out, "{}", crate::version_line())?;
        if let Some(exe) = &self.executable {
            writeln!(out, "  executable          {}", exe.display())?;
        }
        writeln!(
            out,
            "  ONNX Runtime        {}",
            match (&self.runtime_error, &self.runtime_library) {
                (Some(e), _) => format!("missing: {e}"),
                (None, lib) => format!(
                    "{}{}",
                    self.runtime_version.as_deref().unwrap_or("unknown version"),
                    match lib {
                        Some(p) => format!(", {}", p.display()),
                        None => ", built in".to_string(),
                    }
                ),
            }
        )?;
        writeln!(out, "  execution provider  {}", self.provider)?;

        for (title, required) in [
            ("MODELS — required by PDF and image conversion", true),
            ("MODELS — optional", false),
        ] {
            writeln!(out, "\n{title}")?;
            let (rows, presets): (Vec<&Model>, Vec<&Model>) = self
                .models
                .iter()
                .filter(|m| m.required == required)
                .partition(|m| !m.unused_preset());
            for m in rows {
                let state = if m.found() { "ok" } else { "missing" };
                writeln!(out, "  {state:<8} {} — {}", m.name, m.purpose)?;
                for f in &m.files {
                    let size = match (f.found, f.bytes) {
                        (false, _) => "not found".to_string(),
                        (true, 0) => "empty file".to_string(),
                        (true, n) if n < 1 << 20 => format!("{:.0} KB", (n as f64 / 1024.0).ceil()),
                        (true, n) => format!("{:.1} MB", n as f64 / 1_048_576.0),
                    };
                    writeln!(out, "             {} ({size})", f.path)?;
                }
            }
            if !presets.is_empty() {
                let names: Vec<&str> = presets.iter().map(|m| m.name.as_str()).collect();
                writeln!(
                    out,
                    "  missing  the other speech models — chosen with --asr-model\n             {}",
                    names.join(", ")
                )?;
            }
        }

        writeln!(out, "\nWHERE MODELS ARE LOOKED FOR, IN THIS ORDER")?;
        for (i, (origin, path, exists)) in self.searched.iter().enumerate() {
            let place = match path {
                Some(p) => p.display().to_string(),
                None => "not set".to_string(),
            };
            let state = match (path, exists) {
                (Some(_), false) => " — no such directory",
                _ => "",
            };
            writeln!(out, "  {}. {origin}: {place}{state}", i + 1)?;
        }
        match &self.cache.path {
            Some(p) if self.cache.searched => writeln!(
                out,
                "  The Python and MCP packages' cache, {}, is one of them.",
                p.display()
            )?,
            Some(p) => {
                writeln!(
                    out,
                    "  Not searched: the Python and MCP packages' cache, {}{}",
                    p.display(),
                    match (self.cache.has.is_empty(), p.is_dir()) {
                        (false, _) => format!(".\n  It has {}.", self.cache.has.join(", ")),
                        (true, true) => ", which has nothing that is missing here.".to_string(),
                        (true, false) => ", which does not exist.".to_string(),
                    }
                )?;
            }
            None => writeln!(
                out,
                "  The Python and MCP packages' cache: no home directory to look in."
            )?,
        }

        writeln!(out, "\nENVIRONMENT")?;
        if self.variables.is_empty() {
            writeln!(out, "  no variable moves an asset or chooses a provider")?;
        }
        for (name, value) in &self.variables {
            writeln!(out, "  {name}={value}")?;
        }

        writeln!(out, "\nEXTERNAL TOOLS")?;
        for t in &self.tools {
            let state = if t.version.is_some() { "ok" } else { "missing" };
            writeln!(out, "  {state:<8} {} — {}", t.name, t.purpose)?;
            if let Some(v) = &t.version {
                writeln!(out, "             {} ({v})", t.command)?;
            }
        }

        writeln!(out, "\nWHAT WORKS NOW")?;
        for c in &self.capabilities {
            let note = if c.note.is_empty() {
                String::new()
            } else {
                format!(": {}", c.note)
            };
            writeln!(out, "  {:<8} {}{note}", c.works.name(), c.name)?;
        }

        writeln!(out, "\nTO ADD WHAT IS MISSING")?;
        let fixes = self.fixes();
        if fixes.is_empty() {
            writeln!(out, "  nothing is")?;
        }
        for (fix, names) in &fixes {
            writeln!(out, "  {}\n      {fix}", names.join(", "))?;
        }

        let missing = self.missing_required();
        writeln!(
            out,
            "\n{}",
            match (&self.runtime_error, missing.is_empty()) {
                (Some(_), _) =>
                    "ONNX Runtime is missing: PDF layout, OCR and speech do not run.".to_string(),
                (None, true) => "All required models are installed.".to_string(),
                (None, false) => format!("Required models are missing: {}.", missing.join(", ")),
            }
        )
    }

    /// Each remedy once, with everything it adds.
    fn fixes(&self) -> Vec<(String, Vec<&str>)> {
        let mut fixes: Vec<(String, Vec<&str>)> = Vec::new();
        let mut add = |fix: String, name| match fixes.iter_mut().find(|(f, _)| *f == fix) {
            Some((_, names)) if names.contains(&name) => {}
            Some((_, names)) => names.push(name),
            None => fixes.push((fix, vec![name])),
        };
        if let Some(fix) = self.runtime_fix() {
            add(fix, "ONNX Runtime");
        }
        for m in &self.models {
            match &m.fix {
                // One line for all of them, with the name to fill in.
                Some(fix) if m.unused_preset() && fix.contains(&m.fetch) => {
                    add(
                        fix.replace(&m.fetch, "--asr-model=NAME"),
                        "another speech model (NAME without the `asr.`)",
                    );
                }
                Some(fix) => add(fix.clone(), m.name.as_str()),
                None => {}
            }
        }
        for t in &self.tools {
            if let Some(fix) = &t.fix {
                add(fix.clone(), t.name);
            }
        }
        fixes
    }
}

/// The lookup order, `$DOCLING_RS_MODELS_DIR` included when it is not set:
/// a reader should see that it could be.
fn searched() -> Vec<(&'static str, Option<PathBuf>, bool)> {
    let dirs = assets::model_dirs();
    let mut list: Vec<(&'static str, Option<PathBuf>, bool)> = dirs
        .iter()
        .map(|d| {
            let origin = match d.origin {
                ModelDirOrigin::WorkingDir => "the working directory",
                ModelDirOrigin::EnvVar => "$DOCLING_RS_MODELS_DIR",
                ModelDirOrigin::Executable => "beside the executable",
                _ => "one level above the executable",
            };
            let path = std::path::absolute(&d.path).unwrap_or_else(|_| d.path.clone());
            let exists = path.is_dir();
            (origin, Some(path), exists)
        })
        .collect();
    if !dirs.iter().any(|d| d.origin == ModelDirOrigin::EnvVar) {
        list.insert(1, ("$DOCLING_RS_MODELS_DIR", None, false));
    }
    list
}

impl Cache {
    fn look(now: &[Model]) -> Self {
        let path = cache_dir();
        let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        };
        let searched = path
            .as_deref()
            .is_some_and(|p| assets::model_dirs().iter().any(|d| same(&d.path, p)));
        let has = match &path {
            Some(p) if !searched && p.is_dir() && now.iter().any(|m| !m.found()) => {
                added_by(p, now)
            }
            _ => Vec::new(),
        };
        Self {
            path,
            searched,
            has,
        }
    }
}

/// The missing models the pipeline would find with `$DOCLING_RS_MODELS_DIR`
/// at `dir` — asked of its own lookup, whose choices (the int8 graphs, the
/// OCR pairs) a list of file names here would have to repeat. Nothing when
/// pointing the variable there would lose a model found through its current
/// value.
fn added_by(dir: &Path, now: &[Model]) -> Vec<String> {
    let before = std::env::var_os(MODELS_DIR);
    // The process has one thread: `doctor` runs before anything else starts.
    std::env::set_var(MODELS_DIR, dir);
    let then = models();
    match before {
        Some(v) => std::env::set_var(MODELS_DIR, v),
        None => std::env::remove_var(MODELS_DIR),
    }
    if now.iter().zip(&then).any(|(a, b)| a.found() && !b.found()) {
        return Vec::new();
    }
    now.iter()
        .zip(&then)
        .filter(|(a, b)| !a.found() && b.found())
        .map(|(a, _)| a.name.clone())
        .collect()
}

/// `docling_rs.models.cache_dir()`, and the `models` directory in it.
fn cache_dir() -> Option<PathBuf> {
    let root = match nonempty("DOCLING_RS_CACHE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => match nonempty("XDG_CACHE_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => home()?.join(".cache"),
        }
        .join("docling.rs"),
    };
    Some(root.join("models"))
}

fn home() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    nonempty(var).map(PathBuf::from)
}

fn fix(model: &Model, cache: &Cache, fetch: &Fetch) -> String {
    // A variable naming a file that is not there keeps the lookup from
    // running at all; no download helps.
    if let Some((name, value)) = broken_override(model) {
        return format!("{name}={value} names a file that is not there: correct it or unset it");
    }
    if let (true, Some(dir)) = (cache.has.contains(&model.name), &cache.path) {
        return if cfg!(windows) {
            format!("setx {MODELS_DIR} \"{}\"", dir.display())
        } else {
            format!("export {MODELS_DIR}={}", quote(&dir.display().to_string()))
        };
    }
    let flags: Vec<&str> = model.fetch.split_whitespace().collect();
    fetch.command(&flags)
}

fn broken_override(model: &Model) -> Option<(&'static str, String)> {
    VARIABLES
        .iter()
        .filter(|name| **name != MODELS_DIR)
        .filter_map(|name| Some((*name, nonempty(name)?)))
        .find(|(_, value)| {
            model
                .files
                .iter()
                .any(|f| !f.found && Path::new(&f.path).starts_with(value))
        })
}

/// How `download_dependencies.sh` is run from here.
enum Fetch {
    /// The working directory is a checkout.
    Checkout,
    /// The binary sits in cargo's `bin/`: `--cli` puts the models beside it.
    CargoInstall,
    /// Any other binary: into the directory it looks in from everywhere.
    Beside(PathBuf),
    /// Nowhere better than the working directory.
    Here,
}

const SCRIPT: &str = "scripts/install/download_dependencies.sh";

impl Fetch {
    fn here() -> Self {
        if Path::new(SCRIPT).is_file() {
            return Self::Checkout;
        }
        let Some(bin) = std::env::current_exe()
            .ok()
            .and_then(|p| p.canonicalize().ok())
            .and_then(|p| p.parent().map(Path::to_path_buf))
        else {
            return Self::Here;
        };
        // The script's own rule for `--cli`.
        let cargo = nonempty("CARGO_INSTALL_ROOT")
            .or_else(|| nonempty("CARGO_HOME"))
            .map(PathBuf::from)
            .or_else(|| Some(home()?.join(".cargo")));
        if cargo
            .and_then(|root| root.join("bin").canonicalize().ok())
            .is_some_and(|dir| dir == bin)
        {
            return Self::CargoInstall;
        }
        match bin.parent() {
            Some(above) if bin.ends_with("bin") && above.parent().is_some() => {
                Self::Beside(above.to_path_buf())
            }
            _ => Self::Beside(bin),
        }
    }

    fn command(&self, flags: &[&str]) -> String {
        if cfg!(windows) {
            return self.windows(flags);
        }
        let url =
            format!("https://raw.githubusercontent.com/docling-project/docling.rs/master/{SCRIPT}");
        let piped = |flags: &[&str]| {
            let args = if flags.is_empty() {
                String::new()
            } else {
                format!(" -s -- {}", flags.join(" "))
            };
            format!("curl -fsSL {url} | sh{args}")
        };
        match self {
            Self::Checkout => std::iter::once(SCRIPT)
                .chain(flags.iter().copied())
                .collect::<Vec<_>>()
                .join(" "),
            Self::CargoInstall => {
                let flags: Vec<&str> = std::iter::once("--cli")
                    .chain(flags.iter().copied())
                    .collect();
                piped(&flags)
            }
            Self::Beside(dir) => {
                format!(
                    "cd {} && {}",
                    quote(&dir.display().to_string()),
                    piped(flags)
                )
            }
            Self::Here => piped(flags),
        }
    }

    /// The batch script fetches the default set and needs a checkout; what it
    /// has no flag for comes from the shell script under Git Bash or WSL.
    fn windows(&self, flags: &[&str]) -> String {
        if flags.is_empty() {
            let cli = if matches!(self, Self::CargoInstall) {
                " --cli"
            } else {
                ""
            };
            format!(
                "scripts\\install\\download_dependencies.bat{cli}   (in a docling.rs checkout; \
                 docs/WINDOWS.md)"
            )
        } else {
            format!("{SCRIPT} {}   (in Git Bash or WSL)", flags.join(" "))
        }
    }
}

/// As typed when the shell reads it as one word, else in quotes.
fn quote(path: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "/._-+,:@%".contains(c);
    if !path.is_empty() && path.chars().all(plain) {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    }
}

fn capabilities(models: &[Model], tools: &[Tool], runtime: bool) -> Vec<Capability> {
    let has = |name: &str| runtime && models.iter().any(|m| m.name == name && m.found());
    let tool = |name: &str| tools.iter().any(|t| t.name == name && t.version.is_some());
    let cap = |name, works, note: &str| Capability {
        name,
        works,
        note: note.to_string(),
    };
    let either = |name, ok: bool, note: &str| {
        if ok {
            cap(name, Works::Yes, "")
        } else {
            cap(name, Works::No, note)
        }
    };
    let layout = has("layout");
    let speech: Vec<&str> = docling::ASR_PRESETS
        .iter()
        .copied()
        .filter(|p| has(&format!("asr.{p}")))
        .collect();
    let chunking = cfg!(feature = "chunking");
    vec![
        cap(
            "Office, HTML, Markdown, e-mail and the other formats without a page image",
            Works::Yes,
            "",
        ),
        cap(
            "the text layer of a digital PDF (--text-layer-only)",
            Works::Yes,
            "",
        ),
        either(
            "PDF layout: headings, lists, pictures, reading order",
            layout,
            "needs layout",
        ),
        match (layout, has("tableformer")) {
            (true, true) => cap("tables in PDFs and images", Works::Yes, ""),
            (true, false) => cap(
                "tables in PDFs and images",
                Works::Partly,
                "rows and columns from the words' positions, without tableformer",
            ),
            (false, _) => cap("tables in PDFs and images", Works::No, "needs layout"),
        },
        match (layout, has("ocr"), has("ocr_detector"), tool("tesseract")) {
            (false, ..) => cap(
                "scanned PDFs and images (OCR)",
                Works::No,
                "needs layout and ocr",
            ),
            (_, true, true, _) => cap("scanned PDFs and images (OCR)", Works::Yes, ""),
            (_, true, false, _) => cap(
                "scanned PDFs and images (OCR)",
                Works::Partly,
                "text outside the layout regions is not read without ocr_detector",
            ),
            (_, false, _, true) => cap(
                "scanned PDFs and images (OCR)",
                Works::Partly,
                "with --ocr-engine tesseract; the built-in engine needs ocr",
            ),
            _ => cap("scanned PDFs and images (OCR)", Works::No, "needs ocr"),
        },
        match speech.first() {
            Some(&DEFAULT_SPEECH) => cap("audio and video transcripts", Works::Yes, ""),
            Some(preset) => cap(
                "audio and video transcripts",
                Works::Partly,
                &format!("with --asr-model {preset}; the default needs asr.{DEFAULT_SPEECH}"),
            ),
            None => cap(
                "audio and video transcripts",
                Works::No,
                &format!("needs asr.{DEFAULT_SPEECH} or another preset"),
            ),
        },
        either("frames of a video", tool("ffmpeg"), "needs ffmpeg"),
        // The tokenizer is no ONNX model: no runtime asked.
        match (
            chunking,
            models
                .iter()
                .any(|m| m.name == "chunk_tokenizer" && m.found()),
        ) {
            (true, true) => cap("chunks (--to chunks)", Works::Yes, ""),
            (true, false) => cap(
                "chunks (--to chunks)",
                Works::Partly,
                "hierarchical ones; the hybrid chunker needs chunk_tokenizer",
            ),
            (false, _) => cap(
                "chunks (--to chunks)",
                Works::Partly,
                "hierarchical ones; the hybrid chunker needs a build with the `chunking` feature",
            ),
        },
        either(
            "picture classes (--enrich-picture-classes)",
            layout && has("picture_classifier"),
            "needs layout and picture_classifier",
        ),
        either(
            "code and formulas (--enrich-code, --enrich-formula)",
            layout && has("code_formula"),
            "needs layout and code_formula",
        ),
        if has("ner") {
            cap("PII redaction (--redact-pii)", Works::Yes, "")
        } else {
            cap(
                "PII redaction (--redact-pii)",
                Works::Partly,
                "patterns only; names, organizations and locations need ner",
            )
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_goes_where_the_binary_looks() {
        if cfg!(windows) {
            return;
        }
        assert_eq!(
            Fetch::Checkout.command(&["--enrich"]),
            format!("{SCRIPT} --enrich")
        );
        assert!(Fetch::CargoInstall
            .command(&["--with-ner"])
            .ends_with("download_dependencies.sh | sh -s -- --cli --with-ner"));
        let beside = Fetch::Beside("/opt/my tools".into()).command(&[]);
        assert!(
            beside.starts_with("cd '/opt/my tools' && curl "),
            "{beside}"
        );
        assert!(beside.ends_with("| sh"), "{beside}");
    }

    #[test]
    fn a_path_is_quoted_only_when_the_shell_needs_it() {
        assert_eq!(quote("/home/me/.cache/x"), "/home/me/.cache/x");
        assert_eq!(quote("/it's"), r"'/it'\''s'");
        assert_eq!(quote("/a$b"), "'/a$b'");
    }
}

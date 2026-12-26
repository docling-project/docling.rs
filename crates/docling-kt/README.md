# docling-kt: docling.rs for Kotlin

Document conversion (PDF, Office, HTML, images, audio, …) to Markdown, docling
JSON, HTML and more, in the JVM process: a coroutine API over the
[`docling-ffi`](../docling-ffi/README.md) C ABI. No server, no Python. JDK 17+.

```kotlin
val docling = Docling.load()          // thread-safe: create one, share it

val markdown = docling.convert(DocumentSource.of(Path.of("report.docx"))).text

val doc = docling.convert(
    DocumentSource.of("upload.pdf", bytes),   // the extension selects the format
    convertOptions {
        format = OutputFormat.JSON
        pages = 1..10
        ocrLang = "en"
        documentTimeout = 2.minutes
    },
).json
```

## Setup

The binding is not on Maven Central yet. Build it from a checkout with
`./gradlew publishToMavenLocal`, or add it as a composite build:

```kotlin
// settings.gradle.kts
includeBuild("../docling.rs/crates/docling-kt")

// build.gradle.kts
dependencies { implementation("ai.docling.rs:docling-kt") }
```

It needs two things at run time:

1. **The native library.** Unpack `docling-ffi-<tag>-<target>` from the
   [releases](https://github.com/docling-project/docling.rs/releases) (Linux
   x64/arm64/s390x, macOS arm64, Windows x64), or run
   `cargo build --release -p docling-ffi`. `Docling.load()` looks at its
   argument, the `docling.library` system property, the `DOCLING_FFI_LIB`
   environment variable (each the path of the file), then the library search path.
2. **The models**, for PDF layout, OCR, tables and audio only. Fetch them with
   [`download_dependencies.sh`](../../scripts/install/download_dependencies.sh);
   they are read from `.models/` in the working directory or from
   `DOCLING_RS_MODELS_DIR`, which must be set before the JVM starts. Office,
   HTML and the other declarative formats need none, nor does a PDF with
   `textLayerOnly = TextLayerOnly.ON`.

A library older than the binding works, but rejects the options it does not know
(`options: unknown field …`).

## Progress

```kotlin
docling.convertWithProgress(DocumentSource.of(path)).collect { event ->
    when (event) {
        is ConversionEvent.Progress -> when (val e = event.event) {
            is ProgressEvent.PageCompleted -> println("${e.completedPages}/${e.totalPages}")
            else -> {}
        }
        is ConversionEvent.Completed -> save(event.output.text)
    }
}
```

## Batches and errors

A rejected document throws `DoclingException`; `tryConvert` returns it instead,
so one bad file does not stop a batch:

```kotlin
val results = coroutineScope {
    paths.map { async { docling.tryConvert(DocumentSource.of(it)) } }.awaitAll()
}
val failed = results.filterIsInstance<ConversionResult.Failure>()
```

`Docling.load(maxConcurrentConversions = 2)` bounds how many run at once.

A `Docling` keeps one native pipeline handle (`docling_pipeline_new`) and reuses
it for every `convert` / `convertBlocking` / `convertWithProgress` call, so PDF
and image models load once instead of per document. `docling.close()` (or
`use { ... }` / try-with-resources) frees the handle and its models early; after
`close()`, conversions throw `IllegalStateException`. Closing is optional on
garbage-collected lifetimes — a JDK `Cleaner` frees a leaked handle when the
instance is collected — but deterministic for long-lived JVMs.

## Options

Every option of [`docs/OPTIONS.md`](../../docs/OPTIONS.md) is a property of the
`convertOptions` block, in camelCase; an unset one keeps the engine's default.
`raw("name", json)` sets one that a newer library has and the binding does not.
Passwords and API keys are masked in `toString()`.

## Limits

- A running conversion cannot be interrupted: cancelling the coroutine waits for
  it and drops the result. Use `documentTimeout` to bound a PDF.
- Concurrent conversions on one `Docling` share one pipeline handle and take
  turns on its models inside the engine. For many small PDFs,
  [`docling-serve`](../docling-serve/README.md) is also an option.
- The C ABI has no chunking output, and returns the document alone: no
  confidence, repair or per-page report.
- The JSON's `name` is the whole file name (`report.docx`), where the CLI
  writes the stem (`report`).

## Tests

```bash
cargo build -p docling-ffi
```

```bash
cd crates/docling-kt && DOCLING_FFI_LIB=../../target/debug/libdocling_ffi.so ./gradlew test
```

The outputs are compared with the files the Rust regression suite commits
(`crates/docling/tests/data/*/expected/`). Without a library those tests are
skipped, or fail under `DOCLING_KT_REQUIRE_NATIVE=1`; set
`DOCLING_RS_MODELS_DIR` as well to run the ML pipeline test.

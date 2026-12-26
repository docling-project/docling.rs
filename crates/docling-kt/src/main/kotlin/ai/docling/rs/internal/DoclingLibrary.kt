package ai.docling.rs.internal

import ai.docling.rs.ConversionOutput
import ai.docling.rs.ConvertOptions
import ai.docling.rs.DoclingException
import ai.docling.rs.DoclingLibraryException
import ai.docling.rs.DocumentSource
import ai.docling.rs.ProgressEvent
import com.sun.jna.Callback
import com.sun.jna.Library
import com.sun.jna.Native
import com.sun.jna.Pointer
import java.lang.ref.Reference
import java.nio.file.Path

/**
 * `crates/docling-ffi/include/docling.h`. `uintptr_t` is a `Long`: every
 * platform the library is built for is 64-bit.
 */
@Suppress("FunctionName", "LongParameterList")
internal interface DoclingLibrary : Library {
    fun interface ProgressCallback : Callback {
        fun invoke(eventJson: Pointer, userData: Pointer?)
    }

    fun docling_convert_with_progress(
        bytes: ByteArray?,
        len: Long,
        filename: String,
        optionsJson: String,
        callback: ProgressCallback?,
        userData: Pointer?,
    ): Pointer

    fun docling_pipeline_new(): Pointer?
    fun docling_pipeline_free(pipeline: Pointer?)

    fun docling_convert_on_pipeline(
        pipeline: Pointer?,
        bytes: ByteArray?,
        len: Long,
        filename: String,
        optionsJson: String,
        callback: ProgressCallback?,
        userData: Pointer?,
    ): Pointer

    fun docling_result_output(result: Pointer): Pointer?
    fun docling_result_output_len(result: Pointer): Long
    fun docling_result_error(result: Pointer): Pointer?
    fun docling_result_free(result: Pointer)
    fun docling_version(): Pointer
}

internal object NativeLoader {
    fun load(library: Path?): DoclingLibrary {
        val file = library
            ?: System.getProperty("docling.library")?.takeIf { it.isNotBlank() }?.let(Path::of)
            ?: System.getenv("DOCLING_FFI_LIB")?.takeIf { it.isNotBlank() }?.let(Path::of)
        // JNA reads a relative path as a library name.
        val name = file?.toAbsolutePath()?.normalize()?.toString() ?: "docling_ffi"
        try {
            // JNA's default is the platform charset, which is not UTF-8 on Windows.
            val options = mapOf(Library.OPTION_STRING_ENCODING to "UTF-8")
            return Native.load(name, DoclingLibrary::class.java, options)
                // Symbols bind lazily: fail here, not on the first conversion.
                .also { it.docling_version() }
        } catch (e: UnsatisfiedLinkError) {
            throw DoclingLibraryException(
                "cannot load the docling.rs native library ($name): ${e.message}\n" +
                    "Unpack docling-ffi-<tag>-<target> from https://github.com/docling-project/docling.rs/releases " +
                    "and point DOCLING_FFI_LIB, -Ddocling.library or Docling.load(path) at the library file.",
                e,
            )
        }
    }
}

internal fun convertNative(
    native: DoclingLibrary,
    source: DocumentSource,
    options: ConvertOptions,
    pipeline: Pointer?,
    onProgress: ((ProgressEvent) -> Unit)?,
): ConversionOutput {
    val callback = onProgress?.let { report ->
        DoclingLibrary.ProgressCallback { json, _ ->
            // Nothing may unwind into the engine, and a progress event is not
            // worth failing a conversion for.
            runCatching { report(ProgressEvent.parse(json.getString(0, "UTF-8"))) }
        }
    }
    val bytes = source.bytes()
    val result = try {
        if (pipeline != null) {
            native.docling_convert_on_pipeline(
                pipeline,
                bytes.takeIf { it.isNotEmpty() },
                bytes.size.toLong(),
                source.filename,
                options.toJson(),
                callback,
                null,
            )
        } else {
            // NULL pipeline: also the fallback when docling_pipeline_new failed.
            native.docling_convert_with_progress(
                bytes.takeIf { it.isNotEmpty() },
                bytes.size.toLong(),
                source.filename,
                options.toJson(),
                callback,
                null,
            )
        }
    } finally {
        // JNA holds callbacks weakly; a collected one is a call into freed memory.
        Reference.reachabilityFence(callback)
    }
    try {
        native.docling_result_error(result)?.let { throw DoclingException(it.getString(0, "UTF-8")) }
        val length = native.docling_result_output_len(result)
        if (length > Int.MAX_VALUE) {
            throw DoclingException("output of $length bytes does not fit a JVM array")
        }
        val output = checkNotNull(native.docling_result_output(result)) { "result has neither output nor error" }
        return ConversionOutput(options.format, output.getByteArray(0, length.toInt()))
    } finally {
        native.docling_result_free(result)
    }
}

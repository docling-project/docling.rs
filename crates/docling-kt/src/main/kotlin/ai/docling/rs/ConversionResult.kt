package ai.docling.rs

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.jsonObject

/** What a conversion produced, in the [format] that was asked for. */
public class ConversionOutput internal constructor(
    public val format: OutputFormat,
    /** The output as the engine wrote it: UTF-8 text, or a zip archive for [OutputFormat.DCLX]. */
    public val bytes: ByteArray,
) {
    /** The output as text. Fails for [OutputFormat.DCLX], which is binary. */
    public val text: String by lazy {
        check(!format.binary) { "$format output is binary: read `bytes`" }
        bytes.toString(Charsets.UTF_8)
    }

    /** The output parsed as JSON, for [OutputFormat.JSON] and [OutputFormat.PANDOC]. */
    public val json: JsonObject by lazy {
        check(format == OutputFormat.JSON || format == OutputFormat.PANDOC) { "$format output is not JSON" }
        Json.parseToJsonElement(text).jsonObject
    }

    override fun toString(): String = "ConversionOutput($format, ${bytes.size} bytes)"
}

/** The outcome of [Docling.tryConvert]. */
public sealed interface ConversionResult {
    public class Success internal constructor(public val output: ConversionOutput) : ConversionResult
    public class Failure internal constructor(
        public val filename: String,
        public val error: DoclingException,
    ) : ConversionResult
}

/** An element of [Docling.convertWithProgress]. */
public sealed interface ConversionEvent {
    public class Progress internal constructor(public val event: ProgressEvent) : ConversionEvent
    public class Completed internal constructor(public val output: ConversionOutput) : ConversionEvent
}

/**
 * The engine rejected the document or the options. The C ABI reports errors as
 * text only, so [message] is all there is to tell them apart.
 */
public class DoclingException internal constructor(message: String) : RuntimeException(message)

/** The native library is missing or cannot be loaded. */
public class DoclingLibraryException internal constructor(message: String, cause: Throwable) :
    RuntimeException(message, cause)

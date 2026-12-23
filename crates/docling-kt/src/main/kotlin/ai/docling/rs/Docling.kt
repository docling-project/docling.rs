package ai.docling.rs

import ai.docling.rs.internal.DoclingLibrary
import ai.docling.rs.internal.NativeLoader
import ai.docling.rs.internal.convertNative
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.buffer
import kotlinx.coroutines.flow.channelFlow
import kotlinx.coroutines.withContext
import java.nio.file.Path

/**
 * The docling.rs document converter, running in this process through the
 * `docling-ffi` C ABI.
 *
 * ```kotlin
 * val docling = Docling.load()
 * val markdown = docling.convert(DocumentSource.of(Path.of("report.docx"))).text
 * ```
 *
 * An instance is thread-safe and cheap to keep: create one and share it.
 *
 * **Cancellation.** The C ABI cannot interrupt a running conversion. Cancelling
 * a coroutine skips a conversion that is still queued; one that has started runs
 * to its end first, and its result is dropped. Bound a PDF with
 * [ConvertOptionsBuilder.documentTimeout].
 */
public class Docling internal constructor(
    private val native: DoclingLibrary,
    maxConcurrentConversions: Int,
) {
    init {
        require(maxConcurrentConversions > 0) { "maxConcurrentConversions must be positive" }
    }

    private val dispatcher: CoroutineDispatcher =
        Dispatchers.IO.limitedParallelism(maxConcurrentConversions)

    /** The version of the loaded docling.rs library, e.g. `2.116.2`. */
    public val version: String = native.docling_version().getString(0, "UTF-8")

    /**
     * Converts [source] on the calling thread, outside the concurrency limit.
     * @throws DoclingException when the document or the options are rejected.
     */
    public fun convertBlocking(
        source: DocumentSource,
        options: ConvertOptions = ConvertOptions.Default,
    ): ConversionOutput = convertNative(native, source, options, null)

    /**
     * Converts [source] on a background thread.
     * @throws DoclingException when the document or the options are rejected.
     */
    public suspend fun convert(
        source: DocumentSource,
        options: ConvertOptions = ConvertOptions.Default,
    ): ConversionOutput = withContext(dispatcher) { convertNative(native, source, options, null) }

    /**
     * [convert] that returns a rejected document as a value, for batches where
     * one bad file must not stop the rest. Anything that is not a conversion
     * error (cancellation, an unreadable file) still throws.
     */
    public suspend fun tryConvert(
        source: DocumentSource,
        options: ConvertOptions = ConvertOptions.Default,
    ): ConversionResult = try {
        ConversionResult.Success(convert(source, options))
    } catch (e: DoclingException) {
        ConversionResult.Failure(source.filename, e)
    }

    /**
     * Converts [source] when collected, emitting each progress event and then
     * exactly one [ConversionEvent.Completed]. A conversion error fails the flow
     * with [DoclingException]. A slow collector never blocks the engine: events
     * are buffered.
     */
    public fun convertWithProgress(
        source: DocumentSource,
        options: ConvertOptions = ConvertOptions.Default,
    ): Flow<ConversionEvent> = channelFlow {
        val output = withContext(dispatcher) {
            // Called from the engine's worker threads, several at a time.
            convertNative(native, source, options) { trySend(ConversionEvent.Progress(it)) }
        }
        send(ConversionEvent.Completed(output))
    }.buffer(Channel.UNLIMITED)

    public companion object {
        /**
         * Loads the native library: [library] when given, else the
         * `docling.library` system property, else the `DOCLING_FFI_LIB`
         * environment variable (each the path of the library file), else
         * `docling_ffi` on the platform's library search path.
         *
         * @param maxConcurrentConversions how many [convert] /
         *   [convertWithProgress] calls run at once; the rest queue. Kept low by
         *   default because every PDF or audio conversion loads its own models
         *   and is already multi-threaded.
         * @throws DoclingLibraryException when the library cannot be loaded.
         */
        public fun load(library: Path? = null, maxConcurrentConversions: Int = 2): Docling =
            Docling(NativeLoader.load(library), maxConcurrentConversions)
    }
}

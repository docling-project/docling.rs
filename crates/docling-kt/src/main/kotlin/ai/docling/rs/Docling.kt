package ai.docling.rs

import ai.docling.rs.internal.DoclingLibrary
import ai.docling.rs.internal.NativeLoader
import ai.docling.rs.internal.convertNative
import com.sun.jna.Pointer
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.buffer
import kotlinx.coroutines.flow.channelFlow
import kotlinx.coroutines.withContext
import java.lang.ref.Cleaner
import java.lang.ref.Reference
import java.nio.file.Path

/**
 * Owns one C pipeline handle. A [Docling] and its [Cleaner] action share one
 * box: the box never refers back to the [Docling], so the GC can collect the
 * converter and run the box's `run` to free a leaked handle.
 */
private class PipelineHandleBox(
    private val native: DoclingLibrary,
) : Runnable {
    private val lock = Any()
    private var handle: Pointer? = null
    private var closed = false

    /** The shared handle, creating it on first use; `null` when the C side cannot allocate one. */
    fun acquire(): Pointer? = synchronized(lock) {
        check(!closed) { "Docling is closed" }
        handle ?: native.docling_pipeline_new()?.also { handle = it }
    }

    override fun run() {
        val toFree = synchronized(lock) {
            closed = true
            val p = handle
            handle = null
            p
        }
        if (toFree != null) runCatching { native.docling_pipeline_free(toFree) }
    }
}

/**
 * The docling.rs document converter, running in this process through the
 * `docling-ffi` C ABI.
 *
 * ```kotlin
 * val docling = Docling.load()
 * val markdown = docling.convert(DocumentSource.of(Path.of("report.docx"))).text
 * ```
 *
 * An instance is thread-safe and cheap to keep: create one and share it. Its
 * PDF/image ML models stay loaded across conversions on one shared native
 * pipeline handle (`docling_convert_on_pipeline`). [close] releases those
 * models early; without a [close] call a JDK [Cleaner] frees the handle once
 * the instance is garbage-collected.
 *
 * **Cancellation.** The C ABI cannot interrupt a running conversion. Cancelling
 * a coroutine skips a conversion that is still queued; one that has started runs
 * to its end first, and its result is dropped. Bound a PDF with
 * [ConvertOptionsBuilder.documentTimeout].
 */
public class Docling internal constructor(
    private val native: DoclingLibrary,
    maxConcurrentConversions: Int,
) : AutoCloseable {
    init {
        require(maxConcurrentConversions > 0) { "maxConcurrentConversions must be positive" }
    }

    private val dispatcher: CoroutineDispatcher =
        Dispatchers.IO.limitedParallelism(maxConcurrentConversions)

    private val handleBox = PipelineHandleBox(native)
    private val cleanable: Cleaner.Cleanable = CLEANER.register(this, handleBox)

    /** The version of the loaded docling.rs library, e.g. `2.116.2`. */
    public val version: String = native.docling_version().getString(0, "UTF-8")

    private fun convertReusingPipeline(
        source: DocumentSource,
        options: ConvertOptions,
        onProgress: ((ProgressEvent) -> Unit)?,
    ): ConversionOutput {
        try {
            return convertNative(native, source, options, handleBox.acquire(), onProgress)
        } finally {
            // Keep this instance (and its handle) reachable for the Cleaner until
            // the native call has returned.
            Reference.reachabilityFence(this)
        }
    }

    /**
     * Converts [source] on the calling thread, outside the concurrency limit.
     * @throws DoclingException when the document or the options are rejected.
     * @throws IllegalStateException after [close].
     */
    public fun convertBlocking(
        source: DocumentSource,
        options: ConvertOptions = ConvertOptions.Default,
    ): ConversionOutput = convertReusingPipeline(source, options, null)

    /**
     * Converts [source] on a background thread.
     * @throws DoclingException when the document or the options are rejected.
     * @throws IllegalStateException after [close].
     */
    public suspend fun convert(
        source: DocumentSource,
        options: ConvertOptions = ConvertOptions.Default,
    ): ConversionOutput = withContext(dispatcher) { convertReusingPipeline(source, options, null) }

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
     *
     * @throws IllegalStateException after [close].
     */
    public fun convertWithProgress(
        source: DocumentSource,
        options: ConvertOptions = ConvertOptions.Default,
    ): Flow<ConversionEvent> = channelFlow {
        val output = withContext(dispatcher) {
            // Called from the engine's worker threads, several at a time.
            convertReusingPipeline(source, options) { trySend(ConversionEvent.Progress(it)) }
        }
        send(ConversionEvent.Completed(output))
    }.buffer(Channel.UNLIMITED)

    /**
     * Releases the shared native pipeline and its loaded models. Idempotent;
     * after [close], further conversions throw [IllegalStateException]. Safe to
     * omit: the [Cleaner] does the same when the instance is collected.
     */
    public override fun close() {
        cleanable.clean()
    }

    public companion object {
        private val CLEANER: Cleaner = Cleaner.create()

        /**
         * Loads the native library: [library] when given, else the
         * `docling.library` system property, else the `DOCLING_FFI_LIB`
         * environment variable (each the path of the library file), else
         * `docling_ffi` on the platform's library search path.
         *
         * @param maxConcurrentConversions how many [convert] /
         *   [convertWithProgress] calls run at once; the rest queue. Calls on
         *   the shared pipeline handle take turns inside the engine.
         * @throws DoclingLibraryException when the library cannot be loaded.
         */
        public fun load(library: Path? = null, maxConcurrentConversions: Int = 2): Docling =
            Docling(NativeLoader.load(library), maxConcurrentConversions)
    }
}

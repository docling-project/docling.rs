package ai.docling.rs

import ai.docling.rs.internal.DoclingLibrary
import com.sun.jna.Memory
import com.sun.jna.Pointer
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.runBlocking
import java.nio.file.NoSuchFileException
import java.nio.file.Path
import java.util.concurrent.atomic.AtomicInteger
import kotlin.concurrent.thread
import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertIs
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** The contract with the C ABI, against a stand-in for the library. */
class ConversionTest {
    private class FakeLibrary(
        val output: ByteArray? = "ok".toByteArray(),
        val error: String? = null,
        val events: List<String> = emptyList(),
        val delayMs: Long = 0,
    ) : DoclingLibrary {
        val open = AtomicInteger()
        val freed = AtomicInteger()
        val running = AtomicInteger()
        val peak = AtomicInteger()
        var lastBytes: ByteArray? = null
        private val result = Memory(1)

        private fun cString(bytes: ByteArray) =
            Memory(bytes.size + 1L).apply { write(0, bytes, 0, bytes.size); setByte(bytes.size.toLong(), 0) }

        override fun docling_convert_with_progress(
            bytes: ByteArray?, len: Long, filename: String, optionsJson: String,
            callback: DoclingLibrary.ProgressCallback?, userData: Pointer?,
        ): Pointer {
            peak.accumulateAndGet(running.incrementAndGet(), ::maxOf)
            lastBytes = bytes
            Thread.sleep(delayMs)
            // As the engine does: from a thread that is not the caller's.
            thread { events.forEach { callback?.invoke(cString(it.toByteArray()), null) } }.join()
            running.decrementAndGet()
            open.incrementAndGet()
            return result
        }

        override fun docling_result_output(result: Pointer): Pointer? = output?.let(::cString)
        override fun docling_result_output_len(result: Pointer): Long = output?.size?.toLong() ?: 0
        override fun docling_result_error(result: Pointer): Pointer? = error?.let { cString(it.toByteArray()) }
        override fun docling_result_free(result: Pointer) { freed.incrementAndGet() }
        override fun docling_version(): Pointer = cString("0.0.0".toByteArray())
    }

    private val source = DocumentSource.of("a.md", byteArrayOf(1))

    @Test
    fun `binary output keeps its NUL bytes`() {
        val zip = byteArrayOf(80, 75, 0, 0, -1)
        val fake = FakeLibrary(output = zip)
        val output = Docling(fake, 1).convertBlocking(source, convertOptions { format = OutputFormat.DCLX })
        assertContentEquals(zip, output.bytes)
        assertFailsWith<IllegalStateException> { output.text }
        assertEquals(1, fake.freed.get())
    }

    @Test
    fun `an error is thrown and its result freed`() {
        val fake = FakeLibrary(output = null, error = "schlüssel fehlt")
        val e = assertFailsWith<DoclingException> { Docling(fake, 1).convertBlocking(source) }
        assertEquals("schlüssel fehlt", e.message)
        assertEquals(1, fake.freed.get())
    }

    @Test
    fun `tryConvert returns conversion errors only`(): Unit = runBlocking {
        val failing = Docling(FakeLibrary(output = null, error = "no"), 1)
        val failure = assertIs<ConversionResult.Failure>(failing.tryConvert(source))
        assertEquals("a.md", failure.filename)
        assertFailsWith<NoSuchFileException> { failing.tryConvert(DocumentSource.of(Path.of("missing.md"))) }
    }

    @Test
    fun `an empty document is a null pointer`() {
        val fake = FakeLibrary(output = byteArrayOf())
        assertEquals("", Docling(fake, 1).convertBlocking(DocumentSource.of("a.md", byteArrayOf())).text)
        assertNull(fake.lastBytes)
    }

    @Test
    fun `a file name cannot lose its extension to a NUL`() {
        assertFailsWith<IllegalArgumentException> { DocumentSource.of("a.md\u0000.pdf", byteArrayOf()) }
    }

    @Test
    fun `progress arrives in order, survives bad events, and ends with the output`() = runBlocking {
        val fake = FakeLibrary(
            events = listOf(
                """{"kind":"document_started","document_index":1,"document_name":"a.md"}""",
                "not json",
                """{"kind":"page_completed","document_index":1,"document_name":"a.md","page_no":2,"success":false,"completed_pages":1,"total_pages":9}""",
                """{"kind":"enrichment_progress","document_index":1,"document_name":"a.md","step":"s","label":"l","completed_items":1,"total_items":2}""",
                """{"kind":"from_the_future","document_index":1,"document_name":"a.md"}""",
                """{"kind":"document_completed","document_index":1,"document_name":"a.md","status":"success"}""",
            ),
        )
        val events = Docling(fake, 1).convertWithProgress(source).toList()
        val progress = events.dropLast(1).map { assertIs<ConversionEvent.Progress>(it).event }
        assertEquals(ProgressEvent.DocumentStarted("a.md"), progress[0])
        assertEquals(ProgressEvent.PageCompleted("a.md", 2, false, 1, 9), progress[1])
        assertEquals(ProgressEvent.EnrichmentProgress("a.md", "s", "l", 1, 2), progress[2])
        assertIs<ProgressEvent.Unknown>(progress[3])
        assertEquals(ProgressEvent.DocumentCompleted("a.md", "success"), progress[4])
        assertEquals("ok", assertIs<ConversionEvent.Completed>(events.last()).output.text)
    }

    @Test
    fun `conversions stay within the limit`() = runBlocking {
        val fake = FakeLibrary(delayMs = 30)
        val docling = Docling(fake, 2)
        List(8) { async { docling.convert(source) } }.awaitAll()
        assertTrue(fake.peak.get() <= 2, "peak ${fake.peak}")
        assertEquals(8, fake.freed.get())
    }
}

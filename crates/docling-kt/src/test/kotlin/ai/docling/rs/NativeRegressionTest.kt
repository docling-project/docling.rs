package ai.docling.rs

import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.runBlocking
import org.junit.jupiter.api.Assumptions.assumeTrue
import org.junit.jupiter.api.BeforeAll
import org.junit.jupiter.api.DynamicTest
import org.junit.jupiter.api.DynamicTest.dynamicTest
import org.junit.jupiter.api.TestFactory
import java.io.File
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertIs
import kotlin.test.assertTrue

/**
 * The binding against the real library. The outputs are held to the files the
 * Rust suite (`crates/docling/tests/regression.rs`) commits, so there is one
 * set of expectations and this side can only fail on what the binding does.
 *
 * Skipped without a library; `DOCLING_KT_REQUIRE_NATIVE=1` (CI) makes that a failure.
 */
class NativeRegressionTest {
    companion object {
        private lateinit var docling: Docling

        @BeforeAll
        @JvmStatic
        fun load() {
            try {
                docling = Docling.load()
            } catch (e: DoclingLibraryException) {
                if (System.getenv("DOCLING_KT_REQUIRE_NATIVE") == "1") throw e
                assumeTrue(false, "no native library: ${e.message}")
            }
        }

        private val expected = File("../docling/tests/data")
        private val corpus = File("../../tests/data")
    }

    private fun corpusFile(path: String) = DocumentSource.of(corpus.resolve(path).toPath())

    @TestFactory
    fun `outputs match the Rust suite's`(): List<DynamicTest> =
        listOf("docx", "xlsx", "pptx", "html", "csv", "md").flatMap { format ->
            expected.resolve("$format/mirror.txt").readLines().map(String::trim).filter(String::isNotEmpty)
                .flatMap { name ->
                    val source = corpusFile("$format/sources/$name")
                    listOf<Pair<String, ConvertOptionsBuilder.() -> Unit>>(
                        "md" to {},
                        "strict.md" to { strict = true },
                        "json" to { this.format = OutputFormat.JSON },
                        "html" to { this.format = OutputFormat.HTML },
                    ).mapNotNull { (suffix, options) ->
                        val file = expected.resolve("$format/expected/$name.$suffix")
                        val want = file.readText()
                        // The C ABI's HTML has placeholders for pictures, the committed one embeds them.
                        if (suffix == "html" && "data:image" in want) return@mapNotNull null
                        dynamicTest("$format/$name.$suffix") {
                            val got = docling.convertBlocking(source, convertOptions(options)).text
                            // One comparison, not assertEquals: a diff of two whole documents helps nobody.
                            val (a, b) = named(want, name) to named(got, name)
                            val at = a.commonPrefixWith(b).length
                            val from = maxOf(0, at - 60)
                            assertTrue(
                                a == b,
                                "differs at $at:\n want ${a.drop(from).take(160)}\n  got ${b.drop(from).take(160)}",
                            )
                        }
                    }
                }
        }

    /**
     * Blanks the document's own name: the C ABI calls it `a.docx`, a converted
     * path (what the Rust suite converts) `a`, and `binary_hash` is a hash of the name.
     */
    private fun named(text: String, file: String): String {
        val stem = file.substringBeforeLast('.')
        val name = "(?:${Regex.escape(file)}|${Regex.escape(stem)})"
        return listOf(
            """(?<=^  "name": ")$name(?=",$)""",
            """(?<=^    "filename": ")$name(?="$)""",
            """(?<=^    "binary_hash": )\d+""",
            """(?<=^<title>)$name(?=</title>$)""",
        ).fold(text) { t, pattern -> Regex(pattern, RegexOption.MULTILINE).replaceFirst(t, "?") }
    }

    /** The engine names an option it does not know; a wrong value type is an error too. */
    @TestFactory
    fun `the engine accepts every option`(): List<DynamicTest> {
        val source = DocumentSource.of("a.md", "# Hi\n".toByteArray())
        assertEquals(ConvertOptionsBuilder(ConvertOptions.Default).names, OptionSamples.byName.keys)
        return OptionSamples.byName.flatMap { (name, samples) ->
            samples.map { options ->
                dynamicTest(options.toString()) {
                    assertEquals(setOf(name), options.entries.keys)
                    assertTrue("Hi" in docling.convertBlocking(source, options).text)
                }
            }
        }
    }

    @TestFactory
    fun `the engine writes every format`(): List<DynamicTest> = OutputFormat.entries.map { format ->
        dynamicTest(format.name) {
            val source = DocumentSource.of("a.md", "# Hi\n".toByteArray())
            val output = docling.convertBlocking(source, convertOptions { this.format = format })
            if (format.binary) assertEquals("PK", output.bytes.decodeToString(0, 2)) else assertTrue("Hi" in output.text)
        }
    }

    @Test
    fun `text and file names are UTF-8 both ways`() {
        val text = "Grüße, 日本語, עברית 🦆"
        val output = docling.convertBlocking(
            DocumentSource.of("отчёт 🦆.md", text.toByteArray()),
            convertOptions { format = OutputFormat.JSON },
        )
        assertTrue(text in output.text)
        assertTrue("отчёт 🦆" in output.json.getValue("name").toString(), output.json["name"].toString())
    }

    @Test
    fun `a PDF text layer converts without models and reports progress`() = runBlocking {
        val events = docling.convertWithProgress(
            corpusFile("pdf/sources/multi_page.pdf"),
            convertOptions { textLayerOnly = TextLayerOnly.ON },
        ).toList()
        assertTrue(assertIs<ConversionEvent.Completed>(events.last()).output.text.isNotBlank())
        val progress = events.filterIsInstance<ConversionEvent.Progress>().map { it.event }
        assertIs<ProgressEvent.DocumentStarted>(progress.first())
        assertEquals("success", assertIs<ProgressEvent.DocumentCompleted>(progress.last()).status)
    }

    /** With the models, pages are reported by the engine's own worker threads. */
    @Test
    fun `the ML pipeline reports every page`() = runBlocking {
        assumeTrue(System.getenv("DOCLING_RS_MODELS_DIR") != null, "no models: set DOCLING_RS_MODELS_DIR")
        val events = docling.convertWithProgress(corpusFile("pdf/sources/multi_page.pdf")).toList()
        assertTrue(assertIs<ConversionEvent.Completed>(events.last()).output.text.isNotBlank())
        val pages = events.filterIsInstance<ConversionEvent.Progress>().map { it.event }
            .filterIsInstance<ProgressEvent.PageCompleted>()
        assertTrue(pages.isNotEmpty() && pages.all { it.success })
        assertEquals((1..pages.first().totalPages).toList(), pages.map { it.pageNo }.sorted())
    }

    @Test
    fun `rejections carry the engine's message`() {
        val unknown = assertFailsWith<DoclingException> {
            docling.convertBlocking(DocumentSource.of("a.nope", byteArrayOf(1)))
        }
        assertTrue("extension" in unknown.message!!)
        val corrupt = DocumentSource.of("a.docx", byteArrayOf(1, 2, 3))
        assertFailsWith<DoclingException> { docling.convertBlocking(corrupt) }
    }

    @Test
    fun `repeated conversions on one handle match fixtures and close cleanly`() {
        val shared = Docling.load()
        val pdf = corpusFile("pdf/sources/base14_fonts.pdf")
        val options = convertOptions { textLayerOnly = TextLayerOnly.ON }
        val first = shared.convertBlocking(pdf, options).text
        assertTrue(first.isNotBlank())
        repeat(3) { assertEquals(first, shared.convertBlocking(pdf, options).text) }
        shared.close()
        shared.close()
        assertFailsWith<IllegalStateException> { shared.convertBlocking(DocumentSource.of("a.md", "# Hi".toByteArray())) }
    }

    @Test
    fun `parallel conversions do not mix`() = runBlocking {
        val shared = Docling.load(maxConcurrentConversions = 8)
        val outputs = List(200) { i ->
            async { shared.convert(DocumentSource.of("$i.md", "# Title $i\n".toByteArray())).text.trim() }
        }.awaitAll()
        assertEquals(List(200) { "# Title $it" }, outputs)
    }
}

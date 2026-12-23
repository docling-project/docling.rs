package ai.docling.rs

import kotlinx.serialization.json.JsonPrimitive
import java.io.File
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertNotEquals
import kotlin.test.assertNull
import kotlin.time.Duration.Companion.milliseconds

class ConvertOptionsTest {
    @Test
    fun `defaults ask for markdown and nothing else`() {
        assertEquals("""{"to":"md"}""", ConvertOptions.Default.toJson())
    }

    @Test
    fun `values are written in the engine's spelling`() {
        val options = convertOptions {
            format = OutputFormat.JSON
            images = ImageMode.EMBEDDED
            strict = true
            pages = 2..5
            documentTimeout = 1500.milliseconds
            ocrMode = OcrMode.FULL_PAGE
            textLayerOnly = TextLayerOnly.AUTO
            videoFrames = VideoFrames.atMost(3)
            redactKinds = listOf("email", "iban")
            redactPattern = listOf("A=a,b", "B=c")
            redactMode = RedactMode.fixed("[x]")
            maxImages = 4
        }
        assertEquals(
            """{"to":"json","images":"embedded","strict":true,"pages":"2-5","document_timeout":1.5,""" +
                """"ocr_mode":"full_page","text_layer_only":"auto","video_frames":"3","redact_kinds":"email,iban",""" +
                """"redact_pattern":"A=a,b\nB=c","redact_mode":"fixed:[x]","max_images":4}""",
            options.toJson(),
        )
    }

    @Test
    fun `copy changes only the copy and null restores the default`() {
        val base = convertOptions { strict = true; ocrLang = "en" }
        val copy = base.copy {
            assertEquals("en", ocrLang)
            ocrLang = null
            assertNull(ocrLang)
        }
        assertEquals("""{"to":"md","strict":true}""", copy.toJson())
        assertEquals("""{"to":"md","strict":true,"ocr_lang":"en"}""", base.toJson())
        assertEquals(convertOptions { strict = true }, copy)
        assertNotEquals(base, copy)
    }

    @Test
    fun `secrets stay out of toString`() {
        val shown = convertOptions {
            password = "hunter2"
            vlmApiKey = "hunter2"
            pictureDescriptionApiKey = "hunter2"
        }.toString()
        assertFalse("hunter2" in shown, shown)
    }

    @Test
    fun `an item that would split in two is refused`() {
        assertFailsWith<IllegalArgumentException> { convertOptions { redactDenyTerms = listOf("Doe, Jane") } }
    }

    @Test
    fun `raw is for options without a property`() {
        assertEquals(
            """{"to":"md","brand_new":1}""",
            convertOptions { raw("brand_new", JsonPrimitive(1)) }.toJson(),
        )
        assertFailsWith<IllegalArgumentException> { convertOptions { raw("strict", JsonPrimitive(true)) } }
        assertFailsWith<IllegalArgumentException> { convertOptions { raw("to", JsonPrimitive("md")) } }
    }

    /** The other half, an option missing here, is `options_inventory.rs`' check too. */
    @Test
    fun `the properties are the rows of the option table`() {
        val documented = File("../../docs/OPTIONS.md").readLines()
            .mapNotNull { Regex("""^\| `(\w+)` \|""").find(it)?.groupValues?.get(1) }
            .toSet()
        // `skip_ocr` is `no_ocr` under its pre-2.0 name; `images` is an output option.
        assertEquals(documented - "skip_ocr" + "images", ConvertOptionsBuilder(ConvertOptions.Default).names)
    }
}

package ai.docling.rs

import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlin.properties.ReadWriteProperty
import kotlin.reflect.KProperty
import kotlin.time.Duration
import kotlin.time.DurationUnit

/** Marks the receiver of the [convertOptions] block. */
@DslMarker
public annotation class ConvertOptionsDsl

/** Builds [ConvertOptions]: `convertOptions { format = OutputFormat.JSON; strict = true }`. */
public fun convertOptions(block: ConvertOptionsBuilder.() -> Unit): ConvertOptions =
    ConvertOptions.Default.copy(block)

/** An option as it was set and as the engine reads it. */
internal class OptionEntry(val value: Any, val json: JsonElement) {
    override fun equals(other: Any?): Boolean = other is OptionEntry && other.json == json
    override fun hashCode(): Int = json.hashCode()
}

/** Immutable conversion options; build them with [convertOptions]. */
public class ConvertOptions internal constructor(
    public val format: OutputFormat,
    internal val entries: Map<String, OptionEntry>,
) {
    /** These options with the changes of [block]. */
    public fun copy(block: ConvertOptionsBuilder.() -> Unit): ConvertOptions =
        ConvertOptionsBuilder(this).apply(block).build()

    internal fun toJson(): String =
        JsonObject(mapOf("to" to JsonPrimitive(format.wire)) + entries.mapValues { it.value.json }).toString()

    override fun equals(other: Any?): Boolean =
        other is ConvertOptions && other.format == format && other.entries == entries

    override fun hashCode(): Int = 31 * format.hashCode() + entries.hashCode()

    /** Options end up in logs, so passwords and API keys are masked. */
    override fun toString(): String {
        val options = entries.map { (name, entry) ->
            val secret = name.endsWith("password") || name.endsWith("api_key")
            "$name=" + if (secret) "***" else entry.json.toString()
        }
        return (listOf("to=${format.wire}") + options).joinToString(", ", "ConvertOptions(", ")")
    }

    public companion object {
        /** Markdown, with the engine's defaults. */
        public val Default: ConvertOptions = ConvertOptions(OutputFormat.MARKDOWN, emptyMap())
    }
}

/**
 * The options of [`docling::ConvertOptions`](https://github.com/docling-project/docling.rs/blob/master/docs/OPTIONS.md),
 * under the same names in camelCase; the meaning and default of each is in that
 * table. `null`, the initial value of all of them, is the engine's default.
 */
@ConvertOptionsDsl
public class ConvertOptionsBuilder internal constructor(from: ConvertOptions) {
    private val entries: MutableMap<String, OptionEntry> = from.entries.toMutableMap()

    /** The wire names of the properties below, which register themselves here. */
    internal val names: MutableSet<String> = mutableSetOf()

    // Output
    public var format: OutputFormat = from.format
    public var images: ImageMode? by choice()
    public var strict: Boolean? by flag()
    public var compactTables: Boolean? by flag()
    public var pictureAltText: Boolean? by flag()
    /** Write the places internal links lead to into the Markdown, as `<a id="oak"></a>` (#1629). */
    public var markdownAnchors: Boolean? by flag()
    public var pageBreakPlaceholder: String? by text()
    public var formattingFallbackMode: FormattingFallbackMode? by choice()

    // Images
    /** Alias of `imageSources = ImageSources.REMOTE`. */
    public var fetchImages: Boolean? by flag()

    public var imageSources: ImageSources? by choice()

    /** Hosts [ImageSources.REMOTE] may reach: exact names or `*.suffix`. */
    public var imageHosts: List<String>? by list(",")

    public var maxImageBytes: Long? by number()
    public var maxImages: Int? by number()
    public var maxImageTotalMb: Long? by number()
    public var minImageBytes: Long? by number()

    // Declarative formats
    public var listAttachments: Boolean? by flag()
    public var parseCalendarInvitations: Boolean? by flag()
    public var skipEmptyCells: Boolean? by flag()
    /** Empty rows/columns an XLSX/XLS table may hold between its cells (#1640). */
    public var gapTolerance: Int? by number()
    /** A `## <name>` heading per XLSX/XLS sheet in the Markdown (#1640). */
    public var sheetHeadings: Boolean? by flag()

    /** Inline layout JSON or a file path. */
    public var ebcdicLayout: String? by text()

    public var encoding: String? by text()
    public var ipynbOutputs: NotebookOutputs? by choice()
    public var mediawikiReferences: MediaWikiReferences? by choice()
    public var mediawikiPreserveBold: Boolean? by flag()
    public var mediawikiPreserveItalic: Boolean? by flag()
    public var metadata: MetadataMode? by choice()
    public var trackChanges: TrackChanges? by choice()
    public var extractDiagrams: DiagramMode? by choice()
    public var renderDrawings: Boolean? by flag()
    public var useOutlineLevelForHeadings: Boolean? by flag()
    public var useWebBrowser: Boolean? by flag()
    public var xbrlTaxonomy: String? by text()

    // Audio and video
    public var asrModel: String? by text()

    /** A Whisper language code or `auto`. */
    public var asrLang: String? by text()

    public var videoFrames: VideoFrames? by choice()
    public var videoSceneThreshold: Double? by number()
    public var videoFrameMaxSide: Int? by number()
    public var videoFrameDedupe: Int? by number()

    // PDF and images
    /** 1-based, inclusive. */
    public var pages: IntRange? by option { JsonPrimitive("${it.first}-${it.last}") }

    /** Budget for the PDF pipeline; the pages done by then are the (partial) result. */
    public var documentTimeout: Duration? by option { JsonPrimitive(it.toDouble(DurationUnit.SECONDS)) }

    /** Convert PDFs without any model. */
    public var textLayerOnly: TextLayerOnly? by choice()

    public var noOcr: Boolean? by flag()

    /** Password of an encrypted PDF or Office document. */
    public var password: String? by text()

    public var forceFullPageOcr: Boolean? by flag()

    /** Page numbers and ranges, e.g. `2,5-7,12`. */
    public var forceOcrPages: String? by text()

    public var replaceBrokenTextLayer: Boolean? by flag()
    public var noTableFormer: Boolean? by flag()
    public var geometricTables: Boolean? by flag()
    public var keepTableRegions: Boolean? by flag()
    public var noTextPanels: Boolean? by flag()
    public var headingHierarchy: Boolean? by flag()
    public var scriptPositions: Boolean? by flag()
    public var ocrEngine: OcrEngine? by choice()
    public var ocrLang: String? by text()
    public var ocrMode: OcrMode? by choice()
    public var ocrScale: Double? by number()

    /** `adaptive`, `legacy`, or a factor in (0, 4]. */
    public var pdfWordGap: String? by text()

    public var pdfKeepTypography: Boolean? by flag()

    /** Accepted, but the C ABI does not hand the report out. */
    public var pdfReportRepairs: Boolean? by flag()

    /** Accepted, but the C ABI does not hand the status out. */
    public var failOnEmptyPages: Boolean? by flag()

    public var ocrTextlineOrientation: Boolean? by flag()
    public var imagesScale: Double? by number()
    public var pageImages: Boolean? by flag()
    public var useEmbeddedPictureImages: Boolean? by flag()

    // Enrichment
    public var doPictureClassification: Boolean? by flag()
    public var doCodeEnrichment: Boolean? by flag()
    public var doFormulaEnrichment: Boolean? by flag()
    public var doPictureOcr: Boolean? by flag()
    public var pictureOcrClasses: List<String>? by list(",")
    public var pictureOcrMinSide: Int? by number()
    public var pictureOcrScale: Double? by number()
    public var keepPictureImages: Boolean? by flag()
    public var convertMedia: Boolean? by flag()
    public var keepMedia: Boolean? by flag()
    public var keepSource: Boolean? by flag()
    public var doPictureDescription: Boolean? by flag()
    public var pictureDescriptionEndpoint: String? by text()
    public var pictureDescriptionModel: String? by text()
    public var pictureDescriptionApiKey: String? by text()
    public var pictureDescriptionPrompt: String? by text()
    public var pictureDescriptionMode: PictureDescriptionMode? by choice()
    public var pictureDescriptionConcurrency: Int? by number()

    // PII redaction
    /** Redact personal data before the export. Detection is not perfect: check it on your own documents. */
    public var redactPii: Boolean? by flag()

    public var redactMode: RedactMode? by choice()
    public var redactKinds: List<String>? by list(",")

    /** Extra patterns, each `NAME=REGEX`. */
    public var redactPattern: List<String>? by list("\n")

    public var redactImages: RedactImages? by choice()
    public var redactAllowTerms: List<String>? by list(",")
    public var redactDenyTerms: List<String>? by list(",")
    public var redactAllowPatterns: List<String>? by list("\n")
    public var redactNerMinScore: Double? by number()

    // Remote vision-model pipeline
    public var pipeline: Pipeline? by choice()
    public var vlmEndpoint: String? by text()
    public var vlmModel: String? by text()
    public var vlmApiKey: String? by text()
    public var vlmPrompt: String? by text()
    public var vlmMaxTokens: Int? by number()

    /**
     * Sets an option by its wire name, for one the loaded library has and this
     * binding does not. The engine rejects a name it does not know.
     */
    public fun raw(name: String, value: JsonElement) {
        require(name != "to") { "set `format` instead" }
        require(name !in names) { "`$name` has a property: set that instead" }
        entries[name] = OptionEntry(value, value)
    }

    internal fun build(): ConvertOptions = ConvertOptions(format, entries.toMap())

    private fun flag() = option<Boolean> { JsonPrimitive(it) }

    private fun text() = option<String> { JsonPrimitive(it) }

    private fun <T : Number> number() = option<T> { JsonPrimitive(it) }

    private fun <T : Wire> choice() = option<T> { JsonPrimitive(it.wire) }

    /** The wire format is one string, so an item holding the separator would become two. */
    private fun list(separator: String) = option<List<String>> { items ->
        require(items.none { separator in it }) { "an item must not contain ${JsonPrimitive(separator)}" }
        JsonPrimitive(items.joinToString(separator))
    }

    private fun <T : Any> option(encode: (T) -> JsonElement) = OptionProvider(encode)

    /** Stores a property under its wire name: `ocrLang` is `ocr_lang`. */
    private inner class OptionProvider<T : Any>(private val encode: (T) -> JsonElement) {
        operator fun provideDelegate(
            thisRef: ConvertOptionsBuilder,
            property: KProperty<*>,
        ): ReadWriteProperty<ConvertOptionsBuilder, T?> {
            val name = property.name.replace(Regex("[A-Z]")) { "_" + it.value.lowercase() }
            names += name
            return object : ReadWriteProperty<ConvertOptionsBuilder, T?> {
                // Only this property writes under its name (`raw` refuses it).
                @Suppress("UNCHECKED_CAST")
                override fun getValue(thisRef: ConvertOptionsBuilder, property: KProperty<*>): T? =
                    entries[name]?.value as T?

                override fun setValue(thisRef: ConvertOptionsBuilder, property: KProperty<*>, value: T?) {
                    if (value == null) entries -= name else entries[name] = OptionEntry(value, encode(value))
                }
            }
        }
    }
}

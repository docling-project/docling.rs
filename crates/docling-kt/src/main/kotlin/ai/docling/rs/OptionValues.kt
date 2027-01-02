package ai.docling.rs

/** Output format of a conversion (`to`). */
public enum class OutputFormat(internal val wire: String, internal val binary: Boolean = false) {
    MARKDOWN("md"),

    /** The lossless docling JSON document. */
    JSON("json"),
    TEXT("text"),
    HTML("html"),
    LATEX("latex"),
    TYPST("typst"),

    /** Pandoc's JSON AST, for `pandoc -f json`. */
    PANDOC("pandoc"),

    /** WebVTT subtitles, for audio and video. */
    VTT("vtt"),

    /** A DocLang archive: a zip, so read [ConversionOutput.bytes]. */
    DCLX("dclx", binary = true),
}

/** An option value with a fixed spelling in the options JSON. */
internal interface Wire {
    val wire: String
}

/** Pictures in Markdown and Pandoc output; the other formats have their own fixed form. */
public enum class ImageMode(override val wire: String) : Wire {
    PLACEHOLDER("placeholder"),

    /** Base64 data URIs. */
    EMBEDDED("embedded"),
}

public enum class ImageSources(override val wire: String) : Wire {
    NONE("none"),
    EMBEDDED("embedded"),
    LOCAL("local"),

    /** Network access: confine it with [ConvertOptionsBuilder.imageHosts]. */
    REMOTE("remote"),
}

public enum class FormattingFallbackMode(override val wire: String) : Wire { NONE("none"), HTML("html") }

public enum class NotebookOutputs(override val wire: String) : Wire { NONE("none"), TEXT("text") }

public enum class MediaWikiReferences(override val wire: String) : Wire {
    OMIT("omit"),
    INLINE("inline"),
    LIST("list"),
}

public enum class MetadataMode(override val wire: String) : Wire {
    NONE("none"),
    JSON("json"),
    FRONT_MATTER("frontmatter"),
}

public enum class TrackChanges(override val wire: String) : Wire {
    ACCEPT("accept"),
    REJECT("reject"),
    ALL("all"),
}

public enum class DiagramMode(override val wire: String) : Wire { MERMAID("mermaid"), NONE("none") }

public enum class TextLayerOnly(override val wire: String) : Wire {
    OFF("false"),

    /** No models: the PDF's text layer as flat paragraphs. */
    ON("true"),

    /** As [ON], with headings, lists, paragraphs and simple tables by rule. */
    STRUCTURED("structured"),

    /** The text layer when it carries the document, else the full pipeline. */
    AUTO("auto"),
}

public enum class OcrEngine(override val wire: String) : Wire { PPOCR("ppocr"), TESSERACT("tesseract") }

public enum class OcrMode(override val wire: String) : Wire {
    DEFAULT("default"),
    FULL_PAGE("full_page"),
    LAYOUT_REGIONS("layout_regions"),
    PDF_AWARE_LAYOUT_REGIONS("pdf_aware_layout_regions"),
}

public enum class PictureDescriptionMode(override val wire: String) : Wire { CAPTION("caption"), OCR("ocr") }

public enum class RedactImages(override val wire: String) : Wire {
    DROP("drop"),
    BOX_OUT("box_out"),
    KEEP("keep"),
}

public enum class Pipeline(override val wire: String) : Wire {
    STANDARD("standard"),

    /** The remote vision-model pipeline (`vlm*` options). */
    VLM("vlm"),
}

/** What a redacted span becomes. */
public class RedactMode private constructor(override val wire: String) : Wire {
    override fun equals(other: Any?): Boolean = other is RedactMode && other.wire == wire
    override fun hashCode(): Int = wire.hashCode()
    override fun toString(): String = wire

    public companion object {
        /** `[EMAIL]` */
        public val Label: RedactMode = RedactMode("label")

        /** `[EMAIL_1]`, `[EMAIL_2]`: one number per distinct value. */
        public val Pseudonym: RedactMode = RedactMode("pseudonym")

        public fun fixed(text: String): RedactMode = RedactMode("fixed:$text")
    }
}

/** How many frames a video conversion samples. */
public class VideoFrames private constructor(override val wire: String) : Wire {
    override fun equals(other: Any?): Boolean = other is VideoFrames && other.wire == wire
    override fun hashCode(): Int = wire.hashCode()
    override fun toString(): String = wire

    public companion object {
        /** Every distinct cut. */
        public val All: VideoFrames = VideoFrames("all")

        /** At most [count] frames; 0 is the transcript only. */
        public fun atMost(count: Int): VideoFrames {
            require(count >= 0) { "video frame count must not be negative" }
            return VideoFrames(count.toString())
        }
    }
}

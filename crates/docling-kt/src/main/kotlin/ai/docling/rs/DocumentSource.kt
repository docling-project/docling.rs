package ai.docling.rs

import java.nio.file.Files
import java.nio.file.Path

/**
 * A document to convert. The extension of [filename] selects the input format,
 * so bytes from an upload or a database need their real file name.
 */
public class DocumentSource private constructor(
    public val filename: String,
    private val read: () -> ByteArray,
) {
    init {
        // A C string would silently end at the NUL, and with it the extension.
        require('\u0000' !in filename) { "filename must not contain a NUL character" }
    }

    internal fun bytes(): ByteArray = read()

    override fun toString(): String = "DocumentSource($filename)"

    public companion object {
        /** A document in memory. [bytes] is not copied: do not modify it during a conversion. */
        public fun of(filename: String, bytes: ByteArray): DocumentSource =
            DocumentSource(filename) { bytes }

        /** A file, read when the conversion starts (on its background thread). */
        public fun of(path: Path): DocumentSource {
            val name = requireNotNull(path.fileName) { "not a file: $path" }
            return DocumentSource(name.toString()) { Files.readAllBytes(path) }
        }
    }
}

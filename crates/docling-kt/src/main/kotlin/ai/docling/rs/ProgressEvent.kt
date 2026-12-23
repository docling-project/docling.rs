package ai.docling.rs

import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.boolean
import kotlinx.serialization.json.int
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive

/** A progress event of a running conversion (docling's event shape). */
public sealed interface ProgressEvent {
    public val documentName: String

    public data class DocumentStarted(override val documentName: String) : ProgressEvent

    /** [success] is false for a page the document timeout cut off. Pages may finish out of order. */
    public data class PageCompleted(
        override val documentName: String,
        val pageNo: Int,
        val success: Boolean,
        val completedPages: Int,
        val totalPages: Int,
    ) : ProgressEvent

    public data class EnrichmentProgress(
        override val documentName: String,
        val step: String,
        val label: String,
        val completedItems: Int,
        val totalItems: Int,
    ) : ProgressEvent

    public data class DocumentCompleted(
        override val documentName: String,
        /** `success`, `partial_success` or `failure`. */
        val status: String,
    ) : ProgressEvent

    /** An event kind newer than this binding. */
    public data class Unknown(override val documentName: String, val json: JsonObject) : ProgressEvent

    public companion object {
        internal fun parse(json: String): ProgressEvent {
            val event = Json.parseToJsonElement(json).jsonObject
            fun field(name: String) = event.getValue(name).jsonPrimitive
            val document = event["document_name"]?.jsonPrimitive?.content.orEmpty()
            return when (event["kind"]?.jsonPrimitive?.content) {
                "document_started" -> DocumentStarted(document)
                "page_completed" -> PageCompleted(
                    document,
                    pageNo = field("page_no").int,
                    success = field("success").boolean,
                    completedPages = field("completed_pages").int,
                    totalPages = field("total_pages").int,
                )
                "enrichment_progress" -> EnrichmentProgress(
                    document,
                    step = field("step").content,
                    label = field("label").content,
                    completedItems = field("completed_items").int,
                    totalItems = field("total_items").int,
                )
                "document_completed" -> DocumentCompleted(document, field("status").content)
                else -> Unknown(document, event)
            }
        }
    }
}

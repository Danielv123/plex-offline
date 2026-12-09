package app.plexoffline

import org.json.JSONArray
import org.json.JSONObject

/** One sidecar subtitle of a [PlayRequest] (`player::native::NativeSubtitle`). */
class SubtitleSpec(
    val uri: String,
    val language: String?,
    val title: String,
    val forced: Boolean,
    val hearingImpaired: Boolean,
    val selected: Boolean,
    val codec: String?,
) {
    val isRemote: Boolean get() = uri.startsWith("http://") || uri.startsWith("https://")
}

/**
 * `player::native::NativePlayRequest` from the Rust core.
 *
 * [headers] carry the Plex token: never log them (toString leaves them out on purpose).
 */
class PlayRequest(
    val sessionId: Long,
    val serverId: String,
    val ratingKey: String,
    val title: String,
    /**
     * "local" (downloaded file), "stream" (from the Plex server) or "partial" (still
     * downloading: read through the core's range server on 127.0.0.1, which holds requests
     * for bytes that haven't arrived yet).
     */
    val source: String,
    /** Absolute file path (local) or http(s) URL (stream, partial). */
    val uri: String,
    val headers: Map<String, String>,
    val startMs: Long,
    val durationMs: Long,
    val subtitles: List<SubtitleSpec>,
    val audioLanguages: List<String>,
    val subtitleLanguages: List<String>,
    val message: String?,
) {
    val isStream: Boolean get() = source == "stream"
    val isPartial: Boolean get() = source == "partial"
    /** Read over HTTP (stream or partial) rather than from a local file. */
    val isHttp: Boolean get() = isStream || isPartial

    override fun toString(): String =
        "PlayRequest(session=$sessionId, $serverId/$ratingKey '$title', $source, start=$startMs ms, " +
            "${subtitles.size} subtitles, audio=$audioLanguages, subs=$subtitleLanguages)"

    companion object {
        fun parse(json: String): PlayRequest {
            val o = JSONObject(json)
            val headers = mutableMapOf<String, String>()
            o.optJSONObject("headers")?.let { h ->
                for (k in h.keys()) headers[k] = h.getString(k)
            }
            val subs = mutableListOf<SubtitleSpec>()
            o.optJSONArray("subtitles")?.let { a ->
                for (i in 0 until a.length()) {
                    val s = a.getJSONObject(i)
                    subs += SubtitleSpec(
                        uri = s.getString("uri"),
                        language = s.optStringOrNull("language"),
                        title = s.optString("title", ""),
                        forced = s.optBoolean("forced"),
                        hearingImpaired = s.optBoolean("hearing_impaired"),
                        selected = s.optBoolean("selected"),
                        codec = s.optStringOrNull("codec"),
                    )
                }
            }
            return PlayRequest(
                sessionId = o.getLong("session_id"),
                serverId = o.optString("server_id"),
                ratingKey = o.optString("rating_key"),
                title = o.optString("title"),
                source = o.optString("source", "local"),
                uri = o.getString("uri"),
                headers = headers,
                startMs = o.optLong("start_ms", 0),
                durationMs = o.optLong("duration_ms", 0),
                subtitles = subs,
                audioLanguages = o.optJSONArray("audio_languages").strings(),
                subtitleLanguages = o.optJSONArray("subtitle_languages").strings(),
                message = o.optStringOrNull("message"),
            )
        }

        private fun JSONObject.optStringOrNull(k: String): String? =
            if (isNull(k) || !has(k)) null else optString(k).takeIf { it.isNotEmpty() }

        private fun JSONArray?.strings(): List<String> {
            if (this == null) return emptyList()
            return (0 until length()).mapNotNull { optString(it).trim().takeIf { s -> s.isNotEmpty() } }
        }
    }
}

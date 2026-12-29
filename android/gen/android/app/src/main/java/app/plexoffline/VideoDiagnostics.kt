package app.plexoffline

/** Most recent results in this process. Never retain Google data, extractor output or URLs. */
internal object VideoDiagnostics {
    enum class Browser { OPENED, UNAVAILABLE }
    enum class Reader { LOADING, SIGN_IN, DISPLAYED, NO_CARDS, PAGE_ERROR, ENGINE_ERROR, CANCELLED, CLEARED }
    enum class Playback { NATIVE, SAVED, EMBEDDED, PLAYER_ERROR, EMBED_ERROR, EMBED_TIMEOUT }

    data class Status(val result: Enum<*>, val code: Int? = null) {
        override fun toString() = result.name + (code?.let { " ($it)" } ?: "")
    }

    @Volatile var browser: Browser? = null
    @Volatile var reader: Reader? = null
    @Volatile var apiSignIn: Status? = null
    @Volatile var stream: Status? = null
    @Volatile var playback: Status? = null

    private val feedResults = java.util.concurrent.ConcurrentHashMap<VideoFeed, String>()

    fun feed(page: VideoFeed, status: Reader, count: Int? = null) {
        reader = status
        feedResults[page] = if (count == null) status.name else "${status.name} ($count)"
    }

    fun resetFeeds() = feedResults.clear()

    fun report() = listOf(
        "YouTube browser launch: ${browser ?: "-"}",
        "YouTube feed reader: ${reader ?: "-"}",
        "YouTube native feeds: " + VideoFeed.entries.joinToString(", ") { "${it.label} ${feedResults[it] ?: "-"}" },
        "YouTube API authorization: ${apiSignIn ?: "-"}",
        "YouTube stream: ${stream ?: "-"} (yt-dlp ${BuildConfig.YT_DLP_VERSION})",
        "YouTube playback: ${playback ?: "-"}"
    ).joinToString("\n")
}

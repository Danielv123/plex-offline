package app.plexoffline

/** Most recent results in this process. Never retain Google data, extractor output or URLs. */
internal object VideoDiagnostics {
    enum class Playback { NATIVE, SAVED, EMBEDDED, PLAYER_ERROR, EMBED_ERROR, EMBED_TIMEOUT }

    data class Status(val result: Enum<*>, val code: Int? = null) {
        override fun toString() = result.name + (code?.let { " ($it)" } ?: "")
    }

    @Volatile var signIn: Status? = null
    @Volatile var stream: Status? = null
    @Volatile var playback: Status? = null

    fun report() = listOf(
        "YouTube sign-in: ${signIn ?: "-"}",
        "YouTube stream: ${stream ?: "-"} (yt-dlp ${BuildConfig.YT_DLP_VERSION})",
        "YouTube playback: ${playback ?: "-"}"
    ).joinToString("\n")
}

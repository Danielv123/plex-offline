package app.plexoffline

import java.net.URI

/** Only the video ID survives a paste/share. Never pass shared text, arbitrary
 * extractor URLs, playlist parameters or caller-selected paths to yt-dlp. */
object VideoLink {
    private val idPattern = Regex("[A-Za-z0-9_-]{11}")
    private val watchHosts = setOf("www.youtube.com", "youtube.com", "m.youtube.com", "music.youtube.com")
    private val link = Regex("""https?://[^\s<>"']+""", RegexOption.IGNORE_CASE)

    fun validId(id: String) = idPattern.matches(id)

    fun exportName(video: OfflineVideo, extension: String): String {
        require(validId(video.id))
        require(extension in setOf("mp4", "mkv", "webm", "mov"))
        val title = video.title.filter { it >= ' ' && it !in "/\\:*?\"<>|" }
            .take(66).trim(' ', '.')
        return (if (title.isBlank() || title == video.id) "" else "$title ") + "[" + video.id + "]." + extension
    }

    fun url(id: String): String {
        require(validId(id))
        return "https://www.youtube.com/watch?v=$id"
    }

    fun resumeUrl(id: String, positionMs: Long): String =
        url(id) + if (positionMs >= 1000) "&t=${positionMs / 1000}s" else ""

    fun parse(text: String): String? {
        if (text.length !in 1..4096) return null
        val value = text.trim()
        val uri = runCatching { URI(value) }.getOrNull() ?: return null
        if (uri.scheme?.lowercase() !in setOf("https", "http") || uri.rawUserInfo != null || uri.port != -1) return null
        val host = uri.host?.lowercase() ?: return null
        if (!host.equals(uri.rawAuthority, ignoreCase = true)) return null
        val path = uri.rawPath ?: return null
        val id = when {
            host == "youtu.be" -> path.removePrefix("/")
            host !in watchHosts -> return null
            path == "/watch" -> uri.rawQuery.orEmpty().split('&')
                .filter { it.startsWith("v=") }.singleOrNull()?.substring(2)
            path.startsWith("/shorts/") -> path.removePrefix("/shorts/")
            path.startsWith("/live/") -> path.removePrefix("/live/")
            path.startsWith("/embed/") -> path.removePrefix("/embed/")
            else -> null
        }
        return id?.takeIf(::validId)
    }

    fun shared(text: String): String? {
        if (text.length > 4096) return null
        val candidate = link.findAll(text).singleOrNull()?.value ?: return null
        return parse(candidate)
    }
}

enum class VideoQuality(val label: String, val height: Int) {
    SD("360p", 360), HD("720p", 720), FULL_HD("1080p", 1080), ORIGINAL("Best available", 0);

    fun format(): String {
        val limit = if (height > 0) "[height<=$height]" else ""
        return "bv$limit+ba/b$limit"
    }
}

data class OfflineVideo(
    val id: String,
    val title: String,
    val quality: VideoQuality,
    val state: State,
    val progress: Int,
    val error: String,
    val position: Long,
    val watched: Boolean = false,
) {
    enum class State { QUEUED, PAUSED, READY, FAILED, REMOVING }
}

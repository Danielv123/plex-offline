package app.plexoffline

import android.app.Application
import android.content.Context
import android.os.SystemClock
import androidx.core.content.edit
import androidx.lifecycle.AndroidViewModel
import org.json.JSONArray
import org.json.JSONObject
import java.net.URI

/** Explicit foreground pages. A sign-in, video or channel page never becomes a feed. */
internal enum class VideoFeed(val path: String, val view: String, val label: String) {
    HOME("/", "recommended", "Home"),
    SUBSCRIPTIONS("/feed/subscriptions", "subscriptions", "Subscriptions"),
    HISTORY("/feed/history", "history", "History");

    val url get() = "https://m.youtube.com$path"
    // YouTube owns the redirect to Google. Only a fixed, local feed path
    // is allowed as the return destination, even after a failed navigation.
    val signInUrl get() = "https://www.youtube.com/signin?next=" + path.replace("/", "%2F")

    companion object {
        private val youtube = setOf("www.youtube.com", "m.youtube.com")
        private val sites = youtube + setOf("youtube.com", "accounts.youtube.com", "consent.youtube.com",
            "accounts.google.com", "consent.google.com", "myaccount.google.com")

        /** Neither the navigation bar nor a result retains URL parameters. */
        fun host(url: String?): String? {
            if (url == null || !url.startsWith("https://")) return null
            val host = url.substring(8).substringBefore('/').substringBefore('?').substringBefore('#')
            return host.takeIf { it in sites }
        }

        fun page(url: String?): VideoFeed? {
            if (host(url) !in youtube) return null
            val path = runCatching { URI(url!!.substringBefore('?').substringBefore('#')).rawPath }.getOrNull()
            return entries.singleOrNull { it.path == path }
        }

        fun named(value: String?) = entries.singleOrNull { it.view == value }
    }
}

/** Native feed sheets live only as long as the hub. No private list in a saved
 * state bundle, a database, logs, or the public discovery cache. */
internal class VideoFeeds(app: Application) : AndroidViewModel(app) {
    private val settings = app.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
    private val pages = mutableMapOf<VideoFeed, Snapshot>()
    private var revision = generation(app)
    var opening: VideoFeed? = null
    var initial = true

    data class Snapshot(val videos: JSONArray, val updated: Long, val interrupted: Boolean = false) {
        fun current() = !interrupted && SystemClock.elapsedRealtime() - updated in 0L..90_000L
    }

    val connected get() = settings.getBoolean(CONNECTED, false)
    var live: Boolean
        get() = connected && settings.getBoolean("showFeeds", true)
        set(value) = settings.edit { putBoolean("showFeeds", value) }

    fun get(page: VideoFeed): Snapshot? {
        val latest = generation(getApplication())
        if (revision != latest) {
            revision = latest
            pages.clear()
        }
        return pages[page]
    }

    fun interrupted(page: VideoFeed) {
        get(page)?.let { pages[page] = it.copy(interrupted = true) }
    }

    fun accept(page: VideoFeed, videos: JSONArray, setup: Boolean) {
        if (setup) {
            pages.clear()
            revision = generation(getApplication()) + 1
            settings.edit {
                putLong("generation", revision)
                putBoolean(CONNECTED, true)
                putBoolean("showFeeds", true)
            }
        }
        pages[page] = Snapshot(videos, SystemClock.elapsedRealtime())
    }

    fun disconnect() {
        pages.clear()
        VideoDiagnostics.resetFeeds()
        settings.edit {
            putLong("generation", generation(getApplication()) + 1)
            remove(CONNECTED)
            remove("showFeeds")
        }
    }

    override fun onCleared() {
        if (pages.isNotEmpty()) VideoThumbnails.clear()
        pages.clear()
    }

    companion object {
        private const val PREFS = "youtube-reader"
        private const val CONNECTED = "useReader"
        fun generation(ctx: Context) = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getLong("generation", 0)
        fun enabled(ctx: Context) = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).getBoolean(CONNECTED, false)

        // Treat even extension output as untrusted. The Rust reader checks the
        // same schema before applying bookmarks. Bound the ActivityResult too.
        private val keys = setOf("id", "title", "author", "channel", "duration", "percent")
        private val channel = Regex("UC[A-Za-z0-9_-]{22}")

        fun checked(videos: JSONArray): String? {
            if (videos.length() !in 1..120) return null
            for (index in 0 until videos.length()) {
                val row = videos.optJSONObject(index) ?: return null
                if (row.length() != keys.size || !keys.all(row::has)) return null
                val id = row.opt("id") as? String ?: return null
                val title = row.opt("title") as? String ?: return null
                val author = row.opt("author") as? String ?: return null
                val by = row.opt("channel") as? String ?: return null
                if (!VideoLink.validId(id) || by.isNotEmpty() && !channel.matches(by) ||
                    title.isBlank() || title.codePointCount(0, title.length) > 240 ||
                    author.codePointCount(0, author.length) > 120 ||
                    title.any(Char::isISOControl) || author.any(Char::isISOControl) ||
                    !row.inRange("duration", 604_800_000) || !row.inRange("percent", 100)) return null
            }
            return videos.toString().takeIf { it.length <= 96 * 1024 }
        }

        private fun JSONObject.inRange(name: String, max: Long): Boolean {
            val value = opt(name) as? Number ?: return false
            return value.toLong() in 0L..max && value.toDouble() == value.toLong().toDouble()
        }
    }
}

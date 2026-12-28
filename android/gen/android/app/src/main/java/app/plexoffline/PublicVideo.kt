package app.plexoffline

import android.content.Context
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull
import okhttp3.OkHttpClient
import org.json.JSONArray
import org.json.JSONObject
import java.io.IOException
import java.util.concurrent.TimeUnit

/** Public searches and explicitly selected public videos use a credential-free runtime. */
internal object PublicVideo {
    private fun lookup(value: String) = YoutubeDLRequest(value)
        .addOption("--ignore-config")
        .addOption("--no-plugin-dirs")
        .addOption("--no-remote-components")
        .addOption("--no-cache-dir")
        .addOption("--skip-download")
        .addOption("--no-warnings")
        .addOption("--socket-timeout", 12)
        .addOption("--extractor-retries", 1)
        .addOption("--retries", 1)

    fun search(ctx: Context, text: String): JSONArray {
        val query = text.trim().take(150)
        require(query.isNotBlank() && query.none { it.isISOControl() })
        try {
            return VideoAccount.call(ctx, "find") { put("query", query) }.getJSONArray("videos")
        } catch (_: VideoAccount.Problem) {
            if (Thread.currentThread().isInterrupted) throw InterruptedException()
        }
        VideoDownload.initialize(ctx, merging = false)
        val request = lookup("ytsearch15:$query").addOption("--flat-playlist")
            .addOption("--playlist-end", 15)
            .addOption("--print", "%(.{id,title,channel,channel_id,uploader,timestamp})j")
        val result = YoutubeDL.execute(request).out
        check(result.length < 256 * 1024)
        val videos = JSONArray()
        val seen = hashSetOf<String>()
        for (line in result.lineSequence().filter { it.startsWith("{") }.take(15)) {
            val item = JSONObject(line)
            val id = item.optString("id")
            if (!VideoLink.validId(id) || !seen.add(id)) continue
            val channel = item.optString("channel_id").takeIf { it.matches(Regex("UC[A-Za-z0-9_-]{22}")) }.orEmpty()
            val author = item.optString("channel").takeUnless { it.isBlank() || it == "null" }
                ?: item.optString("uploader", "")
            videos.put(VideoAccount.clip(id, item.optString("title", id))
                .put("channel", channel).put("author", author.take(100))
                .put("published", item.optLong("timestamp", 0L) * 1000))
        }
        return videos
    }

    // Sensitive signed URL, in memory only. No data class toString or logging.
    class Track(val url: String, val agent: String)
    class Stream(val title: String, val video: Track, val audio: Track?, val direct: Boolean = false)
    enum class Lookup { OPENING, INNERTUBE, YT_DLP, TIMEOUT }

    fun streamError(issue: VideoDownload.Failure) = when (issue) {
        VideoDownload.Failure.QUALITY -> "No compatible public MP4 found"
        VideoDownload.Failure.SIGN_IN -> "YouTube requires sign-in for this video"
        VideoDownload.Failure.UNAVAILABLE -> "Could not open the public stream"
        else -> issue.message
    }

    fun validCdn(raw: String): Boolean {
        val uri = raw.toHttpUrlOrNull() ?: return false
        return uri.isHttps && uri.port == 443 && uri.username.isEmpty() && uri.password.isEmpty() &&
            uri.fragment == null && uri.host.endsWith(".googlevideo.com")
    }

    val http by lazy {
        OkHttpClient.Builder().connectTimeout(12, TimeUnit.SECONDS).readTimeout(30, TimeUnit.SECONDS)
            .followSslRedirects(false).addNetworkInterceptor { chain ->
                if (!validCdn(chain.request().url.toString())) throw IOException("Invalid stream source")
                chain.proceed(chain.request())
            }.build()
    }

    internal fun streamRequest(id: String, quality: VideoQuality): YoutubeDLRequest {
        require(VideoLink.validId(id))
        val limit = quality.height.takeIf { it > 0 } ?: 1080
        val video = "[protocol=https][vcodec^=avc1][ext=mp4][height<=$limit]"
        val progressive = "best$video[acodec^=mp4a]"
        val separate = "bestvideo$video+bestaudio[protocol=https][acodec^=mp4a][ext=m4a]"
        // Prefer a single connection for the low-bandwidth preset.
        val formats = if (quality == VideoQuality.SD) "$progressive/$separate" else "$separate/$progressive"
        return lookup(VideoLink.url(id)).addOption("--no-playlist")
            .addOption("--match-filters", "!is_live & live_status!=is_upcoming")
            .addOption("--format", formats)
            .addOption("--print", "%(.{id,title,availability,has_drm,is_live,url,http_headers,requested_formats})j")
    }

    fun resolve(ctx: Context, id: String, quality: VideoQuality, tryDirect: Boolean = true): Stream {
        if (tryDirect) {
            val limit = quality.height.takeIf { it > 0 } ?: 1080
            try {
                val direct = VideoAccount.call(ctx, "stream") { put("id", id); put("height", limit) }
                if (direct.optString("id") == id && validCdn(direct.optString("url"))) {
                    return Stream(direct.optString("title", id),
                        Track(direct.getString("url"), direct.optString("agent")), null, direct = true)
                }
            } catch (_: VideoAccount.Problem) {
                if (Thread.currentThread().isInterrupted) throw InterruptedException()
            }
        }
        val request = streamRequest(id, quality)
        VideoDownload.initialize(ctx, merging = false)
        val output = YoutubeDL.execute(request).out.trim()
        check(output.length <= 128 * 1024)
        return parseStream(id, JSONObject(output))
    }

    internal fun parseStream(id: String, item: JSONObject): Stream {
        check(item.getString("id") == id && !item.optBoolean("is_live") && !item.optBoolean("has_drm"))
        check(item.isNull("availability") || item.optString("availability") in setOf("public", "unlisted"))
        val title = item.optString("title", id).take(200)
        if (item.isNull("requested_formats")) return Stream(title, track(item), null)
        val tracks = item.getJSONArray("requested_formats")
        check(tracks.length() == 2)
        val video = tracks.getJSONObject(0)
        val audio = tracks.getJSONObject(1)
        check(video.optString("vcodec").startsWith("avc1") && video.optString("acodec") == "none")
        check(audio.optString("acodec").startsWith("mp4a") && audio.optString("vcodec") == "none")
        return Stream(title, track(video), track(audio))
    }

    private fun track(item: JSONObject): Track {
        check(!item.optBoolean("has_drm"))
        val url = item.getString("url")
        check(validCdn(url))
        val agent = item.optJSONObject("http_headers")?.optString("User-Agent").orEmpty()
        check(agent.length <= 1024 && agent.none { it.isISOControl() })
        return Track(url, agent)
    }
}

package app.plexoffline

import android.content.Context
import android.os.StatFs
import com.yausername.ffmpeg.FFmpeg
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLException
import com.yausername.youtubedl_android.YoutubeDLRequest
import org.json.JSONTokener
import java.io.File

/**
 * Public videos only. Plex/Google credentials, browser storage and remote
 * configuration are deliberately absent from this process.
 */
internal object VideoDownload {
    private const val TITLE = "po-title:"
    private const val PROGRESS = "po-progress:"
    private const val MIN_FREE_MIB = 512L

    @Synchronized
    fun initialize(ctx: Context, merging: Boolean = true) {
        try {
            prepare(ctx, merging)
        } catch (_: LinkageError) {
            // Includes failure to initialize the ZIP reader in an optimized build.
            throw RuntimeUnavailable()
        } catch (_: Exception) {
            throw RuntimeUnavailable()
        }
    }

    class RuntimeUnavailable : Exception()

    private fun prepare(ctx: Context, merging: Boolean) {
        // The wrapper caches the raw resource permanently. Invalidate only its
        // own copy after an APK update with a newer, build-verified release.
        val prefs = ctx.getSharedPreferences("video-runtime", Context.MODE_PRIVATE)
        if (prefs.getString("release", null) != BuildConfig.YT_DLP_VERSION) {
            val base = File(ctx.noBackupFilesDir, YoutubeDL.baseName)
            val binary = File(File(base, YoutubeDL.ytdlpDirName), YoutubeDL.ytdlpBin)
            check(!binary.exists() || binary.delete())
        }
        YoutubeDL.init(ctx)
        prefs.edit().putString("release", BuildConfig.YT_DLP_VERSION).apply()
        if (merging) FFmpeg.init(ctx)
    }

    fun request(video: OfflineVideo, dir: File, bandwidthKiB: Long = 0): YoutubeDLRequest =
        YoutubeDLRequest(VideoLink.url(video.id))
            .addOption("--ignore-config")
            .addOption("--no-plugin-dirs")
            .addOption("--no-remote-components")
            .addOption("--no-playlist")
            .addOption("--match-filters", "!is_live & live_status!=is_upcoming")
            .addOption("--continue")
            .addOption("--part")
            .addOption("--no-overwrites")
            .addOption("--no-simulate")
            .addOption("--socket-timeout", 25)
            .addOption("--retries", 5)
            .addOption("--fragment-retries", 5)
            .addOption("--retry-sleep", "http:exp=1:30")
            .addOption("--retry-sleep", "fragment:exp=1:30")
            .addOption("--abort-on-unavailable-fragments")
            .addOption("--format", video.quality.format())
            .apply {
                if (video.quality != VideoQuality.ORIGINAL) {
                    // At equal resolution prefer broadly supported TV and phone codecs.
                    addOption("--format-sort", "res,vcodec:h264,acodec:aac")
                }
                if (bandwidthKiB > 0) addOption("--limit-rate", bandwidthKiB * 1024)
            }
            .addOption("--merge-output-format", "mp4/mkv")
            .addOption("--output", File(dir, "video.%(ext)s").absolutePath)
            .addOption("--color", "never")
            .addOption("--newline")
            .addOption("--progress")
            .addOption("--progress-delta", "1")
            .addOption("--progress-template", "download:$PROGRESS%(progress._percent_str)s|" +
                "%(progress.speed)s|%(progress.eta)s|%(info.vcodec)s|%(info.acodec)s")
            .addOption("--print", "before_dl:$TITLE%(title)j")

    /** yt-dlp reports video and audio separately. ETA applies to the current stream. */
    data class Transfer(val percent: Int?, val part: String, val speedKiB: Long?, val etaSeconds: Long?)

    fun transfer(line: String): Transfer? {
        if (!line.startsWith(PROGRESS)) return null
        val fields = line.removePrefix(PROGRESS).split('|', limit = 5)
        val percent = fields[0].trim().removeSuffix("%").toFloatOrNull()
            ?.takeIf { it.isFinite() && it in 0f..100f }?.toInt()?.coerceAtMost(99)
        val part = when {
            fields.getOrNull(3) == "none" -> "Audio"
            fields.getOrNull(4) == "none" -> "Video"
            else -> "Saving"
        }
        val speed = fields.getOrNull(1)?.toDoubleOrNull()
            ?.takeIf { it.isFinite() && it > 0 }?.let { (it / 1024).toLong().coerceAtLeast(1) }
        val eta = fields.getOrNull(2)?.toLongOrNull()?.takeIf { it > 0 }
        return Transfer(percent, part, speed, eta)
    }

    enum class Failure(val message: String) {
        STORAGE("Low storage"),
        SIGN_IN("Requires YouTube sign-in"),
        QUALITY("Quality unavailable"),
        NETWORK("Connection interrupted"),
        RUNTIME("Could not start the video tools"),
        UNAVAILABLE("Video unavailable or transfer failed")
    }

    /** Extractor output can contain private media URLs. Only report a fixed category. */
    fun classify(error: Throwable): Failure {
        val reason = (error as? YoutubeDLException)?.message.orEmpty().lowercase()
        return when {
            error is RuntimeUnavailable || error is LinkageError -> Failure.RUNTIME
            "no space left" in reason -> Failure.STORAGE
            "sign in" in reason || "private video" in reason || "members-only" in reason -> Failure.SIGN_IN
            "requested format is not available" in reason -> Failure.QUALITY
            "timed out" in reason || "network is unreachable" in reason ||
                "connection reset" in reason || "name resolution" in reason ||
                "unable to resolve host" in reason || "failed to resolve" in reason -> Failure.NETWORK
            else -> Failure.UNAVAILABLE
        }
    }

    fun failure(error: Exception) = classify(error).message

    class LowStorage : Exception()

    fun run(ctx: Context, video: OfflineVideo, report: (Transfer) -> Unit, update: (Int, String?) -> Unit) {
        val dir = VideoStore.directory(ctx, video.id)
        check(dir.isDirectory || dir.mkdirs())
        val config = Background.config(ctx)
        val minFree = config.reserveMiB.coerceAtLeast(MIN_FREE_MIB) * 1024 * 1024
        if (StatFs(dir.path).availableBytes < minFree) throw LowStorage()
        initialize(ctx)
        val thread = Thread.currentThread()
        if (thread.isInterrupted) throw InterruptedException()
        val gate = Any()
        var closed = false
        var last = -1
        val low = java.util.concurrent.atomic.AtomicBoolean(false)
        try {
            YoutubeDL.execute(request(video, dir, config.bandwidthKiB), "video-" + video.id, false) { _, _, line ->
                // The wrapper reads stdout on a separate thread which may briefly
                // outlive a cancelled job. Never interrupt a reused worker thread.
                synchronized(gate) {
                    if (closed) return@synchronized
                    if (line.startsWith(TITLE)) {
                        val title = runCatching { JSONTokener(line.removePrefix(TITLE)).nextValue() as? String }.getOrNull()
                        update(video.progress, title)
                    }
                    val transfer = transfer(line) ?: return@synchronized
                    report(transfer)
                    // Unknown-length streams may never produce a percentage.
                    if (runCatching { StatFs(dir.path).availableBytes < minFree }.getOrDefault(true)) {
                        low.set(true)
                        thread.interrupt()
                    }
                    val progress = transfer.percent
                    if (progress != null && progress != last) {
                        last = progress
                        update(progress, null)
                    }
                }
            }
        } catch (e: InterruptedException) {
            if (low.get()) throw LowStorage()
            throw e
        } finally {
            synchronized(gate) { closed = true }
        }
        check(VideoStore.file(ctx, video.id) != null) { "No complete video" }
    }
}

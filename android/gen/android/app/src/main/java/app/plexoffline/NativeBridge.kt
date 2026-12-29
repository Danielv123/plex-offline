package app.plexoffline

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.util.Log

/**
 * The JNI seam between the Rust core (android/src/bridge.rs) and Android.
 *
 * Rust -> Kotlin: the @JvmStatic methods below are called from Rust threads with the
 * application context; they must not assume an activity exists.
 * Kotlin -> Rust: the `native*` external functions.
 */
object NativeBridge {
    private const val TAG = "PlexOffline"

    @Volatile
    private var appContext: Context? = null

    init {
        // Normally already loaded by the activity; needed when the system starts one of our
        // services in a fresh process (then the core is not running: see nativeIsCoreRunning).
        try {
            System.loadLibrary("plex_offline_android_lib")
        } catch (e: Throwable) {
            Log.e(TAG, "cannot load the native library", e)
        }
    }

    // ---------------------------------------------------------------- Kotlin -> Rust

    /** The default network changed. */
    @JvmStatic external fun nativeOnNetwork(connected: Boolean, metered: Boolean)

    /** Retry downloads/sync now (app became visible, background job started). */
    @JvmStatic external fun nativeKick()

    /** True once the Rust core runs in this process. */
    @JvmStatic external fun nativeIsCoreRunning(): Boolean

    /** Private video library requests. The optional access token is short-lived and never logged. */
    @JvmStatic external fun nativeVideo(request: String, access: String?): String?
    @JvmStatic external fun nativeVideoHistory(fd: Int): Int
    @JvmStatic external fun nativeVideoThumbnail(video: String, persist: Boolean): ByteArray?

    /** Rust finished one account shelf. Other feeds can still be downloading. */
    @JvmStatic fun onVideoFeedsChanged() = VideoAccount.feedsChanged.postValue(Unit)

    /**
     * Player callback (JSON of `player::native::NativePlayerEvent`, e.g.
     * `{"type":"progress","position_ms":1000,"duration_ms":60000,"paused":false}`).
     */
    @JvmStatic external fun nativeOnPlayerEvent(sessionId: Long, json: String)

    /**
     * Download state of the file session [sessionId] plays while it is still downloading
     * (JSON of `download::PlaybackInfo`: complete, total_bytes, have_bytes, ahead_bytes,
     * speed_bps, message, ranges, ...); null when the session doesn't play a partial file.
     * Cheap, but it takes core locks: call it off the main thread.
     */
    @JvmStatic external fun nativePlaybackInfo(sessionId: Long): String?

    fun playbackInfo(sessionId: Long): String? = try {
        nativePlaybackInfo(sessionId)
    } catch (e: Throwable) {
        Log.w(TAG, "playbackInfo: $e")
        null
    }

    /**
     * Start the core without an activity (Android restarted our download job/service in a
     * fresh process, e.g. after the process was killed or after a reboot). Idempotent.
     */
    @JvmStatic external fun nativeStartHeadless(ctx: Context, dataDir: String, cacheDir: String, externalFilesDir: String): Boolean

    /** JSON {wifi_only, background_sync_hours, background_charging_only}; "" before start. */
    @JvmStatic external fun nativeBackgroundConfig(): String

    /** Background policy (see Background). false blocks until transfers checkpointed. */
    @JvmStatic external fun nativeSetDownloadsAllowed(allowed: Boolean)

    /** Run a sync pass and wait: 1 ok, 0 failed, -1 timeout. Blocks. */
    @JvmStatic external fun nativeSyncNow(timeoutMs: Long): Int

    fun setDownloadsAllowed(allowed: Boolean) {
        try {
            nativeSetDownloadsAllowed(allowed)
        } catch (e: Throwable) {
            Log.w(TAG, "setDownloadsAllowed: $e")
        }
    }

    fun syncNow(timeoutMs: Long): Int = try {
        nativeSyncNow(timeoutMs)
    } catch (e: Throwable) {
        Log.w(TAG, "syncNow: $e")
        -1
    }

    /** The application context, for Rust -> Kotlin calls (set before the core can start). */
    fun attach(ctx: Context) {
        if (appContext == null) appContext = ctx.applicationContext
    }

    /**
     * Make sure the core runs in this process (starting it headless if needed). Blocks while
     * the core starts: call it off the main thread.
     */
    fun ensureCore(ctx: Context): Boolean {
        attach(ctx)
        if (coreRunning()) return true
        val app = ctx.applicationContext
        return try {
            Log.i(TAG, "starting the core headless")
            nativeStartHeadless(
                app,
                app.dataDir.absolutePath,
                app.cacheDir.absolutePath,
                app.getExternalFilesDir(null)?.absolutePath ?: "",
            )
        } catch (e: Throwable) {
            Log.e(TAG, "headless start failed", e)
            false
        }
    }

    /** nativeIsCoreRunning without crashing when the library failed to load. */
    fun coreRunning(): Boolean = try {
        nativeIsCoreRunning()
    } catch (e: Throwable) {
        false
    }

    fun kick() {
        try {
            nativeKick()
        } catch (e: Throwable) {
            Log.w(TAG, "kick: $e")
        }
    }

    fun context(): Context? = appContext

    // ---------------------------------------------------------------- Rust -> Kotlin

    /** Called once by the core when it is built, before its services start. */
    @JvmStatic
    fun init(ctx: Context) {
        val app = ctx.applicationContext
        attach(app)
        Notifications.createChannels(app)
        NetworkMonitor.start(app)
        Background.onCoreStarted(app)
        Log.i(TAG, "native bridge ready")
    }

    /** Settings that shape background jobs changed (JSON as nativeBackgroundConfig). */
    @JvmStatic
    fun onBackgroundConfig(json: String) {
        val ctx = appContext ?: return
        Background.storeConfig(ctx, json)
    }

    /** JSON of Rust `app::platform::PowerStatus`. */
    @JvmStatic
    fun powerStatus(): String? {
        val ctx = appContext ?: return null
        return Background.powerStatus(ctx)
    }

    /** Open the battery-optimization page. null = ok, else an error message. */
    @JvmStatic
    fun openBatterySettings(): String? {
        val ctx = appContext ?: return "not initialised"
        return Background.openBatterySettings(ctx)
    }

    @JvmStatic
    fun regularVersion(): String? = appContext?.let { AppUpdate.installed(it)?.versionName }

    @JvmStatic
    fun videoDiagnostics(): String = VideoDiagnostics.report()

    /**
     * Open the system installer for a downloaded app update (an APK in cache/updates/, shared
     * through the FileProvider). Android checks the signature and asks the user; if installs
     * from this app are not allowed yet it offers the setting. null = ok, else an error message.
     */
    @JvmStatic
    fun installApk(path: String, separate: Boolean): String? {
        val ctx = appContext ?: return "not initialised"
        return try {
            AppUpdate.validate(ctx, java.io.File(path), separate)?.let { return it }
            val uri = androidx.core.content.FileProvider.getUriForFile(
                ctx, "${ctx.packageName}.fileprovider", java.io.File(path))
            val i = Intent(Intent.ACTION_VIEW)
                .setDataAndType(uri, "application/vnd.android.package-archive")
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
            ctx.startActivity(i)
            Log.i(TAG, "opened the installer for an app update")
            null
        } catch (e: Exception) {
            Log.w(TAG, "cannot open the installer: $e")
            "Cannot open the installer: ${e.message}"
        }
    }

    /** Event notification (download finished/failed, subtitles ready). */
    @JvmStatic
    fun notify(title: String, text: String, warning: Boolean): Boolean {
        val ctx = appContext ?: return false
        return Notifications.showEvent(ctx, title, text, warning)
    }

    /**
     * JSON of `app::platform::DownloadActivity`, pushed when it changes and every ~30 s.
     * false = not taken (no context yet): the core sends it again.
     */
    @JvmStatic
    fun onDownloadActivity(json: String): Boolean {
        val ctx = appContext ?: return false
        DownloadWork.update(ctx, DownloadActivity.parse(json))
        return true
    }

    /** Open an https link in the browser (fallback when the Tauri opener has no activity). */
    @JvmStatic
    fun openUrl(url: String): Boolean {
        val ctx = appContext ?: return false
        return try {
            val i = Intent(Intent.ACTION_VIEW, Uri.parse(url))
            i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            ctx.startActivity(i)
            true
        } catch (e: Exception) {
            Log.w(TAG, "openUrl: $e")
            false
        }
    }

    @JvmStatic
    fun openVideoLibrary(): Boolean {
        val ctx = appContext ?: return false
        return runCatching {
            ctx.startActivity(Intent(ctx, VideoHubActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        }.isSuccess
    }

    /** null if the player can play, else a message for the user. */
    @JvmStatic
    fun playerUnavailableReason(): String? = PlayerBridge.unavailableReason()

    /** Start playback (JSON of `player::native::NativePlayRequest`). null = ok, else error. */
    @JvmStatic
    fun playerPlay(json: String): String? {
        val ctx = appContext ?: return "not initialised"
        return PlayerBridge.play(ctx, json)
    }

    /** "stop" | "pause" | "resume" | "seek" (arg = position ms). null = ok, else error. */
    @JvmStatic
    fun playerCommand(sessionId: Long, command: String, arg: Long): String? =
        PlayerBridge.command(sessionId, command, arg)
}

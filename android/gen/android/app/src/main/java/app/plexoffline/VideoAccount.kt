package app.plexoffline

import android.content.Context
import android.net.ConnectivityManager
import androidx.lifecycle.MutableLiveData
import androidx.work.Constraints
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import com.google.android.gms.auth.api.identity.AuthorizationRequest
import com.google.android.gms.auth.api.identity.AuthorizationResult
import com.google.android.gms.auth.api.identity.Identity
import com.google.android.gms.common.api.Scope
import com.google.android.gms.tasks.Tasks
import org.json.JSONArray
import org.json.JSONObject
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

/** No access tokens in intents, preferences, WorkManager input, logs, or video requests. */
internal object VideoAccount {
    private const val READ = "https://www.googleapis.com/auth/youtube.readonly"
    private const val WRITE = "https://www.googleapis.com/auth/youtube"
    private const val DRIVE = "https://www.googleapis.com/auth/drive.appdata"
    val network = Executors.newFixedThreadPool(2)
    val refreshes = Executors.newSingleThreadExecutor()
    val feedsChanged = MutableLiveData<Unit>()
    class Problem(val reason: String) : Exception()

    fun call(ctx: Context, op: String, access: String? = null, args: JSONObject.() -> Unit = {}): JSONObject {
        if (!NativeBridge.ensureCore(ctx.applicationContext)) throw Problem("Video library unavailable")
        val request = JSONObject().put("op", op).apply(args)
        val data = NativeBridge.nativeVideo(request.toString(), access) ?: throw Problem("Video library unavailable")
        val result = JSONObject(data)
        if (result.has("error")) throw Problem(result.getString("error"))
        return result
    }

    fun clip(id: String, title: String): JSONObject {
        require(VideoLink.validId(id))
        return JSONObject().put("id", id).put("title", title.take(200).ifBlank { id })
    }

    fun resume(entry: JSONObject?, fallback: Long = 0) =
        entry?.takeIf {
            it.optLong("seen") == 0L &&
                (!it.optBoolean("remote") || it.optLong("position") > 0 || it.optBoolean("watched"))
        }?.getLong("position") ?: fallback

    fun position(ctx: Context, id: String, fallback: Long = 0) =
        resume(call(ctx, "position") { put("id", id) }.optJSONObject("history"), fallback)

    fun withProgress(ctx: Context, videos: List<OfflineVideo>): List<OfflineVideo> {
        val entries = hashMapOf<String, JSONObject>()
        val saved = videos.filter { it.state == OfflineVideo.State.READY }
        for (part in saved.chunked(500)) {
            val rows = call(ctx, "saved") { put("ids", JSONArray(part.map { it.id })) }
            for (id in rows.keys()) entries[id] = rows.getJSONObject(id)
        }
        return videos.map { v ->
            val entry = entries[v.id] ?: return@map v
            v.copy(position = entry.getLong("position"), watched = entry.getBoolean("watched"))
        }
    }

    fun record(ctx: Context, id: String, title: String, position: Long, duration: Long, ended: Boolean,
               native: Boolean, immediate: Boolean = false) {
        val saved = call(ctx, "record") {
            put("clip", clip(id, title))
            put("position", position.coerceAtLeast(0))
            put("duration", duration.coerceAtLeast(0))
            put("ended", ended)
            put("native", native)
        }
        if (saved.optBoolean("pending")) VideoSyncWorker.schedule(ctx, immediate || ended)
    }

    fun request(devices: Boolean, write: Boolean): AuthorizationRequest =
        AuthorizationRequest.builder().setRequestedScopes(buildList {
            add(Scope(if (write) WRITE else READ))
            if (devices) add(Scope(DRIVE))
        }).build()

    fun grant(result: AuthorizationResult, devices: Boolean, write: Boolean): String {
        val canRead = result.grantedScopes.contains(READ) || result.grantedScopes.contains(WRITE)
        if (result.hasResolution() || !canRead || (write && !result.grantedScopes.contains(WRITE)) ||
            (devices && !result.grantedScopes.contains(DRIVE))) throw Problem("Reconnect your Google account")
        return result.accessToken?.takeIf { it.isNotBlank() } ?: throw Problem("Reconnect your Google account")
    }

    /** Only the foreground Account action can launch Google's consent screen. */
    fun silent(ctx: Context, state: JSONObject): String {
        val devices = state.optBoolean("sync")
        val write = state.optBoolean("playlist") || state.optBoolean("reporting")
        val result = Tasks.await(Identity.getAuthorizationClient(ctx.applicationContext)
            .authorize(request(devices, write)), 20, TimeUnit.SECONDS)
        return grant(result, devices, write)
    }

    fun enabled(state: JSONObject) = state.optBoolean("sync") || state.optBoolean("playlist") ||
        state.optBoolean("reporting")

    fun hasReports(state: JSONObject): Boolean {
        val progress = state.optJSONObject("progress") ?: return false
        return state.optBoolean("reporting") && (progress.optInt("queued") > 0 || progress.optInt("unconfirmed") > 0)
    }

    fun autoSyncAllowed(ctx: Context) = !Background.config(ctx).wifiOnly ||
        ctx.getSystemService(ConnectivityManager::class.java)?.isActiveNetworkMetered == false

    /** A failure on one service must not prevent the other queue from draining. */
    fun sync(ctx: Context, state: JSONObject, token: String): Boolean {
        if (!autoSyncAllowed(ctx)) return false
        val drive = !state.optBoolean("sync") || runCatching {
            !call(ctx, "sync", token).optBoolean("pending")
        }.getOrDefault(false)
        val playlist = !state.optBoolean("playlist") || runCatching {
            call(ctx, "sync_playlist", token).getInt("queue") == 0
        }.getOrDefault(false)
        val progress = !hasReports(state) || runCatching {
            call(ctx, "sync_youtube", token) { put("force", false) }.getInt("queued") == 0
        }.getOrDefault(false)
        feedsChanged.postValue(Unit)
        return drive && playlist && progress
    }
}

class VideoSyncWorker(ctx: Context, args: WorkerParameters) : Worker(ctx, args) {
    override fun doWork(): Result {
        val ctx = applicationContext
        return try {
            val state = VideoAccount.call(ctx, "status")
            if (!state.optBoolean("sync") && state.optInt("queue") == 0 && !VideoAccount.hasReports(state))
                return Result.success()
            if (!VideoAccount.autoSyncAllowed(ctx)) return Result.retry()
            val token = VideoAccount.silent(ctx, state)
            when {
                VideoAccount.sync(ctx, state, token) -> Result.success()
                runAttemptCount < 5 -> Result.retry()
                else -> Result.failure()
            }
        } catch (_: Exception) {
            // Explicit reauthorization is done from Account. Durable SQLite
            // checkpoints remain pending after the bounded retry window.
            if (runAttemptCount < 5) Result.retry() else Result.failure()
        }
    }

    companion object {
        private const val NOW = "youtube-device-sync"
        private const val PERIODIC = "youtube-watch-positions"

        private fun constraints(ctx: Context) = Constraints.Builder().setRequiredNetworkType(
            if (Background.config(ctx).wifiOnly) NetworkType.UNMETERED else NetworkType.CONNECTED
        ).build()

        fun schedule(ctx: Context, immediate: Boolean = false) {
            val work = OneTimeWorkRequestBuilder<VideoSyncWorker>()
                .setInitialDelay(if (immediate) 0L else 45L, TimeUnit.SECONDS)
                .setConstraints(constraints(ctx)).build()
            WorkManager.getInstance(ctx).enqueueUniqueWork(NOW, ExistingWorkPolicy.KEEP, work)
        }

        fun enable(ctx: Context, on: Boolean) {
            val work = WorkManager.getInstance(ctx)
            if (on) {
                val periodic = PeriodicWorkRequestBuilder<VideoSyncWorker>(1, TimeUnit.HOURS)
                    .setConstraints(constraints(ctx)).build()
                work.enqueueUniquePeriodicWork(PERIODIC, ExistingPeriodicWorkPolicy.UPDATE, periodic)
            } else {
                work.cancelUniqueWork(NOW)
                work.cancelUniqueWork(PERIODIC)
            }
        }
    }
}

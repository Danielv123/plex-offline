package app.plexoffline

import android.app.job.JobInfo
import android.app.job.JobScheduler
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.wifi.WifiManager
import android.os.Build
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import androidx.core.content.ContextCompat

/**
 * Keeps the process alive and visible while downloads are active.
 *
 * Android 14+ (API 34): a user-initiated data transfer job (JobScheduler, setUserInitiated):
 * no 6 h/day cap like the dataSync foreground service has on Android 15+, survives the app
 * going to the background, and shows our progress notification. It can only be scheduled
 * while the app is visible; when that fails we fall back to the service below and retry the
 * job the next time the app is opened.
 *
 * Android 8-13 (or as fallback): a dataSync foreground service. Its Android 15+ timeout
 * (onTimeout) stops the service gracefully; the core keeps its byte-exact resume point, and
 * the work is restarted the next time the app is visible.
 *
 * From the background (a Background window job, or work queued while the app is closed) the
 * same start is attempted: Android allows it on 8-11, and on 12+ only for apps exempt from
 * battery optimizations. When it isn't allowed, Background runs short windows instead.
 *
 * While downloads only wait (for a network, or for a retry backoff: DownloadActivity.dormant)
 * the job/service is stopped and its locks released; a Background window job with the right
 * network constraint / delay continues later.
 *
 * The Rust core does the actual downloading; this only drives process priority and the
 * notification from the `DownloadActivity` the core pushes (on change and every ~30 s).
 */
object DownloadWork {
    private const val TAG = "PlexOffline"
    const val JOB_ID = 4711
    /** A just-started job/service gets this long to come up before it counts as gone. */
    private const val START_GRACE_MS = 30_000L
    /** Dormant this long before the foreground work is stopped (avoid flapping). */
    private const val DORMANT_GRACE_MS = 20_000L

    @Volatile var last: DownloadActivity = DownloadActivity.IDLE
        private set
    /** "job" | "service" | null */
    @Volatile var mode: String? = null
        private set
    private var modeSince = 0L
    /** Work wanted but could not be started (app in background): retry when visible. */
    @Volatile private var pending = false
    /** Last failed start from the background (don't retry on every progress update). */
    private var failedAt = 0L
    private var dormantSince = 0L

    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null

    @Synchronized
    fun update(ctx: Context, a: DownloadActivity) {
        last = a
        Background.rememberPendingWork(ctx, a.active)
        val now = SystemClock.elapsedRealtime()
        // Never trust `mode` alone: the job/service may have ended without telling us.
        if (mode != null && now - modeSince > START_GRACE_MS && !workAlive()) {
            Log.w(TAG, "background download work ($mode) is gone; restarting it if needed")
            setMode(null)
            pending = a.active
            releaseLocks()
        }
        if (!a.active) {
            pending = false
            dormantSince = 0L
            Background.cancelWindow(ctx)
            if (mode != null) stop(ctx, "downloads idle") else Notifications.cancelProgress(ctx)
            return
        }
        if (a.dormant) {
            if (dormantSince == 0L) dormantSince = now
            if (mode != null && now - dormantSince >= DORMANT_GRACE_MS) {
                stop(ctx, if (a.waitingNetwork) "waiting for a network" else "waiting ${a.retryInSecs}s to retry")
                pending = false
                Background.scheduleWindow(ctx, nextWindowDelay(a), "continue when downloads can run")
            }
            if (mode != null || Background.windowRunning()) Notifications.updateProgress(ctx, a)
            return
        }
        dormantSince = 0L
        // If the process dies (low memory, swiped away on some devices, crash), this
        // persisted job restarts the core and the downloads; a no-op while they run.
        Background.scheduleWindow(ctx, Background.SAFETY_WINDOW_DELAY_MS, "safety net while downloading")
        when {
            mode != null -> Notifications.updateProgress(ctx, a)
            Background.visible || failedAt == 0L || now - failedAt > 60_000 -> {
                start(ctx)
                // Not promoted inside a background window: still show what it does.
                if (mode == null && Background.windowRunning()) Notifications.updateProgress(ctx, a)
            }
            Background.windowRunning() -> Notifications.updateProgress(ctx, a)
        }
    }

    /** Delay of the next background window while work is left. */
    fun nextWindowDelay(a: DownloadActivity): Long = when {
        a.retryInSecs != null -> (a.retryInSecs * 1000).coerceIn(30_000L, Background.NEXT_WINDOW_DELAY_MS)
        // The window's network constraint (unmetered with Wi-Fi only) does the waiting.
        a.waitingNetwork -> 60_000L
        else -> Background.NEXT_WINDOW_DELAY_MS
    }

    /** The app became visible: start work that couldn't be started from the background. */
    @Synchronized
    fun onAppVisible(ctx: Context) {
        if (last.active && !last.dormant && (mode == null || pending)) {
            Log.i(TAG, "app visible: starting background download work")
            start(ctx)
        }
    }

    /** The job/service was (re)started by the system, e.g. in a fresh process. */
    @Synchronized
    fun onWorkRunning(ctx: Context, how: String) {
        setMode(how)
        Background.changed(ctx)
    }

    private fun setMode(m: String?) {
        mode = m
        modeSince = SystemClock.elapsedRealtime()
    }

    private fun workAlive(): Boolean = when (mode) {
        "job" -> Build.VERSION.SDK_INT >= 34 && DownloadJobService.running
        "service" -> DownloadService.running || DownloadService.startPending
        else -> false
    }

    private fun start(ctx: Context) {
        if (Build.VERSION.SDK_INT >= 34 && scheduleJob(ctx)) {
            setMode("job")
            pending = false
            failedAt = 0L
            Background.changed(ctx)
            return
        }
        try {
            DownloadService.stopRequested = false
            DownloadService.startPending = true
            ContextCompat.startForegroundService(ctx, Intent(ctx, DownloadService::class.java))
            setMode("service")
            failedAt = 0L
            // On 34+ the service is only a stand-in: try the job again when visible.
            pending = Build.VERSION.SDK_INT >= 34
        } catch (e: Exception) {
            // ForegroundServiceStartNotAllowedException (background start, Android 12+
            // without a battery-optimization exemption): Background windows take over.
            Log.w(TAG, "cannot start the download service now: $e")
            DownloadService.startPending = false
            setMode(null)
            pending = true
            failedAt = SystemClock.elapsedRealtime()
        }
        Background.changed(ctx)
    }

    private fun scheduleJob(ctx: Context): Boolean {
        if (Build.VERSION.SDK_INT < 34) return false
        val js = ctx.getSystemService(JobScheduler::class.java)
        if (js.getPendingJob(JOB_ID) != null) return true
        val a = last
        val job = JobInfo.Builder(JOB_ID, ComponentName(ctx, DownloadJobService::class.java))
            .setUserInitiated(true)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
            .setEstimatedNetworkBytes((a.bytesTotal - a.bytesDone).coerceAtLeast(1L), 0L)
            // Survives reboots: the job restarts the core headless and downloads resume.
            .setPersisted(true)
            .build()
        return try {
            val ok = js.schedule(job) == JobScheduler.RESULT_SUCCESS
            Log.i(TAG, "user-initiated download job scheduled: $ok")
            if (ok) stopService(ctx)
            ok
        } catch (e: Exception) {
            Log.w(TAG, "cannot schedule the user-initiated job: $e")
            false
        }
    }

    private fun stop(ctx: Context, why: String) {
        Log.i(TAG, "$why: stopping background download work ($mode)")
        setMode(null)
        Background.changed(ctx)
        if (Build.VERSION.SDK_INT >= 34) {
            DownloadJobService.finish()
            ctx.getSystemService(JobScheduler::class.java).cancel(JOB_ID)
        }
        stopService(ctx)
        releaseLocks()
        Notifications.cancelProgress(ctx)
    }

    /**
     * Stop the foreground service. One that was asked to start but hasn't called
     * startForeground yet must not be stopped from outside (the system would crash the app:
     * "did not then call startForeground"): it stops itself once it is in the foreground.
     */
    private fun stopService(ctx: Context) {
        if (DownloadService.startPending) {
            DownloadService.stopRequested = true
            return
        }
        if (DownloadService.running) ctx.stopService(Intent(ctx, DownloadService::class.java))
    }

    /** The job/service (`which`) was stopped by the system (timeout, quota, user, failure). */
    @Synchronized
    fun onStoppedBySystem(ctx: Context, which: String, why: String) {
        // A service stopping after the job took over (or vice versa), or after we stopped it
        // ourselves, changes nothing.
        if (mode != which) return
        Log.w(TAG, "background download work ($which) stopped: $why")
        setMode(null)
        pending = last.active
        releaseLocks()
        Background.changed(ctx)
    }

    @Synchronized
    fun acquireLocks(ctx: Context, wake: Boolean) {
        if (wifiLock == null) {
            val wm = ctx.applicationContext.getSystemService(WifiManager::class.java)
            // FULL_LOW_LATENCY only works while the app is in the foreground; HIGH_PERF keeps
            // the radio at full speed in the background too (deprecated, still honoured).
            @Suppress("DEPRECATION")
            wifiLock = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "PlexOffline:downloads").apply {
                setReferenceCounted(false)
                acquire()
            }
        }
        // Jobs hold a wake lock for us; the foreground service needs its own.
        if (wake && wakeLock == null) {
            val pm = ctx.getSystemService(PowerManager::class.java)
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "PlexOffline:downloads").apply {
                setReferenceCounted(false)
                acquire(6 * 60 * 60 * 1000L)
            }
        }
    }

    @Synchronized
    fun releaseWakeLock() {
        wakeLock?.let { if (it.isHeld) it.release() }
        wakeLock = null
    }

    @Synchronized
    fun releaseLocks() {
        wifiLock?.let { if (it.isHeld) it.release() }
        wifiLock = null
        releaseWakeLock()
    }
}

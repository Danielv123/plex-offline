package app.plexoffline

import android.app.Activity
import android.app.ActivityManager
import android.app.Application
import android.app.job.JobInfo
import android.app.job.JobScheduler
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.provider.Settings
import android.util.Log
import org.json.JSONObject
import java.util.concurrent.Executors

/**
 * When may the core transfer bytes, and how does the app make progress while it is closed.
 *
 * Downloads may run while (a) an activity of ours is visible, (b) the user-initiated job or
 * the dataSync foreground service runs (DownloadWork), or (c) a background window job runs
 * (BackgroundJobService). Otherwise the core is told to hold: running transfers checkpoint
 * (byte-exact resume point) and wait, and the status says why ("Continues in the background in
 * short bursts; open the app for full speed").
 *
 * Background windows are regular JobScheduler jobs, so Android grants them ~10 minutes each:
 *  - JOB_PERIODIC: every `background_sync_hours` (default 2 h): starts the core headless, runs a
 *    sync pass (pull watch state, push pending changes, rules -> enqueue), then downloads.
 *  - JOB_WINDOW: one-off "continue soon" job, scheduled when work is left but the app went to
 *    the background without a foreground job/service, and after each window that ended with
 *    work left. Expedited on Android 12+ (runs right away while quota lasts).
 * Both require an unmetered network when "Download on Wi-Fi only" is on (so Android starts them
 * when Wi-Fi comes back), optionally charging, and are persisted across reboots.
 * Inside a window DownloadWork tries to promote to the foreground job/service; Android allows
 * that from the background on Android 8-11, and on 12+ only when the app is exempt from battery
 * optimizations. Otherwise the window ends after WINDOW_MS and the next one continues.
 */
object Background {
    private const val TAG = "PlexOffline"
    const val JOB_PERIODIC = 4712
    const val JOB_WINDOW = 4713
    /** Regular jobs may run up to 10 minutes; leave time for the checkpoint. */
    const val WINDOW_MS = 9 * 60_000L
    /** Next window after one that ended with work left (Android may defer it further). */
    const val NEXT_WINDOW_DELAY_MS = 15 * 60_000L
    /** Pending while downloads run, in case the process dies. */
    const val SAFETY_WINDOW_DELAY_MS = 15 * 60_000L
    private const val PREFS = "background"

    @Volatile private var started = 0
    @Volatile private var alive = 0
    private val runningJobs = HashSet<Int>()
    @Volatile private var lastPushed: Boolean? = null
    /** When the pending JOB_WINDOW is due (elapsedRealtime; 0 = unknown, e.g. after a restart). */
    private var windowDueAt = 0L
    /** Ordered, off the main thread: holding waits for transfers to checkpoint. */
    private val pusher = Executors.newSingleThreadExecutor { r -> Thread(r, "bg-policy") }

    data class Config(val wifiOnly: Boolean, val hours: Int, val chargingOnly: Boolean,
                      val bandwidthKiB: Long, val reserveMiB: Long)

    // ------------------------------------------------------------ activity visibility

    fun install(app: Application) {
        app.registerActivityLifecycleCallbacks(object : Application.ActivityLifecycleCallbacks {
            override fun onActivityCreated(a: Activity, b: Bundle?) { alive++ }
            override fun onActivityDestroyed(a: Activity) { alive = (alive - 1).coerceAtLeast(0) }
            override fun onActivityStarted(a: Activity) {
                started++
                changed(a.applicationContext)
                DownloadWork.onAppVisible(a.applicationContext)
            }
            override fun onActivityStopped(a: Activity) {
                started = (started - 1).coerceAtLeast(0)
                changed(a.applicationContext)
            }
            override fun onActivityResumed(a: Activity) {}
            override fun onActivityPaused(a: Activity) {}
            override fun onActivitySaveInstanceState(a: Activity, b: Bundle) {}
        })
    }

    val visible: Boolean get() = started > 0

    @Synchronized fun windowRunning(): Boolean = runningJobs.isNotEmpty()

    fun allowed(): Boolean = visible || DownloadWork.mode != null || windowRunning()

    /** Re-evaluate and tell the core (deduplicated, in order). */
    fun changed(ctx: Context) {
        val a: Boolean
        synchronized(this) {
            a = allowed()
            if (a == lastPushed) return
            lastPushed = a
            push(a)
        }
        val w = DownloadWork.last
        if (!a && w.active) {
            scheduleWindow(ctx, if (w.dormant) DownloadWork.nextWindowDelay(w) else 0L, "app left with work queued")
        }
    }

    /** Every policy change goes through the one executor, so they reach the core in order. */
    private fun push(a: Boolean) = pusher.submit {
        if (NativeBridge.coreRunning()) {
            Log.i(TAG, "downloads ${if (a) "allowed" else "held"} (visible=$visible work=${DownloadWork.mode} windows=${runningJobs.size})")
            NativeBridge.setDownloadsAllowed(a)
        }
    }

    /** The core just started in this process: give it the current policy. */
    fun onCoreStarted(ctx: Context) {
        val a = allowed()
        // An activity being created (Tauri starts the core in onCreate, before onStart) will
        // allow downloads a moment later: don't hold in between.
        synchronized(this) {
            if (a || alive == 0) {
                lastPushed = a
                push(a)
            } else {
                lastPushed = null
            }
        }
        configFromCore(ctx)
    }

    // ------------------------------------------------------------ window jobs

    @Synchronized fun jobStarted(ctx: Context, id: Int) {
        runningJobs.add(id)
        changed(ctx)
    }

    /**
     * A window job ended. Holds (with checkpoint) when nothing else may run, then plans the
     * next window if work is left. Blocking: call it from the job's worker thread.
     */
    fun jobEnded(ctx: Context, id: Int) {
        val hold = synchronized(this) {
            runningJobs.remove(id)
            if (allowed()) {
                null
            } else {
                Log.i(TAG, "background window ended: holding downloads")
                lastPushed = false
                push(false)
            }
        }
        if (hold == null) {
            changed(ctx)
            return
        }
        // Wait, so the job is still alive while transfers checkpoint.
        try {
            hold.get()
        } catch (e: Exception) {
            Log.w(TAG, "holding downloads: $e")
        }
        if (DownloadWork.mode == null) Notifications.cancelProgress(ctx)
        val w = DownloadWork.last
        if (w.active) scheduleWindow(ctx, DownloadWork.nextWindowDelay(w), "work left after the window")
    }

    private fun jobScheduler(ctx: Context) = ctx.getSystemService(JobScheduler::class.java)

    /** One-off window ("continue soon"). No-op while one is running or a sooner one is pending. */
    @Synchronized
    fun scheduleWindow(ctx: Context, delayMs: Long, why: String) {
        if (JOB_WINDOW in runningJobs) return
        val js = jobScheduler(ctx)
        val pending = js.getPendingJob(JOB_WINDOW)
        val due = android.os.SystemClock.elapsedRealtime() + delayMs
        // Keep a pending window unless this one should run sooner (replaces e.g. the safety
        // net). Unknown due time (process restarted): only an immediate one replaces it.
        if (pending != null) {
            val keep = if (windowDueAt == 0L) delayMs > 0 || pending.minLatencyMillis == 0L else due >= windowDueAt
            if (keep) return
        }
        val cfg = config(ctx)
        fun builder(): JobInfo.Builder = JobInfo.Builder(JOB_WINDOW, ComponentName(ctx, BackgroundJobService::class.java))
            .setRequiredNetworkType(if (cfg.wifiOnly) JobInfo.NETWORK_TYPE_UNMETERED else JobInfo.NETWORK_TYPE_ANY)
            .setPersisted(true)
        val tries = ArrayList<JobInfo>()
        if (delayMs == 0L && Build.VERSION.SDK_INT >= 31 && !cfg.chargingOnly) {
            tries.add(builder().setExpedited(true).build())
        }
        tries.add(builder().apply {
            if (delayMs > 0) setMinimumLatency(delayMs)
            if (cfg.chargingOnly) setRequiresCharging(true)
        }.build())
        for (job in tries) {
            try {
                if (js.schedule(job) == JobScheduler.RESULT_SUCCESS) {
                    windowDueAt = due
                    Log.i(TAG, "background window scheduled ($why; delay ${delayMs / 1000}s, " +
                        "expedited=${Build.VERSION.SDK_INT >= 31 && job.isExpedited}, wifiOnly=${cfg.wifiOnly}, charging=${cfg.chargingOnly})")
                    return
                }
            } catch (e: Exception) {
                Log.w(TAG, "cannot schedule a background window: $e")
            }
        }
    }

    /** Nothing left to do: drop a pending window. */
    @Synchronized
    fun cancelWindow(ctx: Context) {
        if (JOB_WINDOW in runningJobs) return
        val js = jobScheduler(ctx)
        if (js.getPendingJob(JOB_WINDOW) != null) js.cancel(JOB_WINDOW)
        windowDueAt = 0L
    }

    /** Periodic sync + download window; rescheduled only when its constraints change. */
    fun schedulePeriodic(ctx: Context) {
        val cfg = config(ctx)
        val sig = "${cfg.hours}/${cfg.wifiOnly}/${cfg.chargingOnly}"
        val js = jobScheduler(ctx)
        val prefs = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        if (js.getPendingJob(JOB_PERIODIC) != null && prefs.getString("periodic_sig", null) == sig) return
        // Rescheduling a running job would stop it: let it finish, the next call updates it.
        synchronized(this) { if (JOB_PERIODIC in runningJobs) return }
        val interval = cfg.hours * 3_600_000L
        val job = JobInfo.Builder(JOB_PERIODIC, ComponentName(ctx, BackgroundJobService::class.java))
            .setPeriodic(interval, (interval / 2).coerceAtMost(3_600_000L))
            .setRequiredNetworkType(if (cfg.wifiOnly) JobInfo.NETWORK_TYPE_UNMETERED else JobInfo.NETWORK_TYPE_ANY)
            .setRequiresCharging(cfg.chargingOnly)
            .setRequiresBatteryNotLow(!cfg.chargingOnly)
            .setPersisted(true)
            .build()
        try {
            val ok = js.schedule(job) == JobScheduler.RESULT_SUCCESS
            if (ok) prefs.edit().putString("periodic_sig", sig).apply()
            Log.i(TAG, "periodic background sync scheduled every ${cfg.hours} h (wifiOnly=${cfg.wifiOnly}, charging=${cfg.chargingOnly}): $ok")
        } catch (e: Exception) {
            Log.w(TAG, "cannot schedule the periodic background sync: $e")
        }
    }

    /** BOOT_COMPLETED / MY_PACKAGE_REPLACED: (re)schedule from the cached config. */
    fun onBoot(ctx: Context, why: String) {
        Log.i(TAG, "$why: scheduling background work")
        schedulePeriodic(ctx)
        val prefs = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        if (prefs.getBoolean("pending_work", false)) scheduleWindow(ctx, 0L, why)
    }

    // ------------------------------------------------------------ config cache

    fun config(ctx: Context): Config {
        val p = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        return Config(
            wifiOnly = p.getBoolean("wifi_only", true),
            hours = p.getInt("hours", 2).coerceIn(1, 24),
            chargingOnly = p.getBoolean("charging_only", false),
            bandwidthKiB = p.getLong("bandwidth_kib", 0),
            reserveMiB = p.getLong("reserve_mib", 512),
        )
    }

    /** JSON from the core (`bridge::background_config_json`). */
    fun storeConfig(ctx: Context, json: String) {
        if (json.isEmpty()) return
        val old = config(ctx)
        try {
            val o = JSONObject(json)
            ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit()
                .putBoolean("wifi_only", o.optBoolean("wifi_only", true))
                .putLong("bandwidth_kib", o.optLong("bandwidth_limit_kbps", 0).coerceIn(0, 1_000_000))
                .putLong("reserve_mib", o.optLong("min_free_space_mb", 512).coerceIn(0, 1_000_000))
                .putInt("hours", o.optInt("background_sync_hours", 2))
                .putBoolean("charging_only", o.optBoolean("background_charging_only", false))
                .apply()
        } catch (e: Exception) {
            Log.w(TAG, "bad background config $json: $e")
            return
        }
        val updated = config(ctx)
        if (old.wifiOnly != updated.wifiOnly || old.bandwidthKiB != updated.bandwidthKiB ||
            old.reserveMiB != updated.reserveMiB) {
            VideoStore.io.execute {
                if (VideoStore.get(ctx).next() != null) VideoWorker.plan(ctx, replace = true)
            }
        }
        schedulePeriodic(ctx)
        // A pending window keeps its old constraints: replace it.
        val js = jobScheduler(ctx)
        if (js.getPendingJob(JOB_WINDOW) != null && !windowRunning()) {
            js.cancel(JOB_WINDOW)
            synchronized(this) { windowDueAt = 0L }
            val w = DownloadWork.last
            if (w.active && !allowed()) {
                scheduleWindow(ctx, if (w.dormant) DownloadWork.nextWindowDelay(w) else 0L, "settings changed")
            }
        }
    }

    private fun configFromCore(ctx: Context) {
        try {
            storeConfig(ctx, NativeBridge.nativeBackgroundConfig())
        } catch (e: Throwable) {
            Log.w(TAG, "background config: $e")
        }
    }

    /** Remember whether work is queued, for scheduling after a reboot without the core. */
    fun rememberPendingWork(ctx: Context, pending: Boolean) {
        val p = ctx.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
        if (p.getBoolean("pending_work", false) != pending) p.edit().putBoolean("pending_work", pending).apply()
    }

    // ------------------------------------------------------------ battery

    /** JSON of Rust `PowerStatus`. */
    fun powerStatus(ctx: Context): String {
        val pm = ctx.getSystemService(PowerManager::class.java)
        val am = ctx.getSystemService(ActivityManager::class.java)
        return JSONObject()
            .put("ignoring_battery_optimizations", pm.isIgnoringBatteryOptimizations(ctx.packageName))
            .put("background_restricted", Build.VERSION.SDK_INT >= 28 && am.isBackgroundRestricted)
            .put("power_save_mode", pm.isPowerSaveMode)
            .put("device_idle", pm.isDeviceIdleMode)
            .toString()
    }

    /**
     * Restricted ("background usage" off) -> the app's settings page (Battery -> Unrestricted);
     * optimized -> the system prompt to exempt the app; already exempt -> the app's settings.
     * null = opened, else an error message.
     */
    fun openBatterySettings(ctx: Context): String? {
        val pm = ctx.getSystemService(PowerManager::class.java)
        val am = ctx.getSystemService(ActivityManager::class.java)
        val pkg = Uri.parse("package:${ctx.packageName}")
        val restricted = Build.VERSION.SDK_INT >= 28 && am.isBackgroundRestricted
        val intents = ArrayList<Intent>()
        if (!restricted && !pm.isIgnoringBatteryOptimizations(ctx.packageName)) {
            intents.add(Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, pkg))
        }
        intents.add(Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, pkg))
        intents.add(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
        for (i in intents) {
            try {
                ctx.startActivity(i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                Log.i(TAG, "opened ${i.action}")
                return null
            } catch (e: Exception) {
                Log.w(TAG, "cannot open ${i.action}: $e")
            }
        }
        return "No battery settings page found on this device"
    }
}

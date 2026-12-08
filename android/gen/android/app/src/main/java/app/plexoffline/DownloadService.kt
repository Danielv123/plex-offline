package app.plexoffline

import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.util.Log

/** dataSync foreground service (Android 8-13, or fallback), see DownloadWork. */
class DownloadService : Service() {
    companion object {
        /** startForegroundService was called and onStartCommand hasn't gone foreground yet. */
        @Volatile var startPending = false
        /** DownloadWork wanted it stopped while the start was pending: stop once foreground. */
        @Volatile var stopRequested = false
        /** In the foreground now. */
        @Volatile var running = false
    }

    private val tag = "PlexOffline"

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val ctx = applicationContext
        val n = Notifications.buildProgress(this, DownloadWork.last)
        try {
            if (Build.VERSION.SDK_INT >= 29) {
                startForeground(Notifications.PROGRESS_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
            } else {
                startForeground(Notifications.PROGRESS_ID, n)
            }
        } catch (e: Exception) {
            // Sticky restart from the background on Android 12+ may not go foreground: let the
            // background windows continue instead.
            startPending = false
            Log.w(tag, "download service cannot go foreground: $e")
            DownloadWork.onStoppedBySystem(ctx, "service", "foreground start not allowed")
            Background.scheduleWindow(ctx, 0L, "foreground service not allowed")
            stopSelf()
            return START_NOT_STICKY
        }
        running = true
        startPending = false
        if (stopRequested) {
            stopRequested = false
            Log.i(tag, "download service no longer needed; stopping")
            stopSelf()
            return START_NOT_STICKY
        }
        DownloadWork.onWorkRunning(ctx, "service")
        DownloadWork.acquireLocks(this, wake = true)
        Thread({
            if (NativeBridge.ensureCore(ctx)) {
                NativeBridge.kick()
                Log.i(tag, "download foreground service running" + if (intent == null) " (restarted by the system)" else "")
            } else {
                Log.w(tag, "download service: the core could not start; stopping")
                DownloadWork.onStoppedBySystem(ctx, "service", "the core could not start")
                stopSelf()
            }
        }, "download-service").start()
        // Restarted by the system if the process dies while downloading; stopped when idle.
        return START_STICKY
    }

    /** Android 15+: dataSync services get 6 h per 24 h. Stop gracefully; resume when visible. */
    override fun onTimeout(startId: Int, fgsType: Int) {
        DownloadWork.onStoppedBySystem(applicationContext, "service", "foreground service time limit reached")
        stopSelf()
    }

    override fun onDestroy() {
        running = false
        // Handed over to the job: it keeps the shared Wi-Fi lock (jobs hold their own wake lock).
        if (DownloadWork.mode == "job") DownloadWork.releaseWakeLock() else DownloadWork.releaseLocks()
        super.onDestroy()
    }
}

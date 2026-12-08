package app.plexoffline

import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.util.Log

/** dataSync foreground service (Android 8-13, or fallback), see DownloadWork. */
class DownloadService : Service() {
    private val tag = "PlexOffline"

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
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
            Log.w(tag, "download service cannot go foreground: $e")
            DownloadWork.onStoppedBySystem(applicationContext, "foreground start not allowed")
            Background.scheduleWindow(applicationContext, 0L, "foreground service not allowed")
            stopSelf()
            return START_NOT_STICKY
        }
        DownloadWork.onWorkRunning(applicationContext, "service")
        if (!NativeBridge.ensureCore(this)) {
            DownloadWork.onStoppedBySystem(applicationContext, "the core could not start")
            Log.w(tag, "download service: the core could not start; stopping")
            stopSelf()
            return START_NOT_STICKY
        }
        DownloadWork.acquireLocks(this, wake = true)
        NativeBridge.kick()
        Log.i(tag, "download foreground service running" + if (intent == null) " (restarted by the system)" else "")
        // Restarted by the system if the process dies while downloading; stopped when idle.
        return START_STICKY
    }

    /** Android 15+: dataSync services get 6 h per 24 h. Stop gracefully; resume when visible. */
    override fun onTimeout(startId: Int, fgsType: Int) {
        DownloadWork.onStoppedBySystem(applicationContext, "foreground service time limit reached")
        stopSelf()
    }

    override fun onDestroy() {
        DownloadWork.releaseLocks()
        super.onDestroy()
    }
}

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
        if (Build.VERSION.SDK_INT >= 29) {
            startForeground(Notifications.PROGRESS_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            startForeground(Notifications.PROGRESS_ID, n)
        }
        if (!NativeBridge.ensureCore(this)) {
            Log.w(tag, "download service: the core could not start; stopping")
            stopSelf()
            return START_NOT_STICKY
        }
        DownloadWork.acquireLocks(this, wake = true)
        NativeBridge.kick()
        Log.i(tag, "download foreground service running")
        return START_NOT_STICKY
    }

    /** Android 15+: dataSync services get 6 h per 24 h. Stop gracefully; resume when visible. */
    override fun onTimeout(startId: Int, fgsType: Int) {
        DownloadWork.onStoppedBySystem("foreground service time limit reached")
        stopSelf()
    }

    override fun onDestroy() {
        DownloadWork.releaseLocks()
        super.onDestroy()
    }
}

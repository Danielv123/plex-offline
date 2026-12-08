package app.plexoffline

import android.app.job.JobParameters
import android.app.job.JobService
import android.os.Build
import android.util.Log
import androidx.annotation.RequiresApi

/**
 * User-initiated data transfer job (Android 14+), see DownloadWork. It runs until DownloadWork
 * ends it (downloads idle or only waiting) or the system stops it; whether there is work is
 * decided by the core's activity pushes, never from a possibly stale snapshot here.
 */
@RequiresApi(34)
class DownloadJobService : JobService() {
    companion object {
        private const val TAG = "PlexOffline"
        @Volatile private var current: Pair<DownloadJobService, JobParameters>? = null

        /** A job is running (started and not finished/stopped). */
        val running: Boolean get() = current != null

        /** End the job (DownloadWork.stop, after resetting its mode). */
        fun finish() {
            val (svc, params) = current ?: return
            current = null
            svc.jobFinished(params, false)
        }
    }

    override fun onStartJob(params: JobParameters): Boolean {
        // The notification first (required promptly), then the rest.
        setNotification(
            params,
            Notifications.PROGRESS_ID,
            Notifications.buildProgress(this, DownloadWork.last),
            JOB_END_NOTIFICATION_POLICY_REMOVE,
        )
        current = Pair(this, params)
        val ctx = applicationContext
        DownloadWork.onWorkRunning(ctx, "job")
        DownloadWork.acquireLocks(this, wake = false)
        // Restarted by the system in a fresh process (killed, rebooted): start the core
        // headless, off the main thread. Its first activity push tells DownloadWork whether
        // there is anything to do (it ends the job when not).
        Thread({
            if (NativeBridge.ensureCore(ctx)) {
                NativeBridge.kick()
                Log.i(TAG, "user-initiated download job running")
            } else {
                Log.w(TAG, "download job: the core could not start; finishing")
                DownloadWork.onStoppedBySystem(ctx, "job", "the core could not start")
                finish()
            }
        }, "download-job").start()
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        current = null
        val reason = if (Build.VERSION.SDK_INT >= 31) params.stopReason else -1
        // Our own cancel (DownloadWork.stop) is not a system stop.
        if (reason == JobParameters.STOP_REASON_CANCELLED_BY_APP) return false
        DownloadWork.onStoppedBySystem(applicationContext, "job", "job stopped (reason $reason)")
        // Reschedule unless the user stopped it (Task Manager) or nothing is left.
        return DownloadWork.last.active && !DownloadWork.last.dormant && reason != JobParameters.STOP_REASON_USER
    }
}

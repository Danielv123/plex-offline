package app.plexoffline

import android.app.job.JobParameters
import android.app.job.JobService
import android.os.Build
import android.util.Log
import androidx.annotation.RequiresApi

/** User-initiated data transfer job (Android 14+), see DownloadWork. */
@RequiresApi(34)
class DownloadJobService : JobService() {
    companion object {
        private const val TAG = "PlexOffline"
        @Volatile private var current: Pair<DownloadJobService, JobParameters>? = null

        /** Downloads are idle: end the job. */
        fun finish() {
            val (svc, params) = current ?: return
            current = null
            svc.jobFinished(params, false)
        }
    }

    override fun onStartJob(params: JobParameters): Boolean {
        DownloadWork.onWorkRunning(applicationContext, "job")
        // Restarted by the system in a fresh process (killed, rebooted): run the core headless.
        if (!NativeBridge.ensureCore(this)) {
            DownloadWork.onStoppedBySystem(applicationContext, "the core could not start")
            Log.w(TAG, "download job: the core could not start; finishing")
            return false
        }
        setNotification(
            params,
            Notifications.PROGRESS_ID,
            Notifications.buildProgress(this, DownloadWork.last),
            JOB_END_NOTIFICATION_POLICY_REMOVE,
        )
        current = Pair(this, params)
        DownloadWork.acquireLocks(this, wake = false)
        NativeBridge.kick()
        Log.i(TAG, "user-initiated download job running")
        if (!DownloadWork.last.active) finish()
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        current = null
        val reason = if (Build.VERSION.SDK_INT >= 31) params.stopReason else -1
        DownloadWork.onStoppedBySystem(applicationContext, "job stopped (reason $reason)")
        // Reschedule unless the user stopped it (Task Manager) or nothing is left.
        return DownloadWork.last.active && reason != JobParameters.STOP_REASON_USER
    }
}

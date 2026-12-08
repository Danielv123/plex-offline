package app.plexoffline

import android.app.job.JobParameters
import android.app.job.JobService
import android.os.SystemClock
import android.util.Log

/**
 * A background window (see Background): start the core headless if needed, sync (periodic job),
 * then let downloads run until they are done, the window is used up, or DownloadWork promoted
 * them to the foreground job/service. Ending holds the downloads with a checkpoint.
 */
class BackgroundJobService : JobService() {
    private val tag = "PlexOffline"
    @Volatile private var stopped = false

    override fun onStartJob(params: JobParameters): Boolean {
        val id = params.jobId
        val kind = if (id == Background.JOB_PERIODIC) "periodic sync" else "download window"
        stopped = false
        Background.jobStarted(applicationContext, id)
        Thread({ run(params, kind) }, "bg-window").start()
        return true
    }

    private fun run(params: JobParameters, kind: String) {
        val ctx = applicationContext
        val t0 = SystemClock.elapsedRealtime()
        try {
            if (!NativeBridge.ensureCore(ctx)) {
                Log.w(tag, "$kind: the core could not start")
                return
            }
            Log.i(tag, "$kind started")
            if (params.jobId == Background.JOB_PERIODIC) {
                val r = NativeBridge.syncNow(3 * 60_000L)
                Log.i(tag, "$kind: sync ${when (r) { 1 -> "ok"; 0 -> "failed"; else -> "timed out" }} " +
                    "after ${(SystemClock.elapsedRealtime() - t0) / 1000}s")
            }
            NativeBridge.kick()
            var idleSince = 0L
            while (!stopped) {
                Thread.sleep(2000)
                val now = SystemClock.elapsedRealtime()
                if (now - t0 > Background.WINDOW_MS) {
                    Log.i(tag, "$kind: window used up")
                    break
                }
                if (DownloadWork.mode != null) {
                    Log.i(tag, "$kind: downloads continue in the ${DownloadWork.mode}")
                    break
                }
                val a = DownloadWork.last
                // Nothing to do (allow a moment for the sync's enqueues to show up), or only
                // waiting for a network this job didn't get (job constraints should prevent it).
                val idle = !a.active || (a.downloading == 0 && a.blocked != null)
                if (idle) {
                    if (idleSince == 0L) idleSince = now
                    if (now - idleSince > 10_000) {
                        Log.i(tag, "$kind: nothing to download (${a.blocked ?: "queue empty"})")
                        break
                    }
                } else {
                    idleSince = 0L
                }
            }
        } catch (e: InterruptedException) {
            // stopping
        } catch (e: Throwable) {
            Log.e(tag, "$kind failed", e)
        } finally {
            Background.jobEnded(ctx, params.jobId)
            Log.i(tag, "$kind finished after ${(SystemClock.elapsedRealtime() - t0) / 1000}s" +
                if (stopped) " (stopped by the system)" else "")
            if (!stopped) jobFinished(params, false)
        }
    }

    override fun onStopJob(params: JobParameters): Boolean {
        // Constraints lost, quota, Doze... The worker holds with a checkpoint; a new window
        // is planned if work is left, so no automatic reschedule.
        stopped = true
        return false
    }
}

package app.plexoffline

import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.work.Constraints
import androidx.work.ExistingWorkPolicy
import androidx.work.ForegroundInfo
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import app.plexoffline.OfflineVideo.State
import java.util.concurrent.locks.ReentrantLock

/** One durable chain serializes extraction and merging, including after a reboot. */
class VideoWorker(ctx: Context, params: WorkerParameters) : Worker(ctx, params) {
    private val store = VideoStore.get(ctx)
    @Volatile private var runner: Thread? = null

    private fun foregroundAction(title: String, progress: Int): ForegroundInfo {
        val ctx = applicationContext
        val intent = Intent(ctx, VideoLibraryActivity::class.java)
        val pending = PendingIntent.getActivity(ctx, 12, intent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val n = NotificationCompat.Builder(ctx, Notifications.CHANNEL_PROGRESS)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle("Saving video")
            .setContentText(title)
            .setProgress(100, progress, progress == 0)
            .setOnlyAlertOnce(true)
            .setOngoing(true)
            .setContentIntent(pending)
            .build()
        return if (Build.VERSION.SDK_INT >= 29)
            ForegroundInfo(12, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        else ForegroundInfo(12, n)
    }

    override fun doWork(): Result {
        if (!serial.tryLock()) return Result.retry()
        try {
            runner = Thread.currentThread()
            while (!isStopped) {
                val video = store.next() ?: return Result.success()
                try {
                    setForegroundAsync(foregroundAction(video.title, video.progress)).get()
                } catch (_: Exception) {
                    // Android may defer foreground work until the app is visible.
                    return Result.retry()
                }
                if (isStopped) return Result.retry()
                val job = Active(video.id, Thread.currentThread())
                synchronized(gate) { active = job }
                try {
                    if (store.item(video.id)?.state != State.QUEUED) continue
                    var label = video.title
                    VideoDownload.run(applicationContext, video, { job.transfer = it }) { percent, title ->
                        if (!isStopped) runCatching {
                            if (!title.isNullOrBlank()) label = title.take(300)
                            store.update(video.id, percent, title)
                            setForegroundAsync(foregroundAction(label, percent))
                        }
                    }
                    store.transition(video.id, State.QUEUED, State.READY)
                } catch (_: InterruptedException) {
                    // Paused, removed, or stopped by WorkManager. Keep partial files.
                    if (isStopped) return Result.retry()
                } catch (_: VideoDownload.LowStorage) {
                    store.transition(video.id, State.QUEUED, State.PAUSED, "Low storage")
                } catch (e: Exception) {
                    if (isStopped) return Result.retry()
                    store.transition(video.id, State.QUEUED, State.FAILED, VideoDownload.failure(e))
                } finally {
                    synchronized(gate) {
                        active = null
                        Thread.interrupted()
                    }
                    if (store.item(video.id)?.state == State.REMOVING) cleanup(applicationContext, video.id)
                }
            }
            return Result.retry()
        } finally {
            runner = null
            serial.unlock()
        }
    }

    override fun onStopped() {
        runner?.interrupt()
        super.onStopped()
    }

    companion object {
        private const val CHAIN = "offline-video-queue"
        private val serial = ReentrantLock()
        private val gate = Any()
        private class Active(val id: String, val thread: Thread) {
            @Volatile var transfer: VideoDownload.Transfer? = null
        }
        @Volatile private var active: Active? = null

        fun running(id: String) = active?.id == id
        internal fun transfer(id: String) = active?.takeIf { it.id == id }?.transfer

        fun ensureScheduled(ctx: Context) = schedule(ctx, ExistingWorkPolicy.KEEP)

        fun plan(ctx: Context, replace: Boolean = false) = schedule(ctx,
            if (replace) ExistingWorkPolicy.REPLACE else ExistingWorkPolicy.APPEND_OR_REPLACE)

        private fun schedule(ctx: Context, policy: ExistingWorkPolicy) {
            val cfg = Background.config(ctx)
            val constraints = Constraints.Builder()
                .setRequiredNetworkType(if (cfg.wifiOnly) NetworkType.UNMETERED else NetworkType.CONNECTED)
                .setRequiresStorageNotLow(true)
                .build()
            val work = OneTimeWorkRequestBuilder<VideoWorker>().setConstraints(constraints).build()
            WorkManager.getInstance(ctx).enqueueUniqueWork(CHAIN, policy, work)
        }

        /** Called after persisting the change. The wrapper tears down its process on interruption. */
        fun interrupt(ctx: Context, id: String, remove: Boolean) {
            synchronized(gate) {
                val current = active
                if (current != null && current.id == id) {
                    current.thread.interrupt()
                    return
                }
            }
            if (remove) cleanup(ctx, id)
        }

        fun cleanup(ctx: Context, id: String) {
            val store = VideoStore.get(ctx)
            try {
                store.remove(ctx, id)
            } catch (_: Exception) {
                store.transition(id, State.REMOVING, State.FAILED, "Could not remove video")
            }
        }
    }
}

package app.plexoffline

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import java.util.Locale
import java.util.concurrent.atomic.AtomicInteger

object Notifications {
    const val CHANNEL_PROGRESS = "downloads"
    const val CHANNEL_EVENTS = "events"
    /** The ongoing download notification (job / foreground service). */
    const val PROGRESS_ID = 1
    private val nextEventId = AtomicInteger(100)

    fun createChannels(ctx: Context) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        val nm = ctx.getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_PROGRESS, "Download progress", NotificationManager.IMPORTANCE_LOW)
                .apply { description = "Shown while downloads run in the background" }
        )
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_EVENTS, "Downloads finished", NotificationManager.IMPORTANCE_DEFAULT)
                .apply { description = "Downloads finished or failed, subtitles ready" }
        )
    }

    private fun openAppIntent(ctx: Context): PendingIntent {
        val i = Intent(ctx, MainActivity::class.java)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
        return PendingIntent.getActivity(ctx, 0, i, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
    }

    fun canPost(ctx: Context): Boolean =
        (Build.VERSION.SDK_INT < 33 ||
            ContextCompat.checkSelfPermission(ctx, Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED) &&
            NotificationManagerCompat.from(ctx).areNotificationsEnabled()

    fun speed(bps: Long): String = when {
        bps >= 1_048_576 -> String.format(Locale.US, "%.1f MB/s", bps / 1_048_576.0)
        bps >= 1024 -> String.format(Locale.US, "%d KB/s", bps / 1024)
        else -> "$bps B/s"
    }

    /** "Downloading 2 of 5 · 1.2 MB/s" + item title, or "Waiting for Wi-Fi · 3 queued". */
    fun progressTitle(a: DownloadActivity): Pair<String, String?> {
        if (a.downloading == 0) {
            val why = a.blocked ?: "Waiting to download"
            return Pair(why, if (a.queued > 0) "${a.queued} queued" else null)
        }
        var title = "Downloading ${a.batchIndex} of ${a.batchTotal}"
        if (a.speedBps > 0) title += " · " + speed(a.speedBps)
        return Pair(title, a.title)
    }

    fun buildProgress(ctx: Context, a: DownloadActivity): Notification {
        val (title, text) = progressTitle(a)
        val b = NotificationCompat.Builder(ctx, CHANNEL_PROGRESS)
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setContentTitle(title)
            .setContentText(text)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .setCategory(NotificationCompat.CATEGORY_PROGRESS)
            .setContentIntent(openAppIntent(ctx))
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
        if (a.downloading > 0 && a.bytesTotal > 0) {
            val pct = ((a.bytesDone * 100) / a.bytesTotal).toInt().coerceIn(0, 100)
            b.setProgress(100, pct, false)
        } else if (a.downloading > 0) {
            b.setProgress(0, 0, true)
        }
        return b.build()
    }

    fun updateProgress(ctx: Context, a: DownloadActivity) {
        if (!canPost(ctx)) return
        try {
            NotificationManagerCompat.from(ctx).notify(PROGRESS_ID, buildProgress(ctx, a))
        } catch (e: SecurityException) {
            // Permission revoked meanwhile.
        }
    }

    fun cancelProgress(ctx: Context) {
        NotificationManagerCompat.from(ctx).cancel(PROGRESS_ID)
    }

    fun showEvent(ctx: Context, title: String, text: String, warning: Boolean): Boolean {
        if (!canPost(ctx)) return false
        val n = NotificationCompat.Builder(ctx, CHANNEL_EVENTS)
            .setSmallIcon(if (warning) android.R.drawable.stat_notify_error else android.R.drawable.stat_sys_download_done)
            .setContentTitle(title)
            .setContentText(text.lineSequence().firstOrNull() ?: "")
            .setStyle(NotificationCompat.BigTextStyle().bigText(text))
            .setAutoCancel(true)
            .setContentIntent(openAppIntent(ctx))
            .build()
        return try {
            NotificationManagerCompat.from(ctx).notify(nextEventId.getAndIncrement(), n)
            true
        } catch (e: SecurityException) {
            false
        }
    }
}

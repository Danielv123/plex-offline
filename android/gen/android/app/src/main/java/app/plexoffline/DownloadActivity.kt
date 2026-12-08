package app.plexoffline

import org.json.JSONObject

/** Mirror of Rust `app::platform::DownloadActivity`. */
data class DownloadActivity(
    val active: Boolean,
    val downloading: Int,
    val queued: Int,
    val batchIndex: Int,
    val batchTotal: Int,
    val title: String?,
    val bytesDone: Long,
    val bytesTotal: Long,
    val speedBps: Long,
    val blocked: String?,
    /** Nothing transfers until the network changes (none, or metered with Wi-Fi only). */
    val waitingNetwork: Boolean = false,
    /** Nothing transfers and every queued download waits for a retry backoff: seconds left. */
    val retryInSecs: Long? = null,
) {
    /**
     * Downloads are waiting but nothing can transfer for a while: no reason to keep a
     * foreground job/service (wake + Wi-Fi locks, Android 15 dataSync budget) running.
     */
    val dormant: Boolean
        get() = active && downloading == 0 && (waitingNetwork || (retryInSecs ?: 0L) >= 60L)

    companion object {
        val IDLE = DownloadActivity(false, 0, 0, 0, 0, null, 0, 0, 0, null)

        fun parse(json: String): DownloadActivity = try {
            val o = JSONObject(json)
            DownloadActivity(
                active = o.optBoolean("active"),
                downloading = o.optInt("downloading"),
                queued = o.optInt("queued"),
                batchIndex = o.optInt("batch_index"),
                batchTotal = o.optInt("batch_total"),
                title = if (o.isNull("title")) null else o.optString("title"),
                bytesDone = o.optLong("bytes_done"),
                bytesTotal = o.optLong("bytes_total"),
                speedBps = o.optLong("speed_bps"),
                blocked = if (o.isNull("blocked")) null else o.optString("blocked"),
                waitingNetwork = o.optBoolean("waiting_network"),
                retryInSecs = if (o.isNull("retry_in_secs") || !o.has("retry_in_secs")) null else o.optLong("retry_in_secs"),
            )
        } catch (e: Exception) {
            IDLE
        }
    }
}

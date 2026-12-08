package app.plexoffline

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/** Re-plans background sync/downloads after a reboot or an app update (no core needed). */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(ctx: Context, intent: Intent) {
        when (intent.action) {
            Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED ->
                Background.onBoot(ctx.applicationContext, intent.action!!.substringAfterLast('.'))
        }
    }
}

package app.plexoffline

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.ShortcutInfo
import android.content.pm.ShortcutManager
import android.graphics.drawable.Icon
import android.net.Uri
import android.os.Bundle

/** Public entry point. The hub and player never receive the incoming intent.
 * A link opens the choices for one video. Playback and downloads need a tap. */
class VideoEntryActivity : Activity() {
    override fun onCreate(state: Bundle?) {
        super.onCreate(state)
        val hub = Intent(this, VideoHubActivity::class.java)
        when (intent.action) {
            Intent.ACTION_MAIN -> if (intent.data == null) startActivity(hub)
            Intent.ACTION_VIEW -> intent.dataString?.let(VideoLink::parse)?.let { id ->
                startActivity(hub.putExtra("videoId", id))
            }
        }
        finish()
    }

    companion object {
        /** A long press on the launcher icon opens the hub without starting Plex. */
        fun register(ctx: Context) {
            VideoStore.io.execute {
                runCatching {
                    val manager = ctx.getSystemService(ShortcutManager::class.java) ?: return@runCatching
                    if (manager.dynamicShortcuts.any { it.id == "youtube" }) return@runCatching
                    val item = ShortcutInfo.Builder(ctx, "youtube")
                        .setShortLabel("YouTube")
                        .setLongLabel("Plex Offline · YouTube")
                        .setIcon(Icon.createWithResource(ctx, R.drawable.ic_video_shortcut))
                        .setIntent(Intent(ctx, VideoEntryActivity::class.java).setAction(Intent.ACTION_MAIN))
                        .build()
                    manager.addDynamicShortcuts(listOf(item))
                }
            }
        }

        /** Exclude this app from the external fallback to avoid reopening the same dialog. */
        fun openExternal(activity: Activity, link: String): Boolean {
            val view = Intent(Intent.ACTION_VIEW, Uri.parse(link))
            for (pkg in listOf("com.google.android.youtube", "com.google.android.youtube.tv")) {
                try {
                    activity.startActivity(Intent(view).setPackage(pkg))
                    return true
                } catch (_: ActivityNotFoundException) {
                    // Try the other form factor, then an external browser.
                }
            }
            return runCatching {
                activity.startActivity(Intent.createChooser(view, "Open with").putExtra(
                    Intent.EXTRA_EXCLUDE_COMPONENTS, arrayOf(ComponentName(activity, VideoEntryActivity::class.java))
                ))
            }.isSuccess
        }
    }
}

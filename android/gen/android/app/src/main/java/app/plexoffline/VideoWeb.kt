package app.plexoffline

import android.app.Activity
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.widget.Toast
import androidx.appcompat.content.res.AppCompatResources
import androidx.browser.customtabs.CustomTabsIntent
import androidx.browser.customtabs.CustomTabsService
import androidx.core.graphics.drawable.toBitmap
import androidx.core.net.toUri

/** YouTube owns sign-in, account selection and playback in the user's browser.
 * Opening or closing a tab tells us nothing about the user's sign-in status. */
internal object VideoWeb {
    enum class Page(val label: String, path: String) {
        SIGN_IN("Sign in on YouTube", "signin?next=%2Ffeed%2Fsubscriptions"),
        HOME("Home", ""),
        SUBSCRIPTIONS("Subscriptions", "feed/subscriptions"),
        HISTORY("History", "feed/history"),
        WATCH_LATER("Watch later", "playlist?list=WL"),
        LIKED("Liked videos", "playlist?list=LL");

        val url = "https://www.youtube.com/$path"
    }

    private const val OPEN = "Open in Plex Offline"

    fun open(activity: Activity, page: Page) {
        launch(activity, page.url)
    }

    fun watch(activity: Activity, id: String, positionMs: Long): Boolean {
        if (VideoFeeds.enabled(activity)) {
            return runCatching {
                activity.startActivity(VideoReaderActivity.watch(activity, id, positionMs))
            }.onFailure {
                Toast.makeText(activity, "YouTube reader unavailable", Toast.LENGTH_LONG).show()
            }.isSuccess
        }
        return launch(activity, VideoLink.resumeUrl(id, positionMs))
    }

    fun takeout(activity: Activity) =
        launch(activity, "https://takeout.google.com/settings/takeout/custom/youtube", useTab = false)

    private fun launch(activity: Activity, url: String, useTab: Boolean = true): Boolean {
        val result = runCatching {
            val targets = browsers(activity)
            check(targets.isNotEmpty())
            val intents = targets.map { pkg ->
                val service = Intent(CustomTabsService.ACTION_CUSTOM_TABS_CONNECTION).setPackage(pkg)
                val tab = useTab && activity.packageManager.resolveService(service, 0) != null
                browserIntent(activity, url, pkg, tab)
            }
            activity.startActivity(if (intents.size == 1) intents.first() else
                Intent.createChooser(intents.first(), "Choose a browser")
                    .putExtra(Intent.EXTRA_INITIAL_INTENTS, intents.drop(1).toTypedArray()))
        }
        VideoDiagnostics.browser = if (result.isSuccess) VideoDiagnostics.Browser.OPENED
            else VideoDiagnostics.Browser.UNAVAILABLE
        if (result.isFailure) Toast.makeText(activity, "No browser available", Toast.LENGTH_LONG).show()
        return result.isSuccess
    }

    /** Resolve a generic HTTPS page locally so neither the official YouTube app nor
     * our own watch-link handler can take over. Keep the user's default profile even
     * if its browser only supports ordinary tabs. */
    fun browsers(ctx: Context): List<String> {
        val web = Intent(Intent.ACTION_VIEW, "https://browser-check.invalid/".toUri())
            .addCategory(Intent.CATEGORY_BROWSABLE)
        val pm = ctx.packageManager
        val candidates = pm.queryIntentActivities(web, PackageManager.MATCH_DEFAULT_ONLY)
            .filter { it.activityInfo.exported && it.activityInfo.packageName != ctx.packageName }
            .map { it.activityInfo.packageName }.distinct()
        val preferred = pm.resolveActivity(web, PackageManager.MATCH_DEFAULT_ONLY)?.activityInfo?.packageName
        return if (preferred != null && preferred in candidates) listOf(preferred) else candidates
    }

    internal fun browserIntent(ctx: Context, url: String, pkg: String, tab: Boolean): Intent {
        val intent = if (tab) {
            // A Custom Tab fills in the current URL when the user taps the action.
            // Only this explicit, private activity can receive the mutable intent.
            val mutable = if (Build.VERSION.SDK_INT >= 31) PendingIntent.FLAG_MUTABLE else 0
            val select = PendingIntent.getActivity(ctx, 0,
                Intent(ctx, VideoWebSelectionActivity::class.java).setAction(Intent.ACTION_VIEW),
                PendingIntent.FLAG_UPDATE_CURRENT or mutable)
            val icon = requireNotNull(AppCompatResources.getDrawable(ctx, R.drawable.ic_video_shortcut))
                .toBitmap(ctx.videoDp(24), ctx.videoDp(24))
            CustomTabsIntent.Builder()
                .setShowTitle(true)
                .setInstantAppsEnabled(false)
                .setSendToExternalDefaultHandlerEnabled(false)
                .setShareState(CustomTabsIntent.SHARE_STATE_ON)
                .setActionButton(icon, OPEN, select, false)
                .addMenuItem(OPEN, select)
                .build().intent
        } else Intent(Intent.ACTION_VIEW)
        return intent.setPackage(pkg).addCategory(Intent.CATEGORY_BROWSABLE).setData(url.toUri())
    }

    fun selection(ctx: Context, url: String?): Intent? {
        val id = url?.let(VideoLink::parse) ?: return null
        return Intent(ctx, VideoLibraryActivity::class.java)
            .setAction(Intent.ACTION_SEND).setType("text/plain")
            .putExtra(Intent.EXTRA_TEXT, VideoLink.url(id))
    }
}

/** Discard browser extras, query parameters and non-video pages. The saved-video
 * form requires a separate tap for streaming or downloading. */
class VideoWebSelectionActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val form = VideoWeb.selection(this, intent.dataString)
        if (form != null) startActivity(form)
        else Toast.makeText(this, "Open a YouTube video first", Toast.LENGTH_SHORT).show()
        finish()
    }
}

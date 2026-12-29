package app.plexoffline

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.graphics.Color
import android.os.Bundle
import android.view.Gravity
import android.view.WindowManager
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.TextView
import android.widget.Toast
import androidx.activity.SystemBarStyle
import androidx.activity.addCallback
import androidx.activity.enableEdgeToEdge
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.core.view.isVisible
import com.google.android.material.button.MaterialButton
import org.json.JSONObject
import org.mozilla.geckoview.AllowOrDeny
import org.mozilla.geckoview.GeckoResult
import org.mozilla.geckoview.GeckoRuntime
import org.mozilla.geckoview.GeckoRuntimeSettings
import org.mozilla.geckoview.GeckoSession
import org.mozilla.geckoview.GeckoSessionSettings
import org.mozilla.geckoview.GeckoView
import org.mozilla.geckoview.StorageController
import org.mozilla.geckoview.WebExtension
import org.mozilla.geckoview.WebRequestError

/** Dedicated, visible browser. Normal website navigation owns login and playback.
 * The only add-on can describe the requested feed's displayed video tiles. */
class VideoReaderActivity : AppCompatActivity(), WebExtension.MessageDelegate,
    GeckoSession.NavigationDelegate, GeckoSession.ProgressDelegate, GeckoSession.ContentDelegate {
    private lateinit var root: LinearLayout
    private lateinit var toolbar: LinearLayout
    private lateinit var address: TextView
    private lateinit var progress: ProgressBar
    private lateinit var browser: GeckoView
    private lateinit var action: MaterialButton
    private lateinit var visit: MaterialButton
    private lateinit var actions: LinearLayout
    private var session: GeckoSession? = null
    private var extension: WebExtension? = null
    private var requested: VideoFeed? = null
    private var committed: VideoFeed? = null
    private var origin: String? = null
    private var secureHost: String? = null
    private var revision = -1L
    private var canBack = false
    private var fullscreen = false
    private var snapshot: String? = null
    private var ready = false
    private var signIn = false
    private val setup get() = intent.getBooleanExtra(SETUP, false)
    private val autoShow = Runnable { done() }
    private val checkPage = Runnable {
        if (accepting() && snapshot == null) {
            if (ready) emptyPage() else {
                action.text = "Retry reader"
                action.isEnabled = true
                VideoDiagnostics.feed(requested!!, VideoDiagnostics.Reader.PAGE_ERROR)
            }
        }
    }

    private fun button(label: String, click: () -> Unit) = MaterialButton(this).apply {
        text = label
        isAllCaps = false
        cornerRadius = videoDp(14)
        minWidth = 0
        minimumWidth = 0
        minHeight = videoDp(48)
        setPaddingRelative(videoDp(10), videoDp(4), videoDp(10), videoDp(4))
        setTextColor(Color.WHITE)
        setBackgroundColor(videoPanel)
        setOnClickListener { click() }
    }

    override fun onCreate(state: Bundle?) {
        val bars = SystemBarStyle.dark(Color.TRANSPARENT)
        enableEdgeToEdge(statusBarStyle = bars, navigationBarStyle = bars)
        super.onCreate(state)
        requested = VideoFeed.named(intent.getStringExtra(FEED))
        revision = intent.getLongExtra(REVISION, -1L)
        val item = intent.getStringExtra(VIDEO)?.takeIf(VideoLink::validId)
        val url = when {
            stale() -> null
            requested != null && item == null -> if (setup) requested!!.signInUrl else requested!!.url
            requested == null && item != null && VideoFeeds.enabled(this) ->
                VideoLink.resumeUrl(item, intent.getLongExtra(POSITION, 0).coerceIn(0, 604_800_000L))
            else -> null
        }
        if (url == null) { finish(); return }
        if (requested != null) {
            VideoDiagnostics.feed(requested!!, VideoDiagnostics.Reader.LOADING)
            window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        }
        root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
            val safe = insets.getInsets(WindowInsetsCompat.Type.systemBars() or
                WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime())
            v.setPadding(safe.left, safe.top, safe.right, safe.bottom)
            insets
        }
        setContentView(root)
        onBackPressedDispatcher.addCallback(this) {
            when {
                fullscreen -> session?.exitFullScreen()
                canBack -> session?.goBack()
                else -> finish()
            }
        }
        toolbar = LinearLayout(this).apply {
            gravity = Gravity.CENTER_VERTICAL
            addView(button("×") { finish() }.apply {
                contentDescription = "Close"
                textSize = 24f
                minimumWidth = videoDp(48)
            })
            address = TextView(context).apply {
                setTextColor(Color.WHITE)
                textSize = 15f
                text = "Opening YouTube…"
                gravity = Gravity.CENTER
            }
            addView(address, LinearLayout.LayoutParams(0, -2, 1f))
            addView(button("Reload") { session?.reload() })
        }
        root.addView(toolbar, -1, -2)
        progress = ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal).apply {
            isIndeterminate = true
            progressTintList = android.content.res.ColorStateList.valueOf(videoAmber)
        }
        root.addView(progress, -1, videoDp(4))
        val engine = runCatching { runtime(this) }.getOrNull()
        if (engine == null) { unavailable(); return }
        browser = GeckoView(this).apply { isSaveEnabled = false }
        root.addView(browser, LinearLayout.LayoutParams(-1, 0, 1f))
        actions = LinearLayout(this).apply {
            gravity = Gravity.CENTER
            visit = button(requested?.label.orEmpty()) { requested?.let { session?.loadUri(it.url) } }
            addView(visit, LinearLayout.LayoutParams(0, -2, 1f))
            action = button("") { done() }.apply {
                setTextColor(Color.BLACK)
                setBackgroundColor(videoAmber)
                isEnabled = false
            }
            addView(action, LinearLayout.LayoutParams(0, -2, 1f).apply { marginStart = videoDp(6) })
            isVisible = false
        }
        root.addView(actions, -1, -2)
        reset()
        if (requested == null) {
            open(engine, url, null)
        } else {
            engine.webExtensionController.ensureBuiltIn("resource://android/assets/youtube-reader/", ADDON)
                .accept({ addon ->
                    if (addon == null) unavailable() else open(engine, url, addon)
                }, { unavailable() })
        }
    }

    private fun open(engine: GeckoRuntime, url: String, addon: WebExtension?) {
        if (isFinishing || isDestroyed || stale()) return
        runCatching {
            val tab = GeckoSession(GeckoSessionSettings.Builder().suspendMediaWhenInactive(true).build())
            session = tab
            tab.navigationDelegate = this
            tab.progressDelegate = this
            tab.contentDelegate = this
            if (addon != null) {
                extension = addon
                tab.webExtensionController.setMessageDelegate(addon, this, APP)
            }
            tab.open(engine)
            browser.setSession(tab)
            tab.loadUri(url)
        }.onFailure { unavailable() }
    }

    private fun unavailable() {
        if (isFinishing || isDestroyed) return
        requested?.let { VideoDiagnostics.feed(it, VideoDiagnostics.Reader.ENGINE_ERROR) }
        Toast.makeText(this, "YouTube reader unavailable", Toast.LENGTH_LONG).show()
        finish()
    }

    private fun stale() = revision != VideoFeeds.generation(this)

    private fun reset() {
        action.removeCallbacks(autoShow)
        action.removeCallbacks(checkPage)
        snapshot = null
        ready = false
        signIn = false
        action.isEnabled = false
        action.text = "Waiting for videos"
        visit.isEnabled = false
    }

    private fun emptyPage() {
        val page = requested ?: return
        action.removeCallbacks(autoShow)
        snapshot = null
        signIn = true
        action.text = "Sign in"
        action.isEnabled = true
        visit.isEnabled = true
        VideoDiagnostics.feed(page, VideoDiagnostics.Reader.NO_CARDS)
    }

    private fun updateAddress() {
        val host = origin
        address.text = when {
            host == null -> "Loading…"
            host == secureHost -> "https://$host"
            else -> host
        }
        actions.isVisible = requested != null && host == secureHost && (host == "m.youtube.com" || host == "www.youtube.com")
        visit.isEnabled = actions.isVisible
        if (actions.isVisible && committed != requested) {
            // Google occasionally returns to a different YouTube page. A
            // fresh load installs the reader even after a same-tab navigation.
            visit.isVisible = false
            action.text = "Open " + requested!!.label
            action.isEnabled = true
        } else visit.isVisible = true
        if (requested != null && host == secureHost && host == "accounts.google.com") {
            VideoDiagnostics.feed(requested!!, VideoDiagnostics.Reader.SIGN_IN)
        }
    }

    override fun onLoadRequest(session: GeckoSession, request: GeckoSession.NavigationDelegate.LoadRequest):
        GeckoResult<AllowOrDeny> {
        if (VideoFeed.host(request.uri) == null) return GeckoResult.deny()
        return GeckoResult.allow()
    }

    override fun onPageStart(session: GeckoSession, url: String) {
        reset()
        committed = null
        origin = null
        secureHost = null
        updateAddress()
        progress.isVisible = true
        progress.isIndeterminate = true
    }

    override fun onLocationChange(session: GeckoSession, url: String?,
                                  perms: List<GeckoSession.PermissionDelegate.ContentPermission>,
                                  hasUserGesture: Boolean) {
        val next = VideoFeed.page(url)
        if (next != committed) reset()
        origin = VideoFeed.host(url)
        committed = next
        updateAddress()
    }

    override fun onSecurityChange(session: GeckoSession, securityInfo: GeckoSession.ProgressDelegate.SecurityInformation) {
        secureHost = securityInfo.host.takeIf { securityInfo.isSecure && !securityInfo.isException }
        if (secureHost == null) reset()
        updateAddress()
    }

    override fun onCanGoBack(session: GeckoSession, canGoBack: Boolean) { canBack = canGoBack }

    override fun onProgressChange(session: GeckoSession, value: Int) {
        progress.isIndeterminate = false
        progress.progress = value
    }

    override fun onPageStop(session: GeckoSession, success: Boolean) {
        progress.isVisible = false
        if (requested != null && requested == committed) {
            action.removeCallbacks(checkPage)
            action.postDelayed(checkPage, 7000)
        }
    }

    override fun onLoadError(session: GeckoSession, uri: String?, error: WebRequestError): GeckoResult<String>? {
        reset()
        committed = null
        secureHost = null
        origin = null
        address.text = "Page unavailable"
        progress.isVisible = false
        if (requested != null) {
            actions.isVisible = true
            visit.isVisible = true
            visit.isEnabled = true
            action.text = "Try again"
            action.isEnabled = true
            signIn = setup
            VideoDiagnostics.feed(requested!!, VideoDiagnostics.Reader.PAGE_ERROR)
        }
        return null
    }

    override fun onCrash(session: GeckoSession) = unavailable()
    override fun onKill(session: GeckoSession) = unavailable()

    override fun onFullScreen(session: GeckoSession, fullScreen: Boolean) {
        if (requested != null) return
        fullscreen = fullScreen
        toolbar.isVisible = !fullScreen
        WindowInsetsControllerCompat(window, root).run {
            if (fullScreen) hide(WindowInsetsCompat.Type.systemBars()) else show(WindowInsetsCompat.Type.systemBars())
        }
    }

    private fun accepting() = requested != null && committed == requested && origin != null &&
        origin == secureHost && !stale() && !isFinishing && !isDestroyed && browser.isShown &&
        lifecycle.currentState.isAtLeast(androidx.lifecycle.Lifecycle.State.RESUMED)

    override fun onMessage(nativeApp: String, message: Any, sender: WebExtension.MessageSender): GeckoResult<Any> {
        val valid = nativeApp == APP && sender.session === session && sender.isTopLevel &&
            sender.environmentType == WebExtension.MessageSender.ENV_TYPE_CONTENT_SCRIPT &&
            sender.webExtension.id == ADDON && VideoFeed.page(sender.url) == requested &&
            VideoFeed.host(sender.url) == origin && accepting()
        if (!valid || message !is JSONObject || message.optString("page") != requested?.view)
            return GeckoResult.fromValue(false)
        if (message.length() != 2) return GeckoResult.fromValue(false)
        if (message.opt("ready") == true) {
            ready = true
            return GeckoResult.fromValue(true)
        }
        val rows = message.optJSONArray("videos")
        if (!ready || rows == null) return GeckoResult.fromValue(false)
        if (rows.length() == 0) {
            emptyPage()
            return GeckoResult.fromValue(true)
        }
        val checked = VideoFeeds.checked(rows)
        if (checked == null) {
            reset()
            action.text = "Retry reader"
            action.isEnabled = true
            VideoDiagnostics.feed(requested!!, VideoDiagnostics.Reader.PAGE_ERROR)
            return GeckoResult.fromValue(false)
        }
        action.removeCallbacks(checkPage)
        snapshot = checked
        signIn = false
        action.text = if (setup) "Use live feeds" else "Show " + rows.length() + " videos"
        action.isEnabled = true
        if (intent.getBooleanExtra(AUTO, false)) {
            action.removeCallbacks(autoShow)
            action.postDelayed(autoShow, 400)
        }
        return GeckoResult.fromValue(true)
    }

    private fun done() {
        val target = requested ?: return
        val data = snapshot
        if (data == null) {
            session?.loadUri(if (signIn) target.signInUrl else target.url)
            return
        }
        if (!accepting()) return
        // No browser intent, extras or page URL goes back to the hub.
        setResult(Activity.RESULT_OK, Intent().putExtra(FEED, target.view).putExtra(ROWS, data)
            .putExtra(REVISION, revision).putExtra(SETUP, setup))
        finish()
    }

    override fun onResume() {
        super.onResume()
        if (stale()) { finish(); return }
        session?.setActive(true)
    }

    override fun onPause() {
        if (::action.isInitialized) action.removeCallbacks(autoShow)
        session?.setActive(false)
        super.onPause()
    }

    override fun onDestroy() {
        if (::action.isInitialized) {
            action.removeCallbacks(autoShow)
            action.removeCallbacks(checkPage)
        }
        session?.let { tab ->
            extension?.let { tab.webExtensionController.setMessageDelegate(it, null, APP) }
            if (::browser.isInitialized) browser.releaseSession()
            tab.close()
        }
        session = null
        super.onDestroy()
    }

    companion object {
        private const val APP = "plex_video_reader"
        private const val ADDON = "reader@plexoffline.app"
        internal const val FEED = "feed"
        internal const val ROWS = "rows"
        internal const val REVISION = "revision"
        internal const val SETUP = "setup"
        private const val AUTO = "auto"
        private const val VIDEO = "video"
        private const val POSITION = "position"
        private var engine: GeckoRuntime? = null

        internal fun runtime(ctx: Context): GeckoRuntime = engine ?: GeckoRuntime.create(
            ctx.applicationContext, GeckoRuntimeSettings.Builder().debugLogging(false)
                .consoleOutput(false).remoteDebuggingEnabled(false).loginAutofillEnabled(false)
                .extensionsWebAPIEnabled(false).aboutConfigEnabled(false).build()
        ).also { engine = it }

        internal fun clear(ctx: Context, result: (Boolean) -> Unit) {
            runCatching {
                runtime(ctx).storageController.clearData(StorageController.ClearFlags.ALL)
                    .accept({ result(true) }, { result(false) })
            }.onFailure { result(false) }
        }

        internal fun feed(ctx: Context, page: VideoFeed, setup: Boolean, auto: Boolean): Intent =
            Intent(ctx, VideoReaderActivity::class.java).putExtra(FEED, page.view)
                .putExtra(SETUP, setup).putExtra(AUTO, auto && !setup).putExtra(REVISION, VideoFeeds.generation(ctx))

        internal fun watch(ctx: Context, id: String, position: Long): Intent {
            require(VideoLink.validId(id))
            return Intent(ctx, VideoReaderActivity::class.java).putExtra(VIDEO, id)
                .putExtra(POSITION, position).putExtra(REVISION, VideoFeeds.generation(ctx))
        }
    }
}

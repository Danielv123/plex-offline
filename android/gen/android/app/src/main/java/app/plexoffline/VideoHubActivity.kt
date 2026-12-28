package app.plexoffline

import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.net.Uri
import android.os.Bundle
import android.os.SystemClock
import android.text.InputType
import android.text.format.DateUtils
import android.view.Gravity
import android.view.View
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.activity.SystemBarStyle
import androidx.activity.addCallback
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.IntentSenderRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.isVisible
import androidx.recyclerview.widget.GridLayoutManager
import androidx.recyclerview.widget.RecyclerView
import com.google.android.gms.auth.api.identity.AuthorizationResult
import com.google.android.gms.auth.api.identity.Identity
import com.google.android.material.button.MaterialButton
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.util.concurrent.Executor
import java.util.concurrent.Future

/** Native YouTube inbox. The only web content is the explicitly opened official player. */
class VideoHubActivity : AppCompatActivity() {
    private enum class Tab(val label: String) {
        SUBSCRIPTIONS("Subscriptions"), RECOMMENDED("Picks"), CONTINUE("Continue"), HISTORY("History")
    }

    private lateinit var input: EditText
    private lateinit var list: RecyclerView
    private lateinit var empty: ScrollView
    private lateinit var emptyTitle: TextView
    private lateinit var connect: MaterialButton
    private lateinit var importButton: MaterialButton
    private lateinit var findButton: MaterialButton
    private lateinit var unfollowButton: MaterialButton
    private lateinit var progress: ProgressBar
    private lateinit var filter: MaterialButton
    private lateinit var refresh: MaterialButton
    private val tabs = linkedMapOf<Tab, MaterialButton>()
    private val cards = VideoCards({ play(it) }, { options(it) })
    private var tab = Tab.SUBSCRIPTIONS
    private var channel: String? = null
    private var search: JSONArray? = null
    private var state = JSONObject()
    private var generation = 0
    private var online = false
    private var loading = false
    private var refreshQueued = false
    private var forceQueued = false
    private var restoringPosition = -1
    private var refreshed = false
    private var lastForegroundRefresh = 0L
    private var scrollToTop = false
    private var askDevices = false
    private var askWrite = false
    private var enablePlaylist = false
    private var waitingForGrant = false
    private var authorizing = false
    private var searchTask: Future<*>? = null
    private val searchTimeout = Runnable {
        if (cancelSearch()) {
            message("Search timed out. Try again or paste a video link.")
            load()
        }
    }
    private val takeout = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri?.scheme != "content") return@registerForActivityResult
        val ctx = applicationContext
        run(VideoAccount.network, {
            val bytes = ByteArrayOutputStream()
            checkNotNull(ctx.contentResolver.openInputStream(uri)).use { input ->
                val buffer = ByteArray(16 * 1024)
                while (true) {
                    val n = input.read(buffer)
                    if (n <= 0) break
                    if (bytes.size() + n > 2 * 1024 * 1024) throw VideoAccount.Problem("Choose a subscriptions CSV under 2 MiB")
                    bytes.write(buffer, 0, n)
                }
            }
            VideoAccount.call(ctx, "import") { put("csv", bytes.toString("UTF-8")) }.getInt("added")
        }) { result ->
            result.onSuccess { count ->
                message("Added $count channels")
                show(Tab.SUBSCRIPTIONS)
                refresh(false)
            }.onFailure { message(error(it, "Could not import subscriptions")) }
        }
    }
    private val activityImport = registerForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri?.scheme != "content") return@registerForActivityResult
        val ctx = applicationContext
        run(VideoAccount.network, {
            check(NativeBridge.ensureCore(ctx))
            checkNotNull(ctx.contentResolver.openFileDescriptor(uri, "r")).use { document ->
                if (document.statSize > 128L * 1024 * 1024)
                    throw VideoAccount.Problem("Choose a history file under 128 MiB")
                NativeBridge.nativeVideoHistory(document.fd).also { check(it >= 0) }
            }
        }) { result ->
            result.onSuccess {
                message(if (it > 0) "Imported $it YouTube views" else "History already up to date")
                show(Tab.HISTORY)
            }.onFailure { message(error(it, "Choose watch-history.json from Google Takeout")) }
        }
    }
    private val authorization = registerForActivityResult(ActivityResultContracts.StartIntentSenderForResult()) { result ->
        waitingForGrant = false
        if (result.resultCode == RESULT_OK && result.data != null) {
            runCatching { Identity.getAuthorizationClient(this).getAuthorizationResultFromIntent(result.data) }
                .onSuccess { accept(it) }.onFailure { message("Google sign-in failed") }
        }
    }

    private fun dp(n: Int) = videoDp(n)
    private fun row() = LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
    }

    private fun button(label: String, action: () -> Unit) = MaterialButton(this).apply {
        text = label
        textSize = 14f
        isAllCaps = false
        cornerRadius = dp(14)
        minimumWidth = 0
        minWidth = 0
        minHeight = dp(48)
        setPaddingRelative(dp(12), dp(5), dp(12), dp(5))
        setTextColor(Color.WHITE)
        setBackgroundColor(videoPanel)
        setOnClickListener { action() }
    }

    private fun LinearLayout.place(view: View, weight: Float = 0f, margin: Int = 0) {
        addView(view, LinearLayout.LayoutParams(if (weight > 0) 0 else -2, -2, weight).apply {
            marginStart = dp(margin)
        })
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        val system = SystemBarStyle.dark(Color.TRANSPARENT)
        enableEdgeToEdge(statusBarStyle = system, navigationBarStyle = system)
        super.onCreate(savedInstanceState)
        tab = Tab.entries.getOrNull(savedInstanceState?.getInt("tab") ?: 0) ?: Tab.SUBSCRIPTIONS
        channel = savedInstanceState?.getString("channel")
        search = savedInstanceState?.getString("hits")?.let { runCatching { JSONArray(it) }.getOrNull() }
        restoringPosition = savedInstanceState?.getInt("position", -1) ?: -1
        askDevices = savedInstanceState?.getBoolean("drive") ?: false
        askWrite = savedInstanceState?.getBoolean("write") ?: false
        enablePlaylist = savedInstanceState?.getBoolean("enablePlaylist") ?: false
        waitingForGrant = savedInstanceState?.getBoolean("grant") ?: false
        val root = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or
                WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime())
            v.setPadding(bars.left + dp(10), bars.top + dp(8), bars.right + dp(10), bars.bottom)
            insets
        }
        setContentView(root)
        root.addView(row().apply {
            place(button("‹") { back() }.apply { contentDescription = "Back"; textSize = 26f })
            place(TextView(this@VideoHubActivity).apply {
                text = "YouTube"; typeface = Typeface.DEFAULT_BOLD; textSize = 24f; setTextColor(Color.WHITE)
            }, 1f, 10)
            place(button("Saved") { library() })
            place(button("Account") { account() }, margin = 6)
        }, -1, -2)
        input = EditText(this).apply {
            isSingleLine = true
            textSize = 16f
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            imeOptions = EditorInfo.IME_ACTION_SEARCH
            hint = "Search or paste a video link"
            setHintTextColor(videoMuted)
            setTextColor(Color.WHITE)
            setText(savedInstanceState?.getString("query").orEmpty())
            background = videoShape(videoPanel, 14)
            setPadding(dp(15), dp(12), dp(10), dp(12))
            setOnEditorActionListener { _, action, _ ->
                if (action == EditorInfo.IME_ACTION_SEARCH) { submit(); true } else false
            }
        }
        root.addView(row().apply {
            setPadding(0, dp(6), 0, dp(6))
            place(input, 1f)
            place(button("Search") { submit() }.apply {
                setTextColor(Color.BLACK); setBackgroundColor(videoAmber)
            }, margin = 7)
        }, -1, -2)
        root.addView(HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false
            isFillViewport = true
            addView(row().apply {
                gravity = Gravity.CENTER_VERTICAL
                for (t in Tab.entries) {
                    val b = button(t.label) { show(t) }.apply {
                        setPaddingRelative(dp(9), dp(5), dp(9), dp(5))
                        textSize = 13f
                        isSingleLine = true
                        if (t == Tab.RECOMMENDED) contentDescription = "Recommended on this device"
                    }
                    tabs[t] = b
                    addView(b, LinearLayout.LayoutParams(-2, -2, 1f).apply {
                        marginStart = if (childCount == 0) 0 else dp(5)
                    })
                }
            })
        }, -1, -2)
        filter = button("Channels") { if (channel != null || search != null) show(tab) else channels() }
        refresh = button("Refresh") { if (search != null) submit() else refresh(true) }
        root.addView(row().apply {
            place(filter, 1f)
            place(refresh, margin = 8)
        }, -1, -2)
        progress = ProgressBar(this, null, android.R.attr.progressBarStyleHorizontal).apply {
            isIndeterminate = true
            indeterminateTintList = android.content.res.ColorStateList.valueOf(videoAmber)
        }
        root.addView(progress, -1, dp(5))
        list = RecyclerView(this).apply {
            layoutManager = GridLayoutManager(context, (resources.configuration.screenWidthDp / 330).coerceIn(1, 5))
            adapter = cards
            itemAnimator = null
            clipToPadding = false
        }
        root.addView(list, LinearLayout.LayoutParams(-1, 0, 1f))
        emptyTitle = TextView(this).apply {
            typeface = Typeface.DEFAULT_BOLD; textSize = 21f; gravity = Gravity.CENTER
            setTextColor(Color.WHITE); setPadding(dp(8), 0, dp(8), dp(16))
        }
        connect = button("Connect YouTube") { authorize(false) }
        importButton = button("Import subscriptions") { importChannels() }
        findButton = button("Find a channel") {
            input.requestFocus()
            WindowCompat.getInsetsController(window, input).show(WindowInsetsCompat.Type.ime())
        }
        unfollowButton = button("Unfollow on this device") {
            val id = channel ?: return@button
            val ctx = applicationContext
            channel = null
            change {
                VideoAccount.call(ctx, "follow") { put("id", id); put("name", ""); put("on", false) }
            }
        }
        empty = ScrollView(this).apply {
            isFillViewport = true
            addView(LinearLayout(this@VideoHubActivity).apply {
                orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER
                addView(emptyTitle)
                addView(connect)
                addView(importButton)
                addView(findButton)
                addView(unfollowButton)
            })
            isVisible = false
        }
        root.addView(empty, LinearLayout.LayoutParams(-1, 0, 1f))
        onBackPressedDispatcher.addCallback(this) { back() }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putString("query", input.text.toString())
        outState.putString("hits", search?.toString()?.takeIf { it.length <= 64 * 1024 })
        outState.putInt("position", (list.layoutManager as GridLayoutManager).findFirstVisibleItemPosition())
        outState.putInt("tab", tab.ordinal)
        outState.putString("channel", channel)
        outState.putBoolean("drive", askDevices)
        outState.putBoolean("write", askWrite)
        outState.putBoolean("enablePlaylist", enablePlaylist)
        outState.putBoolean("grant", waitingForGrant)
        super.onSaveInstanceState(outState)
    }

    override fun onStart() {
        super.onStart()
        load()
        if ((!refreshed || SystemClock.elapsedRealtime() - lastForegroundRefresh > 90_000) && !waitingForGrant) {
            refreshed = true
            refresh(false)
        }
    }

    private fun back() {
        if (cancelSearch()) load() else if (channel != null || search != null) show(tab) else finish()
    }

    private fun cancelSearch(): Boolean {
        val task = searchTask ?: return false
        generation++
        searchTask = null
        list.removeCallbacks(searchTimeout)
        task.cancel(true)
        loading = false
        return true
    }

    override fun onStop() {
        cancelSearch()
        super.onStop()
    }

    private fun show(t: Tab) {
        generation++
        restoringPosition = -1
        channel = null
        search = null
        tab = t
        input.text.clear()
        scrollToTop = true
        load()
    }

    private fun message(text: String) {
        if (!isFinishing && !isDestroyed) Toast.makeText(this, text, Toast.LENGTH_LONG).show()
    }

    private fun <T> run(executor: Executor, action: () -> T, done: (Result<T>) -> Unit) {
        executor.execute {
            val result = runCatching(action)
            runOnUiThread { if (!isDestroyed && !isFinishing) done(result) }
        }
    }

    private fun error(e: Throwable, fallback: String) = (e as? VideoAccount.Problem)?.reason ?: fallback

    private fun busy() {
        progress.visibility = if (online || loading) View.VISIBLE else View.INVISIBLE
        refresh.isEnabled = !online && !loading
    }

    private fun load() {
        cancelSearch()
        val ticket = ++generation
        val active = tab
        val id = channel
        val hits = search
        loading = true
        busy()
        for ((t, b) in tabs) {
            val selected = t == active && id == null && hits == null
            b.setTextColor(if (selected) Color.BLACK else Color.WHITE)
            b.setBackgroundColor(if (selected) videoAmber else videoPanel)
        }
        val ctx = applicationContext
        run(VideoStore.io, {
            val current = VideoAccount.call(ctx, "state")
            val data = when {
                hits != null -> VideoAccount.call(ctx, "search") { put("videos", hits) }
                id != null -> VideoAccount.call(ctx, "channel") { put("id", id) }
                else -> VideoAccount.call(ctx, "page") { put("view", active.name.lowercase()) }
            }
            val result = data.getJSONArray("videos")
            val saved = VideoStore.get(ctx).all().filter { it.state == OfflineVideo.State.READY }.mapTo(hashSetOf()) { it.id }
            val rows = List(result.length()) { i ->
                val item = result.getJSONObject(i)
                HubVideo.parse(item, item.getString("id") in saved)
            }
            current to rows
        }) { result ->
            if (ticket != generation) return@run
            loading = false
            busy()
            val (current, rows) = result.getOrElse {
                message(error(it, "Video library unavailable"))
                return@run
            }
            state = current
            val names = following()
            filter.text = when {
                id != null -> "‹  " + (names.find { it.optString("id") == id }?.optString("name") ?: "Channels")
                hits != null -> "‹  Search results"
                else -> "Channels  ·  " + names.size
            }
            filter.maxLines = 1
            filter.ellipsize = android.text.TextUtils.TruncateAt.END
            cards.submitList(rows) {
                if (scrollToTop) {
                    list.scrollToPosition(0)
                    scrollToTop = false
                } else if (restoringPosition in rows.indices) {
                    (list.layoutManager as GridLayoutManager).scrollToPositionWithOffset(restoringPosition, 0)
                    restoringPosition = -1
                }
            }
            list.isVisible = rows.isNotEmpty()
            empty.isVisible = rows.isEmpty()
            val discover = id == null && hits == null && (active == Tab.SUBSCRIPTIONS || active == Tab.RECOMMENDED)
            connect.isVisible = discover && current.optString("account").isEmpty()
            importButton.isVisible = discover
            findButton.isVisible = discover || hits != null
            unfollowButton.isVisible = id != null && names.any { it.optString("id") == id && it.optBoolean("local") }
            emptyTitle.text = when {
                hits != null -> "No videos found"
                id != null -> if (online) "Checking channel…" else "No recent uploads"
                active == Tab.CONTINUE -> "No videos in progress"
                active == Tab.HISTORY -> "No watch history"
                active == Tab.RECOMMENDED && names.isEmpty() -> "Follow a channel for recommendations"
                active == Tab.RECOMMENDED -> if (online) "Checking recommendations…" else "No new recommendations"
                online && (names.isNotEmpty() || current.optString("account").isNotEmpty()) -> "Checking subscriptions…"
                names.isEmpty() -> "No subscriptions yet"
                else -> "No recent uploads"
            }
        }
    }

    private fun following(): List<JSONObject> {
        val channels = state.optJSONArray("channels") ?: return emptyList()
        return List(channels.length()) { channels.getJSONObject(it) }
    }

    private fun channels() {
        val all = following()
        if (all.isEmpty()) {
            importChannels()
            return
        }
        AlertDialog.Builder(this).setTitle("Channels")
            .setItems(all.map { it.getString("name") + if (it.getBoolean("local")) "  ·  Local" else "" }.toTypedArray()) { _, i ->
                channel = all[i].getString("id")
                search = null
                scrollToTop = true
                load()
            }.show()
    }

    private fun importChannels() {
        AlertDialog.Builder(this).setTitle("Import subscriptions?")
            .setMessage("Choose subscriptions.csv from Google Takeout. New channels will be followed on this device.")
            .setNegativeButton("Cancel", null).setPositiveButton("Choose file") { _, _ ->
                runCatching {
                    takeout.launch(arrayOf("text/*", "application/csv", "application/octet-stream", "application/vnd.ms-excel"))
                }.onFailure { message("File picker unavailable") }
            }.show()
    }

    private fun submit() {
        if (cancelSearch()) busy()
        val query = input.text.toString().trim()
        if (query.isEmpty()) { show(tab); return }
        WindowCompat.getInsetsController(window, input).hide(WindowInsetsCompat.Type.ime())
        val direct = VideoLink.parse(query) ?: query.takeIf(VideoLink::validId)
        if (direct != null) {
            val ctx = applicationContext
            run(VideoStore.io, {
                val local = VideoStore.get(ctx).item(direct)
                val h = VideoAccount.call(ctx, "position") { put("id", direct) }.optJSONObject("history")
                val title = local?.title ?: h?.optJSONObject("clip")?.optString("title") ?: direct
                HubVideo(direct, title, "", "", 0, true, VideoAccount.resume(h, local?.position ?: 0),
                    h?.optLong("duration") ?: 0, h?.optBoolean("watched") == true, "",
                    local?.state == OfflineVideo.State.READY)
            }) { it.onSuccess(::options).onFailure { message("Video library unavailable") } }
            return
        }
        if (query.contains("://")) {
            input.error = "Enter one YouTube video"
            return
        }
        val ticket = ++generation
        loading = true
        busy()
        val ctx = applicationContext
        searchTask = VideoAccount.network.submit {
            val result = runCatching { PublicVideo.search(ctx, query) }
            runOnUiThread {
                if (ticket != generation || isFinishing || isDestroyed) return@runOnUiThread
                list.removeCallbacks(searchTimeout)
                searchTask = null
                loading = false
                busy()
                search = result.getOrElse {
                    message("Public search unavailable. Try again or paste a video link.")
                    return@runOnUiThread
                }
                channel = null
                scrollToTop = true
                load()
            }
        }
        list.postDelayed(searchTimeout, 75_000)
    }

    private fun importHistory() {
        AlertDialog.Builder(this).setTitle("Import YouTube views?")
            .setMessage("Choose watch-history.json from Google Takeout. The latest 500 views stay on this device for history and recommendations. Existing resume times stay unchanged.")
            .setNegativeButton("Cancel", null).setPositiveButton("Choose file") { _, _ ->
                runCatching {
                    activityImport.launch(arrayOf("application/json", "application/octet-stream", "text/*"))
                }.onFailure { message("File picker unavailable") }
            }.show()
    }

    private fun refresh(force: Boolean, more: Boolean = false) {
        if (online) {
            if (!more) refreshQueued = true
            forceQueued = forceQueued || force
            return
        }
        if (!more) lastForegroundRefresh = SystemClock.elapsedRealtime()
        online = true
        busy()
        val ctx = applicationContext
        run(VideoAccount.network, {
            val current = VideoAccount.call(ctx, "status")
            val connected = !more && current.optString("account").isNotEmpty()
            val sync = connected && VideoAccount.enabled(current)
            val token = if (connected) runCatching { VideoAccount.silent(ctx, current) }.getOrNull() else null
            var synced = true
            if (sync) {
                VideoSyncWorker.enable(ctx, true)
                synced = token != null && VideoAccount.sync(ctx, current, token)
                if (!synced) VideoSyncWorker.schedule(ctx)
            }
            val report = VideoAccount.call(ctx, "refresh", token) { put("force", force) }
            val failed = report.optInt("failed")
            val remaining = report.optInt("remaining")
            val detail = when {
                connected && token == null -> "Reconnect Google to update subscriptions"
                report.optBoolean("account_error") -> "Could not update subscriptions"
                !synced -> "Watch sync pending"
                failed > 0 -> "$failed channels unavailable"
                else -> null
            }
            detail to remaining
        }) { result ->
            online = false
            busy()
            val report = result.getOrNull()
            if (force) {
                when {
                    report == null -> message(error(result.exceptionOrNull()!!, "Could not refresh videos"))
                    report.first != null -> message(report.first!!)
                    report.second > 0 -> message("Updating ${report.second} more channels")
                    else -> message("Videos updated")
                }
            }
            if (!loading) load()
            if (refreshQueued) {
                val nextForce = forceQueued
                refreshQueued = false
                forceQueued = false
                refresh(nextForce)
            } else if (report != null && report.second > 0) {
                list.postDelayed({
                    if (!isFinishing && !isDestroyed && lifecycle.currentState.isAtLeast(androidx.lifecycle.Lifecycle.State.STARTED))
                        refresh(false, more = true)
                    else refreshed = false
                }, 8_000)
            }
        }
    }

    private fun syncNow(playlist: Boolean = false) {
        val ctx = applicationContext
        run(VideoAccount.network, {
            val token = VideoAccount.silent(ctx, VideoAccount.call(ctx, "status"))
            if (playlist) {
                val left = VideoAccount.call(ctx, "sync_playlist", token).getInt("queue")
                if (left > 0) VideoSyncWorker.schedule(ctx)
                if (left == 0) "Watched playlist synced" else "$left videos pending"
            } else {
                val count = VideoAccount.call(ctx, "sync", token).getInt("changed")
                if (count == 0) "Watch progress synced" else "Updated $count videos"
            }
        }) { result ->
            result.onSuccess(::message)
                .onFailure {
                    VideoSyncWorker.schedule(ctx)
                    message(error(it, "Watch sync pending. Check your connection or reconnect Google."))
                }
            if (!loading) load()
        }
    }

    private fun library(id: String? = null) {
        startActivity(Intent(this, VideoLibraryActivity::class.java).apply {
            if (id != null) {
                action = Intent.ACTION_SEND
                type = "text/plain"
                putExtra(Intent.EXTRA_TEXT, VideoLink.url(id))
            }
        })
    }

    private fun play(v: HubVideo, mode: String = if (v.saved) "saved" else if (v.public) "stream" else "embed") {
        startActivity(Intent(this, VideoPlaybackActivity::class.java)
            .putExtra("id", v.id).putExtra("title", v.title).putExtra("mode", mode))
    }

    private fun choices(title: String, items: List<Pair<String, () -> Unit>>) {
        AlertDialog.Builder(this).setTitle(title).setItems(items.map { it.first }.toTypedArray()) { _, i ->
            items[i].second()
        }.show()
    }

    private fun change(action: () -> Unit) {
        run(VideoStore.io, action) { result ->
            result.onFailure { message(error(it, "Could not update the video library")) }
            load()
        }
    }

    private fun options(v: HubVideo) {
        val ctx = applicationContext
        choices(v.title, buildList {
            if (v.saved) add("Play saved copy" to { play(v, "saved") })
            if (v.public) {
                add("Stream in player" to { play(v, "stream") })
                val prefs = getSharedPreferences("video-library", MODE_PRIVATE)
                val index = prefs.getInt("quality", VideoQuality.HD.ordinal)
                val quality = VideoQuality.entries.getOrNull(index) ?: VideoQuality.HD
                add("Video quality  ·  " + quality.label to {
                    choices("Stream and download quality", VideoQuality.entries.map { option ->
                        option.label to {
                            prefs.edit().putInt("quality", option.ordinal).apply()
                            options(v)
                        }
                    })
                })
            }
            add("YouTube player" to { play(v, "embed") })
            if (v.public && !v.saved) add("Download…" to { library(v.id) })
            if (v.public && v.channel.isNotEmpty()) {
                val followed = following().any { it.getString("id") == v.channel && it.getBoolean("local") }
                add((if (followed) "Unfollow on this device" else "Follow " + v.author) to {
                    change {
                        VideoAccount.call(ctx, "follow") {
                            put("id", v.channel); put("name", v.author); put("on", !followed)
                        }
                        runOnUiThread { if (!isFinishing && !isDestroyed) refresh(false) }
                    }
                })
            }
            if (v.channel.isNotEmpty() && following().any { it.getString("id") == v.channel }) {
                add("More from " + v.author to {
                    channel = v.channel
                    search = null
                    scrollToTop = true
                    load()
                })
            }
            fun mark(watched: Boolean) = change {
                val result = VideoAccount.call(ctx, "mark") { put("clip", VideoAccount.clip(v.id, v.title)); put("watched", watched) }
                VideoStore.get(ctx).position(v.id, 0)
                if (result.optBoolean("pending")) VideoSyncWorker.schedule(ctx, true)
            }
            add((if (v.watched) "Mark unwatched" else "Mark watched") to { mark(!v.watched) })
            if (v.position > 0L) add("Reset progress" to { mark(false) })
            add("Open in YouTube" to {
                val link = VideoLink.url(v.id) + if (v.position > 0) "&t=" + v.position / 1000 + "s" else ""
                runCatching { startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(link))) }
                    .onFailure { message("YouTube is unavailable") }
                Unit
            })
        })
    }

    private fun account() {
        val name = state.optString("name")
        val devices = state.optBoolean("sync")
        val ctx = applicationContext
        fun stop(op: String, title: String, body: String) {
            AlertDialog.Builder(this).setTitle(title).setMessage(body)
                .setNegativeButton("Cancel", null).setPositiveButton("Confirm") { _, _ ->
                    run(VideoAccount.network, {
                        VideoAccount.call(ctx, op)
                        VideoSyncWorker.enable(ctx, VideoAccount.enabled(VideoAccount.call(ctx, "status")))
                        if (op == "clear" || op == "disconnect") VideoThumbnails.clear()
                        if (op == "clear") VideoStore.get(ctx).clearPositions()
                    }) { result ->
                        result.onFailure { message(error(it, "Could not change account")) }
                        show(Tab.SUBSCRIPTIONS)
                    }
                }.show()
        }
        choices(name.ifEmpty { "YouTube account" }, buildList {
            add("Import subscriptions…" to { importChannels() })
            add("Import watch history…" to { importHistory() })
            if (name.isEmpty()) {
                add("Connect YouTube" to { authorize(false) })
            } else {
                if (devices) {
                    val time = state.optString("last").toLongOrNull()
                    val status = when {
                        state.optBoolean("pending") -> "Changes pending"
                        time != null -> DateUtils.getRelativeTimeSpanString(time).toString()
                        else -> "Waiting for connection"
                    }
                    add("Sync now  ·  $status" to { syncNow() })
                    add("Turn off device sync…" to {
                        stop("disable", "Turn off device sync?", "Discard pending changes on this device. Existing Drive files stay private.")
                    })
                } else {
                    add("Sync with TV…" to {
                        AlertDialog.Builder(this@VideoHubActivity).setTitle("Sync watch progress?")
                            .setMessage("Share new video titles, positions and completions with Plex Offline on your devices through private Google Drive app data. YouTube Watch History stays separate.")
                            .setNegativeButton("Cancel", null)
                            .setPositiveButton("Continue") { _, _ -> authorize(true) }.show()
                        Unit
                    })
                }
                if (state.optBoolean("playlist")) {
                    add("Sync watched playlist  ·  " + state.optInt("queue") + " pending" to { syncNow(playlist = true) })
                    val playlistId = state.optString("playlist_id")
                    if (playlistId.matches(Regex("[A-Za-z0-9_-]{1,128}"))) {
                        add("Open watched playlist" to {
                            val link = Uri.parse("https://www.youtube.com/playlist").buildUpon()
                                .appendQueryParameter("list", playlistId).build()
                            runCatching { startActivity(Intent(Intent.ACTION_VIEW, link)) }
                                .onFailure { message("YouTube is unavailable") }
                            Unit
                        })
                    }
                    add("Turn off playlist sync…" to {
                        stop("disable_playlist", "Turn off playlist sync?", "Discard unsent entries on this device. Existing videos stay in the private playlist.")
                    })
                } else {
                    add("Sync finished videos…" to {
                        AlertDialog.Builder(this@VideoHubActivity).setTitle("Create or reuse a private playlist?")
                            .setMessage("Add videos you finish here to Plex Offline · Watched, including after reconnecting. Google requires permission to manage YouTube. YouTube Watch History stays separate.")
                            .setNegativeButton("Cancel", null)
                            .setPositiveButton("Enable") { _, _ -> authorize(devices, playlist = true) }.show()
                        Unit
                    })
                }
                add("Reconnect Google" to { authorize(devices) })
                add("Disconnect…" to {
                    stop("disconnect", "Disconnect YouTube?", "Remove Google subscriptions and synced progress. Local follows, imports and videos stay on this device. Manage access in your Google account.")
                })
            }
            add("Clear watch history…" to {
                stop("clear", "Clear watch history?", "Remove local views, search results and pending playlist updates and turn off device sync. Existing Drive files and YouTube history stay unchanged.")
            })
            add("Premium downloads in YouTube" to {
                runCatching { startActivity(Intent(Intent.ACTION_VIEW, Uri.parse("https://www.youtube.com/feed/downloads"))) }
                    .onFailure { message("YouTube is unavailable") }
                Unit
            })
        })
    }

    private fun authorize(devices: Boolean, playlist: Boolean = false) {
        if (waitingForGrant || authorizing) return
        askDevices = devices
        askWrite = playlist || state.optBoolean("playlist")
        enablePlaylist = playlist
        authorizing = true
        val request = runCatching {
            Identity.getAuthorizationClient(this).authorize(VideoAccount.request(devices, askWrite))
        }.getOrElse {
            authorizing = false
            message("Google sign-in requires Google Play services")
            return
        }
        request.addOnSuccessListener { result ->
                authorizing = false
                if (isDestroyed || isFinishing || !lifecycle.currentState.isAtLeast(androidx.lifecycle.Lifecycle.State.STARTED))
                    return@addOnSuccessListener
                val pending = result.pendingIntent
                if (result.hasResolution() && pending != null) {
                    waitingForGrant = true
                    runCatching { authorization.launch(IntentSenderRequest.Builder(pending).build()) }.onFailure {
                        waitingForGrant = false
                        message("Could not open Google sign-in")
                    }
                } else {
                    waitingForGrant = false
                    accept(result)
                }
            }.addOnFailureListener {
                authorizing = false
                message("Google sign-in unavailable. Check the Android OAuth client.")
            }
    }

    private fun accept(result: AuthorizationResult) {
        val devices = askDevices
        val write = askWrite
        val playlist = enablePlaylist
        val ctx = applicationContext
        run(VideoAccount.network, {
            val token = VideoAccount.grant(result, devices, write)
            if (playlist) VideoAccount.call(ctx, "enable_playlist", token)
            else VideoAccount.call(ctx, "connect", token) { put("devices", devices) }
            if (devices || write) VideoSyncWorker.enable(ctx, true)
        }) { res ->
            res.onFailure { message(error(it, "Google authorization failed")) }
            res.onSuccess {
                if (playlist) message("Private playlist sync enabled")
                show(Tab.SUBSCRIPTIONS)
                refresh(!playlist)
            }
        }
    }
}

package app.plexoffline

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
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
import androidx.activity.viewModels
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.isVisible
import androidx.recyclerview.widget.GridLayoutManager
import androidx.recyclerview.widget.RecyclerView
import com.google.android.material.button.MaterialButton
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream
import java.security.MessageDigest
import java.util.concurrent.Executor
import java.util.concurrent.Future

/** Native YouTube inbox. The only web content is the explicitly opened official player. */
class VideoHubActivity : AppCompatActivity() {
    private enum class Tab(val label: String, val shelf: String? = null) {
        SUBSCRIPTIONS("Subscriptions"), RECOMMENDED("Home"), CONTINUE("Continue"), HISTORY("History"),
        WATCH_LATER("Watch later", "watch_later"), LIKED("Liked videos", "liked")
    }

    private lateinit var input: EditText
    private lateinit var list: RecyclerView
    private lateinit var empty: ScrollView
    private lateinit var emptyTitle: TextView
    private lateinit var connect: MaterialButton
    private lateinit var accountButton: MaterialButton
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
    private var relatedId: String? = null
    private var relatedTitle: String? = null
    private var state = JSONObject()
    private var generation = 0
    private var online = false
    private val fetchingShelves = mutableSetOf<String>()
    private var loading = false
    private var refreshQueued = false
    private var forceQueued = false
    private var restoringPosition = -1
    private var refreshed = false
    private var lastForegroundRefresh = 0L
    private var scrollToTop = false
    private val connection by viewModels<VideoConnection>()
    private var connectionDialog: AlertDialog? = null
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
        connection.returned(result)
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
        if (search != null) {
            relatedId = savedInstanceState?.getString("relatedId")
            relatedTitle = savedInstanceState?.getString("relatedTitle")
        }
        restoringPosition = savedInstanceState?.getInt("position", -1) ?: -1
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
            accountButton = button("Account") { account() }
            place(accountButton, margin = 6)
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
                        isVisible = t.shelf == null
                    }
                    tabs[t] = b
                    addView(b, LinearLayout.LayoutParams(-2, -2, 1f).apply {
                        marginStart = if (childCount == 0) 0 else dp(5)
                    })
                }
            })
        }, -1, -2)
        filter = button("Channels") { if (channel != null || search != null) show(tab) else channels() }
        refresh = button("Refresh") {
            when {
                relatedId != null -> related(relatedId!!, relatedTitle.orEmpty())
                search != null -> submit()
                channel != null -> refreshChannel(true)
                tab.shelf != null && channel == null -> refreshShelf(true)
                else -> refresh(true)
            }
        }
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
        connection.step.observe(this, ::onConnectionStep)
        onBackPressedDispatcher.addCallback(this) { back() }
        VideoAccount.feedsChanged.observe(this) {
            // A slow channel or sync pass can outlast the signed-in feeds.
            // Keep a search in progress and its results undisturbed.
            if (searchTask == null && search == null && channel == null && tab.shelf == null) load()
        }
        if (savedInstanceState == null) {
            intent.getStringExtra("videoId")?.takeIf(VideoLink::validId)?.let { id ->
                input.setText(VideoLink.url(id))
                input.post { if (!isFinishing && !isDestroyed) submit() }
            }
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putString("query", input.text.toString())
        outState.putString("hits", search?.toString()?.takeIf { it.length <= 64 * 1024 })
        outState.putString("relatedId", relatedId)
        outState.putString("relatedTitle", relatedTitle)
        outState.putInt("position", (list.layoutManager as GridLayoutManager).findFirstVisibleItemPosition())
        outState.putInt("tab", tab.ordinal)
        outState.putString("channel", channel)
        super.onSaveInstanceState(outState)
    }

    override fun onStart() {
        super.onStart()
        load()
        if (connection.busy) return
        if (channel != null) refreshChannel(false)
        if (tab.shelf != null && search == null && channel == null) refreshShelf(false)
        if (!refreshed || SystemClock.elapsedRealtime() - lastForegroundRefresh > 90_000) {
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

    override fun onDestroy() {
        connectionDialog?.dismiss()
        super.onDestroy()
    }

    private fun show(t: Tab) {
        generation++
        restoringPosition = -1
        channel = null
        search = null
        relatedId = null
        relatedTitle = null
        tab = t
        input.text.clear()
        scrollToTop = true
        load()
        if (t.shelf != null) refreshShelf(false)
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
        val checking = (channel ?: tab.shelf) in fetchingShelves && search == null
        val fetching = checking || (online && tab.shelf == null && channel == null && search == null)
        progress.visibility = if (fetching || loading || connection.busy) View.VISIBLE else View.INVISIBLE
        refresh.isEnabled = !fetching && !loading && !connection.busy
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
                active.shelf != null -> VideoAccount.call(ctx, "saved_shelf") { put("shelf", active.shelf) }
                else -> VideoAccount.call(ctx, "page") { put("view", active.name.lowercase()) }
            }
            val result = data.getJSONArray("videos")
            val saved = VideoStore.get(ctx).all().filter { it.state == OfflineVideo.State.READY }.mapTo(hashSetOf()) { it.id }
            val rows = List(result.length()) { i ->
                val item = result.getJSONObject(i)
                HubVideo.parse(item, item.getString("id") in saved)
            }
            Triple(current, rows, data.optJSONObject("status"))
        }) { result ->
            if (ticket != generation) return@run
            loading = false
            busy()
            val (current, rows, shelfStatus) = result.getOrElse {
                message(error(it, "Video library unavailable"))
                return@run
            }
            state = current
            val signedIn = state.optString("account").isNotEmpty()
            if (!signedIn && active.shelf != null) {
                show(Tab.SUBSCRIPTIONS)
                return@run
            }
            for ((t, b) in tabs) b.isVisible = signedIn || t.shelf == null
            val home = current.optJSONObject("home")
            val subs = current.optJSONObject("subscriptions")
            val history = current.optJSONObject("history_feed")
            val serverHome = (home?.optInt("count") ?: 0) > 0
            tabs[Tab.RECOMMENDED]?.text = if (serverHome) "Home" else "Picks"
            val names = following()
            filter.text = when {
                id != null -> "‹  " + (names.find { it.optString("id") == id }?.optString("name")
                    ?: rows.firstOrNull()?.author?.takeIf { it.isNotBlank() } ?: "Channels")
                relatedId != null -> "‹  Related to " + relatedTitle.orEmpty()
                hits != null -> "‹  Search results"
                shelfStatus != null && shelfStatus.optString("problem").isNotEmpty() ->
                    if (rows.isEmpty()) "Channels  ·  YouTube unavailable" else "Channels  ·  Cached"
                shelfStatus != null -> "Channels  ·  " + rows.size + " videos"
                active == Tab.RECOMMENDED && serverHome ->
                    if (home?.optString("problem").isNullOrEmpty()) "Channels  ·  YouTube Home" else "Channels  ·  Cached Home"
                active == Tab.RECOMMENDED -> "Channels  ·  Local picks"
                active == Tab.SUBSCRIPTIONS && !subs?.optString("problem").isNullOrEmpty() ->
                    if ((subs?.optInt("count") ?: 0) > 0) "Channels  ·  Cached" else "Channels  ·  Local feed"
                active == Tab.HISTORY && state.optBoolean("remote_history") -> when {
                    history?.optString("problem").isNullOrEmpty() && (history?.optLong("updated") ?: 0L) > 0L -> "Channels  ·  YouTube + device"
                    (history?.optInt("count") ?: 0) > 0 -> "Channels  ·  Cached history"
                    else -> "Channels  ·  Device history"
                }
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
                id != null -> if (id in fetchingShelves) "Checking channel…" else "No recent uploads"
                active.shelf in fetchingShelves -> "Checking YouTube…"
                !shelfStatus?.optString("problem").isNullOrEmpty() -> shelfStatus?.optString("problem")
                active.shelf != null -> if ((shelfStatus?.optLong("updated") ?: 0L) > 0) "No videos here" else "YouTube unavailable"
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
                openChannel(all[i].getString("id"))
            }.show()
    }

    private fun openChannel(id: String) {
        channel = id
        search = null
        relatedId = null
        relatedTitle = null
        scrollToTop = true
        load()
        refreshChannel(false)
    }

    private fun refreshChannel(force: Boolean) {
        val id = channel ?: return
        if (!fetchingShelves.add(id)) return
        busy()
        val ctx = applicationContext
        run(VideoAccount.network, {
            VideoAccount.call(ctx, "refresh_channel") { put("id", id); put("force", force) }
        }) { result ->
            fetchingShelves.remove(id)
            busy()
            if (channel == id && search == null && searchTask == null) {
                if (force) result.onFailure { message(error(it, "Channel unavailable")) }
                load()
            }
        }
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
                relatedId = null
                relatedTitle = null
                channel = null
                scrollToTop = true
                load()
            }
        }
        list.postDelayed(searchTimeout, 75_000)
    }

    private fun related(id: String, title: String) {
        cancelSearch()
        val ticket = ++generation
        val ctx = applicationContext
        loading = true
        busy()
        searchTask = VideoAccount.network.submit {
            val result = runCatching {
                VideoAccount.call(ctx, "related") { put("id", id) }.getJSONArray("videos")
            }
            runOnUiThread {
                if (ticket != generation || isFinishing || isDestroyed) return@runOnUiThread
                list.removeCallbacks(searchTimeout)
                searchTask = null
                loading = false
                busy()
                search = result.getOrElse {
                    message(error(it, "No related videos"))
                    return@runOnUiThread
                }
                relatedId = id
                relatedTitle = title
                channel = null
                scrollToTop = true
                load()
            }
        }
        list.postDelayed(searchTimeout, 25_000)
    }

    private fun refreshShelf(force: Boolean) {
        val shelf = tab.shelf ?: return
        if (!fetchingShelves.add(shelf)) return
        busy()
        val ctx = applicationContext
        run(VideoAccount.network, {
            val current = VideoAccount.call(ctx, "status")
            if (current.optString("account").isNotEmpty()) {
                val token = VideoAccount.silent(ctx, current)
                VideoAccount.call(ctx, "refresh_shelf", token) { put("shelf", shelf); put("force", force) }
            }
        }) { result ->
            fetchingShelves.remove(shelf)
            busy()
            if (tab.shelf == shelf && search == null && channel == null && searchTask == null) {
                if (force) result.onFailure { message(error(it, "YouTube library unavailable")) }
                load()
            }
        }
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
        val activeTab = tab
        online = true
        busy()
        val ctx = applicationContext
        run(VideoAccount.refreshes, {
            val current = VideoAccount.call(ctx, "status")
            val connected = !more && current.optString("account").isNotEmpty()
            if (connected && VideoAccount.enabled(current)) {
                VideoSyncWorker.enable(ctx, true)
                VideoSyncWorker.schedule(ctx, immediate = true)
            }
            val token = if (connected) runCatching { VideoAccount.silent(ctx, current) }.getOrNull() else null
            val report = VideoAccount.call(ctx, "refresh", token) { put("force", force) }
            val failed = report.optInt("failed")
            val remaining = report.optInt("remaining")
            val selected = when (activeTab) {
                Tab.RECOMMENDED -> "home"
                Tab.SUBSCRIPTIONS -> "subscriptions"
                Tab.HISTORY -> "history_feed"
                else -> null
            }
            val issue = if (force && connected && selected != null)
                VideoAccount.call(ctx, "status").optJSONObject(selected)?.optString("problem") else null
            val detail = when {
                connected && token == null -> "Reconnect Google to update YouTube"
                !issue.isNullOrEmpty() -> issue
                report.optBoolean("account_error") -> "Could not update subscriptions"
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

    private fun syncYouTube() {
        val ctx = applicationContext
        run(VideoAccount.network, {
            val current = VideoAccount.call(ctx, "status")
            val token = VideoAccount.silent(ctx, current)
            if (current.optBoolean("reporting")) {
                val progress = VideoAccount.call(ctx, "sync_youtube", token) { put("force", true) }
                when {
                    progress.optString("problem").isNotEmpty() -> progress.getString("problem")
                    progress.optInt("queued") > 0 -> "Playback pending"
                    progress.optInt("unconfirmed") > 0 -> "Waiting for YouTube to confirm progress"
                    else -> "YouTube history checked"
                }
            } else {
                VideoAccount.call(ctx, "refresh_shelf", token) { put("shelf", "history"); put("force", true) }
                "YouTube history updated"
            }
        }) { result ->
            result.onSuccess(::message).onFailure { message(error(it, "Could not check YouTube history")) }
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
            add("Related videos" to { related(v.id, v.title) })
            if (v.public && !v.saved) add("Download…" to { library(v.id) })
            if (v.public && v.channel.isNotEmpty() && v.author.isNotBlank()) {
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
            if (v.channel.isNotEmpty() && v.author.isNotBlank()) {
                add("More from " + v.author to { openChannel(v.channel) })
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
                if (!VideoEntryActivity.openExternal(this@VideoHubActivity, link)) message("YouTube is unavailable")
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
                        VideoAccount.call(ctx, op) { if (op == "youtube_history") put("on", false) }
                        if (op == "disconnect") VideoDiagnostics.signIn = VideoDiagnostics.Status(VideoConnection.Result.DISCONNECTED)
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
                add("Google setup…" to connection::setup)
            } else {
                if (state.optBoolean("remote_history")) {
                    val progress = state.optJSONObject("progress")
                    val queue = progress?.optInt("queued") ?: 0
                    val sent = progress?.optInt("unconfirmed") ?: 0
                    val historyFeed = state.optJSONObject("history_feed")
                    val historyState = when {
                        queue > 0 -> "$queue pending"
                        sent > 0 -> "$sent unconfirmed"
                        !historyFeed?.optString("problem").isNullOrEmpty() ->
                            if ((historyFeed?.optInt("count") ?: 0) > 0) "Cached" else "Unavailable"
                        (progress?.optLong("confirmed") ?: 0L) > 0 -> "Matched " +
                            DateUtils.getRelativeTimeSpanString(progress!!.getLong("confirmed"))
                        (historyFeed?.optLong("updated") ?: 0L) > 0 -> DateUtils.getRelativeTimeSpanString(historyFeed!!.getLong("updated")).toString()
                        else -> "Check now"
                    }
                    add("YouTube history  ·  $historyState" to { syncYouTube() })
                    if (state.optBoolean("reporting")) {
                        add("Stop sharing playback…" to {
                            stop("disable_report", "Stop sharing playback?", "Discard unsent and unconfirmed progress on this device. YouTube history stays on your account.")
                        })
                    } else {
                        add("Share playback with YouTube…" to {
                            AlertDialog.Builder(this@VideoHubActivity).setTitle("Share future playback?")
                                .setMessage("Send actual viewing progress from this player to YouTube, including after reconnecting. This may change your watch history and recommendations. Google requires YouTube management access. YouTube may decline reports.")
                                .setNegativeButton("Cancel", null)
                                .setPositiveButton("Continue") { _, _ -> authorize(devices, reporting = true) }.show()
                            Unit
                        })
                    }
                    add("Hide YouTube history…" to {
                        stop("youtube_history", "Hide YouTube history?", "Remove cached YouTube history, stop playback sharing and discard pending reports. Your local bookmarks stay here.")
                    })
                } else {
                    add("Show YouTube history…" to {
                        AlertDialog.Builder(this@VideoHubActivity).setTitle("Show YouTube history?")
                            .setMessage("Read recent views and available resume points from $name. Keep a copy on this device for offline use. Sharing your playback is a separate setting.")
                            .setNegativeButton("Cancel", null).setPositiveButton("Show history") { _, _ ->
                                run(VideoAccount.network, {
                                    VideoAccount.call(ctx, "youtube_history") { put("on", true) }
                                }) { result ->
                                    result.onSuccess { show(Tab.HISTORY); syncYouTube() }
                                        .onFailure { message(error(it, "Could not enable history")) }
                                }
                            }.show()
                        Unit
                    })
                }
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
                stop("clear", "Clear watch history?", "Remove local history, search results and pending updates. Turn off device sync and YouTube history sharing. Existing Drive files and YouTube history stay unchanged.")
            })
            add("Premium downloads in YouTube" to {
                runCatching { startActivity(Intent(Intent.ACTION_VIEW, Uri.parse("https://www.youtube.com/feed/downloads"))) }
                    .onFailure { message("YouTube is unavailable") }
                Unit
            })
        })
    }

    private fun authorize(devices: Boolean, playlist: Boolean = false, reporting: Boolean = false) {
        val write = playlist || reporting || state.optBoolean("playlist") || state.optBoolean("reporting")
        connection.start(VideoConnection.Request(devices, write, playlist, reporting))
    }

    private fun onConnectionStep(step: VideoConnection.Step) {
        connectionDialog?.dismiss()
        connectionDialog = null
        val active = connection.busy
        accountButton.isEnabled = !active
        connect.isEnabled = !active
        connect.text = when (step) {
            VideoConnection.Checking -> "Checking YouTube channel…"
            else -> if (active) "Connecting…" else "Connect YouTube"
        }
        busy()
        when (step) {
            VideoConnection.Setup -> googleSetup()
            is VideoConnection.Consent -> connection.launch {
                authorization.launch(IntentSenderRequest.Builder(it).build())
            }
            is VideoConnection.Failed -> {
                val detail = step.issue.detail + (step.code?.let { "\n\nGoogle status $it" } ?: "")
                connectionDialog = AlertDialog.Builder(this).setTitle("YouTube authorization incomplete")
                    .setMessage(detail)
                    .setNegativeButton("Close") { _, _ -> connection.acknowledge() }
                    .setNeutralButton("Google setup") { _, _ -> connection.setup() }
                    .setPositiveButton("Retry") { _, _ -> connection.start(step.request) }
                    .setOnCancelListener { connection.acknowledge() }
                    .show()
            }
            is VideoConnection.Connected -> {
                connection.acknowledge()
                message(when {
                    step.request.playlist -> "Private playlist sync enabled"
                    step.request.reporting -> "Sharing future playback with YouTube"
                    step.request.devices -> "YouTube connected · Device sync enabled"
                    else -> "YouTube connected"
                })
                show(Tab.SUBSCRIPTIONS)
                refresh(!step.request.playlist)
            }
            else -> Unit
        }
    }

    @Suppress("DEPRECATION")
    private fun googleSetup() {
        // Use the installed certificate so Preview and local builds get their own values.
        val fingerprint = runCatching {
            val signature = packageManager.getPackageInfo(packageName, PackageManager.GET_SIGNATURES)
                .signatures?.singleOrNull() ?: return@runCatching null
            MessageDigest.getInstance("SHA-1").digest(signature.toByteArray()).joinToString(":") {
                "%02X".format(it)
            }
        }.getOrNull()
        val body = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(dp(22), dp(10), dp(22), 0)
        }
        fun link(label: String, path: String) {
            body.addView(button(label) {
                val url = Uri.parse("https://console.cloud.google.com/$path")
                runCatching { startActivity(Intent(Intent.ACTION_VIEW, url)) }
                    .onFailure { message("Browser unavailable") }
            }, -1, -2)
        }
        fun field(label: String, value: String) {
            body.addView(row().apply {
                place(TextView(context).apply {
                    text = label
                    setTextColor(videoMuted)
                }, 1f)
                place(button("Copy") {
                    getSystemService(ClipboardManager::class.java)?.setPrimaryClip(ClipData.newPlainText(label, value))
                    if (android.os.Build.VERSION.SDK_INT < 33) message("Copied $label")
                }.apply { contentDescription = "Copy $label" })
            }, -1, -2)
            body.addView(TextView(this).apply {
                typeface = Typeface.MONOSPACE
                setTextColor(Color.WHITE)
                text = value
                setTextIsSelectable(true)
                setPadding(0, 0, 0, dp(8))
            }, -1, -2)
        }
        link("1. Enable YouTube Data API v3", "apis/library/youtube.googleapis.com")
        link("2. Configure audience and test users", "auth/audience")
        link("3. Create an Android OAuth client", "auth/clients")
        field("Package name", packageName)
        if (fingerprint != null) field("Certificate SHA-1", fingerprint)
        else message("Signing certificate unavailable")
        connectionDialog = AlertDialog.Builder(this).setTitle("Google Cloud setup")
            .setView(ScrollView(this).apply { addView(body) })
            .setPositiveButton("Done") { _, _ -> connection.acknowledge() }
            .setOnCancelListener { connection.acknowledge() }
            .show()
    }
}

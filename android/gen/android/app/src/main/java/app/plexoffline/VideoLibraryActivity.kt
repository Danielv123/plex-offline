package app.plexoffline

import android.content.ActivityNotFoundException
import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.net.ConnectivityManager
import androidx.activity.result.contract.ActivityResultContracts
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.PopupMenu
import android.widget.ProgressBar
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.isVisible
import app.plexoffline.OfflineVideo.State
import com.google.android.material.button.MaterialButton
import java.util.concurrent.atomic.AtomicBoolean

/** Shared links only prefill the form. Starting a download always takes a confirmation. */
class VideoLibraryActivity : AppCompatActivity() {
    private val store by lazy { VideoStore.get(applicationContext) }
    private val ui = Handler(Looper.getMainLooper())
    private val loading = AtomicBoolean()
    private val cards = mutableMapOf<String, Card>()
    private val amber = Color.rgb(255, 179, 54)
    private val muted = Color.rgb(178, 189, 204)
    private var quality = VideoQuality.HD
    private lateinit var input: EditText
    private lateinit var list: LinearLayout
    private lateinit var empty: TextView
    private var visible = false
    private var exporting: String? = null
    private val saveCopy = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { response ->
        val id = exporting
        exporting = null
        val uri = response.data?.data
        if (response.resultCode == RESULT_OK && id != null && uri?.scheme == "content") {
            val app = applicationContext
            message("Copying video…")
            VideoStore.exports.execute {
                val ok = runCatching {
                    check(store.item(id)?.state == State.READY)
                    val file = checkNotNull(VideoStore.file(app, id))
                    val length = file.length()
                    val bytes = file.inputStream().use { source ->
                        checkNotNull(app.contentResolver.openOutputStream(uri, "w")).use { dest ->
                            source.copyTo(dest, 256 * 1024)
                        }
                    }
                    check(bytes == length)
                }.isSuccess
                ui.post { Toast.makeText(app, if (ok) "Video copied" else "Copy failed. Check the destination.",
                    Toast.LENGTH_LONG).show() }
            }
        }
    }
    private val tick = object : Runnable {
        override fun run() {
            refresh()
            if (visible) ui.postDelayed(this, 1000)
        }
    }

    private fun dp(n: Int) = (n * resources.displayMetrics.density + 0.5f).toInt()
    private fun column() = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
    private fun row() = LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL
        gravity = Gravity.CENTER_VERTICAL
    }

    private fun LinearLayout.add(view: View, top: Int = 0, weight: Float = 0f) {
        val w = when {
            weight > 0 -> 0
            orientation == LinearLayout.HORIZONTAL -> ViewGroup.LayoutParams.WRAP_CONTENT
            else -> ViewGroup.LayoutParams.MATCH_PARENT
        }
        addView(view, LinearLayout.LayoutParams(w, ViewGroup.LayoutParams.WRAP_CONTENT, weight).apply {
            topMargin = dp(top)
            if (orientation == LinearLayout.HORIZONTAL && childCount > 0) marginStart = dp(8)
        })
    }

    private fun label(s: String, size: Int, bold: Boolean = false) = TextView(this).apply {
        text = s
        textSize = size.toFloat()
        if (bold) typeface = Typeface.DEFAULT_BOLD
        setTextColor(if (bold) Color.WHITE else muted)
    }

    private fun button(title: String, primary: Boolean = false, click: (View) -> Unit) =
        MaterialButton(this).apply {
            text = title
            isAllCaps = false
            textSize = 14f
            minWidth = 0
            minimumWidth = 0
            minHeight = dp(48)
            cornerRadius = dp(12)
            setPaddingRelative(dp(12), dp(5), dp(12), dp(5))
            setTextColor(if (primary) Color.BLACK else Color.WHITE)
            setBackgroundColor(if (primary) amber else Color.rgb(45, 55, 71))
            setOnClickListener(click)
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        val bars = SystemBarStyle.dark(Color.TRANSPARENT)
        enableEdgeToEdge(statusBarStyle = bars, navigationBarStyle = bars)
        super.onCreate(savedInstanceState)
        exporting = savedInstanceState?.getString("exporting")
        val root = column()
        root.setPadding(dp(19), dp(12), dp(19), dp(24))
        val scroll = ScrollView(this).apply { addView(root); isFillViewport = true }
        ViewCompat.setOnApplyWindowInsetsListener(scroll) { v, insets ->
            val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or
                WindowInsetsCompat.Type.displayCutout() or WindowInsetsCompat.Type.ime())
            v.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            insets
        }
        setContentView(scroll)
        root.add(row().apply {
            add(button("Back") { finish() })
            add(label("Saved videos", 23, true), weight = 1f)
        })
        root.add(row().apply {
            add(button("Open YouTube") { youtube("https://www.youtube.com/") }, weight = 1f)
            add(button("Premium downloads") { youtube("https://www.youtube.com/feed/downloads") }, weight = 1f)
        }, 14)

        val shared = if (intent.action == Intent.ACTION_SEND && intent.type == "text/plain")
            intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString() else null
        val prefs = getSharedPreferences("video-library", MODE_PRIVATE)
        quality = VideoQuality.entries.getOrNull(savedInstanceState?.getInt("quality", -1)
            ?: prefs.getInt("quality", VideoQuality.HD.ordinal)) ?: VideoQuality.HD
        root.add(label("Video link", 19, true), 26)
        input = EditText(this).apply {
            hint = "YouTube link"
            setHintTextColor(muted)
            setTextColor(Color.WHITE)
            textSize = 16f
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            isSingleLine = true
            imeOptions = EditorInfo.IME_ACTION_DONE
            setPadding(dp(14), dp(12), dp(14), dp(12))
            background = GradientDrawable().apply {
                cornerRadius = dp(12).toFloat()
                setColor(Color.rgb(28, 35, 46))
                setStroke(dp(1), Color.rgb(75, 87, 105))
            }
            val link = shared?.let(VideoLink::shared)?.let(VideoLink::url)
            setText(savedInstanceState?.getString("input") ?: link.orEmpty())
            if (savedInstanceState == null && shared != null && link == null) error = "Share a single YouTube video"
        }
        root.add(input, 13)
        root.add(row().apply {
            add(button("Stream") { openVideo("stream") }, weight = 1f)
            add(button("YouTube player") { openVideo("embed") }, weight = 1f)
        }, 6)
        root.add(row().apply {
            val selector = button(quality.label + "  ▾") { v ->
                PopupMenu(this@VideoLibraryActivity, v).apply {
                    VideoQuality.entries.forEach { menu.add(0, it.ordinal, it.ordinal, it.label) }
                    setOnMenuItemClickListener {
                        quality = VideoQuality.entries[it.itemId]
                        prefs.edit().putInt("quality", quality.ordinal).apply()
                        (v as TextView).text = quality.label + "  ▾"
                        true
                    }
                }.show()
            }
            add(selector, weight = 1f)
            add(button("Download", true) { confirm() }, weight = 1f)
        }, 6)
        root.add(label("On this device", 19, true), 28)
        empty = label("No saved videos", 15)
        root.add(empty, 15)
        list = column()
        root.add(list)
        // Recover after an interrupted removal or a process exit between
        // inserting the queue row and handing the work to Android.
        val app = applicationContext
        edit {
            val db = VideoStore.get(app)
            for (v in db.all()) if (v.state == State.REMOVING && !VideoWorker.running(v.id)) VideoWorker.cleanup(app, v.id)
            if (db.next() != null) VideoWorker.ensureScheduled(app)
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putString("exporting", exporting)
        outState.putString("input", input.text.toString())
        outState.putInt("quality", quality.ordinal)
        super.onSaveInstanceState(outState)
    }

    override fun onStart() {
        super.onStart()
        visible = true
        ui.post(tick)
    }

    override fun onStop() {
        visible = false
        ui.removeCallbacks(tick)
        super.onStop()
    }

    private fun youtube(link: String) {
        for (pkg in listOf("com.google.android.youtube", "com.google.android.youtube.tv", null)) {
            try {
                startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(link)).setPackage(pkg))
                return
            } catch (_: ActivityNotFoundException) { /* Try the next installed handler. */ }
        }
        message("YouTube is unavailable")
    }

    private fun message(text: String) {
        if (!isDestroyed) Toast.makeText(this, text, Toast.LENGTH_LONG).show()
    }

    private fun openVideo(mode: String) {
        val id = VideoLink.parse(input.text.toString())
        if (id == null) {
            input.error = "Enter a single YouTube video link"
            return
        }
        startActivity(Intent(this, VideoPlaybackActivity::class.java).putExtra("id", id).putExtra("mode", mode))
    }

    private fun confirm() {
        val id = VideoLink.parse(input.text.toString())
        if (id == null) {
            input.error = "Enter a single YouTube video link"
            return
        }
        val selected = quality
        AlertDialog.Builder(this)
            .setTitle("Save video · " + selected.label)
            .setMessage("Only save videos you own or have permission to download.")
            .setNegativeButton("Cancel", null)
            .setPositiveButton("Download") { _, _ ->
                edit {
                    val added = store.add(id, selected)
                    if (added) VideoWorker.plan(applicationContext)
                    ui.post {
                        if (added) input.text.clear() else message("Already in your library")
                    }
                }
            }.show()
    }

    private fun edit(action: () -> Unit) {
        VideoStore.io.execute {
            val result = runCatching(action)
            ui.post {
                if (result.isFailure) message("Could not update the video library")
                refresh()
            }
        }
    }

    private fun queuedStatus(): String {
        val network = getSystemService(ConnectivityManager::class.java)
        return when {
            network.activeNetwork == null -> "Waiting for network"
            Background.config(this).wifiOnly && network.isActiveNetworkMetered -> "Waiting for Wi-Fi"
            else -> "Queued"
        }
    }

    private fun refresh() {
        if (!visible || !loading.compareAndSet(false, true)) return
        VideoStore.io.execute {
            val rows = runCatching {
                val videos = store.all()
                runCatching { VideoAccount.withProgress(applicationContext, videos) }.getOrDefault(videos)
            }.getOrNull()
            val status = if (rows?.any { it.state == State.QUEUED } == true) {
                runCatching { queuedStatus() }.getOrDefault("Queued")
            } else "Queued"
            ui.post {
                loading.set(false)
                if (!visible || rows == null) return@post
                empty.isVisible = rows.isEmpty()
                val ids = rows.mapTo(mutableSetOf()) { it.id }
                for (id in cards.keys.toList()) {
                    if (id !in ids) list.removeView(cards.remove(id)?.root)
                }
                for (video in rows) {
                    val card = cards.getOrPut(video.id) { Card().also { list.add(it.root, 13) } }
                    card.bind(video, status)
                }
            }
        }
    }

    private fun export(video: OfflineVideo) = edit {
        val file = VideoStore.file(applicationContext, video.id)
        ui.post {
            if (!visible) return@post
            if (file == null) {
                message("Saved file unavailable")
                return@post
            }
            val picker = Intent(Intent.ACTION_CREATE_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = when (file.extension) {
                    "mp4" -> "video/mp4"
                    "webm" -> "video/webm"
                    "mov" -> "video/quicktime"
                    else -> "video/x-matroska"
                }
                putExtra(Intent.EXTRA_TITLE, VideoLink.exportName(video, file.extension))
            }
            exporting = video.id
            try {
                saveCopy.launch(picker)
            } catch (_: ActivityNotFoundException) {
                exporting = null
                message("File picker unavailable")
            }
        }
    }

    private fun change(video: OfflineVideo, to: State) = edit {
        val id = video.id
        if (store.transition(id, video.state, to)) {
            if (to == State.QUEUED) VideoWorker.plan(applicationContext)
            else VideoWorker.interrupt(applicationContext, id, remove = to == State.REMOVING)
        }
    }

    private fun remove(video: OfflineVideo) {
        AlertDialog.Builder(this)
            .setTitle("Remove from this device?")
            .setMessage(video.title)
            .setNegativeButton("Cancel", null)
            .setPositiveButton("Remove") { _, _ -> change(video, State.REMOVING) }
            .show()
    }

    private inner class Card {
        val root = column()
        private val title = label("", 17, true)
        private val detail = label("", 14)
        private val bar = ProgressBar(this@VideoLibraryActivity, null, android.R.attr.progressBarStyleHorizontal)
        private lateinit var video: OfflineVideo
        private val action = button("", true) {
            when (video.state) {
                State.QUEUED -> change(video, State.PAUSED)
                State.PAUSED, State.FAILED -> change(video, State.QUEUED)
                State.READY -> startActivity(Intent(this@VideoLibraryActivity, VideoPlaybackActivity::class.java)
                    .putExtra("id", video.id))
                State.REMOVING -> Unit
            }
        }
        private val copy = button("Export") {
            when (video.state) {
                State.READY -> export(video)
                State.FAILED -> youtube(VideoLink.url(video.id))
                else -> Unit
            }
        }
        private val delete = button("Remove") { remove(video) }

        init {
            root.background = GradientDrawable().apply {
                cornerRadius = dp(16).toFloat()
                setColor(Color.rgb(28, 35, 46))
            }
            root.setPadding(dp(14), dp(14), dp(14), dp(10))
            root.add(title)
            root.add(detail, 5)
            bar.max = 100
            bar.progressTintList = android.content.res.ColorStateList.valueOf(amber)
            root.add(bar, 7)
            root.add(row().apply {
                add(action, weight = 1f)
                add(copy, weight = 1f)
                add(delete, weight = 1f)
            }, 7)
        }

        fun bind(item: OfflineVideo, queued: String) {
            video = item
            val running = VideoWorker.running(item.id)
            val transfer = VideoWorker.transfer(item.id)
            val status = when (item.state) {
                State.QUEUED -> when {
                    !running -> queued
                    transfer == null -> "Starting…"
                    else -> buildString {
                        append(transfer.part)
                        transfer.percent?.let { append(" $it%") }
                        transfer.speedKiB?.let { append("  ·  $it KiB/s") }
                        transfer.etaSeconds?.let { append("  ·  " + android.text.format.DateUtils.formatElapsedTime(it) + " left") }
                    }
                }
                State.PAUSED -> item.error.ifEmpty { "Paused" }
                State.FAILED -> item.error.ifEmpty { "Failed" }
                State.READY -> when {
                    item.watched -> "Saved · Watched"
                    item.position > 0L -> "Saved · " + android.text.format.DateUtils.formatElapsedTime(item.position / 1000)
                    else -> "Saved"
                }
                State.REMOVING -> "Removing…"
            }
            title.text = item.title
            detail.text = item.quality.label + "  ·  " + status
            bar.isVisible = item.state == State.QUEUED || item.state == State.PAUSED
            bar.isIndeterminate = running && transfer?.percent == null
            bar.progress = transfer?.percent ?: item.progress
            copy.isVisible = item.state == State.READY || item.state == State.FAILED
            copy.text = if (item.state == State.FAILED) "YouTube" else "Export"
            action.isVisible = item.state != State.REMOVING
            delete.isVisible = action.isVisible
            action.text = when (item.state) {
                State.QUEUED -> "Pause"
                State.PAUSED -> "Resume"
                State.FAILED -> "Retry"
                State.READY -> if (item.position > 0) "Resume" else "Play"
                State.REMOVING -> ""
            }
        }
    }
}

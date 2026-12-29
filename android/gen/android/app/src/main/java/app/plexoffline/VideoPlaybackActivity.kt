package app.plexoffline

import android.annotation.SuppressLint
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.KeyEvent
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import android.widget.FrameLayout
import android.widget.ProgressBar
import android.widget.TextView
import androidx.appcompat.app.AlertDialog
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.media3.common.AudioAttributes
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.okhttp.OkHttpDataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.exoplayer.source.MergingMediaSource
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import androidx.media3.ui.PlayerView
import app.plexoffline.VideoDiagnostics.Playback
import app.plexoffline.VideoDiagnostics.Status
import org.json.JSONArray
import java.util.concurrent.Future

/** Private in-app player. Intents contain a video ID and mode, never an arbitrary media URL. */
@androidx.annotation.OptIn(markerClass = [UnstableApi::class])
class VideoPlaybackActivity : AppCompatActivity() {
    private val store by lazy { VideoStore.get(applicationContext) }
    private val ui = Handler(Looper.getMainLooper())
    private lateinit var root: FrameLayout
    private lateinit var id: String
    private lateinit var titleText: String
    private lateinit var mode: String
    private var view: PlayerView? = null
    private var web: WebView? = null
    private var player: ExoPlayer? = null
    private var task: Future<*>? = null
    private var generation = 0
    private var lastPosition = 0L
    private var lastDuration = 0L
    private var lastSaved = -1L
    private var finished = false
    private var failure: AlertDialog? = null
    private val checkpoint = object : Runnable {
        override fun run() {
            save(false)
            ui.postDelayed(this, 5_000)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        id = intent.getStringExtra("id").orEmpty()
        titleText = intent.getStringExtra("title") ?: id
        mode = savedInstanceState?.getString("mode") ?: intent.getStringExtra("mode") ?: "saved"
        if (!VideoLink.validId(id) || mode !in setOf("stream", "saved", "embed")) {
            finish()
            return
        }
        root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        setContentView(root)
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowCompat.getInsetsController(window, root).apply {
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            hide(WindowInsetsCompat.Type.systemBars())
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        outState.putString("mode", mode)
        super.onSaveInstanceState(outState)
    }

    override fun onStart() {
        super.onStart()
        if (!isFinishing) start()
    }

    private fun start(tryDirect: Boolean = true) {
        val ticket = ++generation
        finished = false
        lastPosition = 0
        lastDuration = 0
        lastSaved = -1
        root.removeAllViews()
        root.addView(ProgressBar(this), FrameLayout.LayoutParams(-2, -2, Gravity.CENTER))
        root.addView(TextView(this).apply {
            text = if (mode == "saved") "Opening video…" else "Opening stream…"
            setTextColor(Color.WHITE)
            gravity = Gravity.CENTER
        }, FrameLayout.LayoutParams(-1, -2, Gravity.CENTER).apply { topMargin = videoDp(78) })
        val ctx = applicationContext
        val path = mode
        val fromCard = intent.getLongExtra("resume", 0L).coerceIn(0L, 604_800_000L)
        // Read on the same serial executor used by the previous player's final save.
        VideoStore.io.execute {
            val item = runCatching { store.item(id) }.getOrNull()
            val fallback = item?.position?.takeIf { it > 0 } ?: fromCard
            val position = runCatching { VideoAccount.position(ctx, id, fallback) }.getOrDefault(fallback)
            val local = if (path == "saved" && item?.state == OfflineVideo.State.READY)
                runCatching { VideoStore.file(ctx, id) }.getOrNull() else null
            val html = if (path == "embed") runCatching {
                VideoAccount.call(ctx, "embed") {
                    put("id", id); put("position", position); put("package", ctx.packageName)
                }.getString("html")
            }.getOrNull() else null
            ui.post {
                if (ticket != generation || isFinishing) return@post
                lastSaved = position
                when (path) {
                    "saved" -> {
                        if (local == null) fail("Saved file unavailable")
                        else {
                            titleText = item?.title ?: titleText
                            native { setMediaItem(MediaItem.fromUri(Uri.fromFile(local)), position) }
                        }
                    }
                    "embed" -> if (html == null) fail("YouTube player unavailable") else embed(html, ticket)
                    "stream" -> {
                        val setting = getSharedPreferences("video-library", MODE_PRIVATE).getInt("quality", VideoQuality.HD.ordinal)
                        val quality = VideoQuality.entries.getOrNull(setting) ?: VideoQuality.HD
                        ui.postDelayed({
                            if (ticket == generation && task != null && !isFinishing) {
                                root.addView(android.widget.Button(this).apply {
                                    text = "Use YouTube player"
                                    isAllCaps = false
                                    setOnClickListener {
                                        release()
                                        mode = "embed"
                                        start()
                                    }
                                }, FrameLayout.LayoutParams(-2, -2, Gravity.CENTER).apply { topMargin = videoDp(136) })
                            }
                        }, 8_000)
                        ui.postDelayed({
                            if (ticket == generation && task != null) {
                                VideoDiagnostics.stream = Status(PublicVideo.Lookup.TIMEOUT)
                                fail("Stream lookup timed out")
                            }
                        }, 120_000)
                        VideoDiagnostics.stream = Status(PublicVideo.Lookup.OPENING)
                        task = VideoAccount.network.submit {
                            val result = runCatching { PublicVideo.resolve(ctx, id, quality, tryDirect) }
                            ui.post resolved@{
                                if (ticket != generation || isFinishing) return@resolved
                                task = null
                                val stream = result.getOrElse {
                                    val issue = VideoDownload.classify(it)
                                    VideoDiagnostics.stream = Status(issue)
                                    fail(PublicVideo.streamError(issue), needsAccount = issue == VideoDownload.Failure.SIGN_IN)
                                    return@resolved
                                }
                                VideoDiagnostics.stream = Status(if (stream.direct) PublicVideo.Lookup.INNERTUBE
                                    else PublicVideo.Lookup.YT_DLP)
                                titleText = stream.title
                                native(stream.direct) {
                                    setMediaSource(videoTracks(source(stream.video), stream.audio?.let(::source)), position)
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    private fun source(track: PublicVideo.Track): MediaSource {
        val factory = OkHttpDataSource.Factory(PublicVideo.http)
        if (track.agent.isNotBlank()) factory.setUserAgent(track.agent)
        return ProgressiveMediaSource.Factory(factory).createMediaSource(MediaItem.fromUri(track.url))
    }

    private fun native(direct: Boolean = false, configure: ExoPlayer.() -> Unit) {
        root.removeAllViews()
        val controls = PlayerView(this).apply {
            setShowBuffering(PlayerView.SHOW_BUFFERING_WHEN_PLAYING)
            setShowNextButton(false)
            setShowPreviousButton(false)
        }
        view = controls
        root.addView(controls, -1, -1)
        val p = ExoPlayer.Builder(this).build()
        player = p
        controls.player = p
        p.setAudioAttributes(AudioAttributes.DEFAULT, true)
        p.setHandleAudioBecomingNoisy(true)
        p.addListener(object : Player.Listener {
            private var started = false
            override fun onPlaybackStateChanged(state: Int) {
                if (p !== player) return
                if (state == Player.STATE_ENDED) {
                    save(true)
                    if (finished) finish()
                }
            }
            override fun onIsPlayingChanged(isPlaying: Boolean) {
                if (p !== player) return
                controls.keepScreenOn = isPlaying
                if (isPlaying) {
                    VideoDiagnostics.playback = Status(if (mode == "saved") Playback.SAVED else Playback.NATIVE)
                    started = true
                    beginInterval(p)
                }
                if (!isPlaying && p.playbackState == Player.STATE_READY) save(true)
            }
            override fun onPositionDiscontinuity(
                oldPosition: Player.PositionInfo, newPosition: Player.PositionInfo, reason: Int
            ) {
                if (p === player && (reason == Player.DISCONTINUITY_REASON_SEEK ||
                    reason == Player.DISCONTINUITY_REASON_SEEK_ADJUSTMENT)) beginInterval(p)
            }
            override fun onPlayerError(error: PlaybackException) {
                if (p !== player) return
                VideoDiagnostics.playback = Status(Playback.PLAYER_ERROR, error.errorCode)
                // A returned URL may fail on the first media request. Give
                // the public resolver one attempt, without restarting a video
                // that the viewer has already begun watching.
                if (direct && !started) {
                    ui.post {
                        if (p === player && !isFinishing) {
                            release()
                            start(tryDirect = false)
                        }
                    }
                } else {
                    fail(if (mode == "stream") "Stream interrupted" else "Could not play this file")
                }
            }
        })
        p.configure()
        p.prepare()
        p.play()
        ui.postDelayed(checkpoint, 5000)
        controls.requestFocus()
    }

    private fun beginInterval(p: Player) {
        val ctx = applicationContext
        val pos = p.currentPosition
        val length = p.duration.coerceAtLeast(0)
        VideoStore.io.execute {
            runCatching {
                VideoAccount.call(ctx, "begin_interval") {
                    put("id", id); put("position", pos); put("duration", length)
                }
            }
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun embed(html: String, ticket: Int) {
        val w = WebView(this)
        web = w
        w.setBackgroundColor(Color.BLACK)
        w.settings.apply {
            javaScriptEnabled = true
            allowFileAccess = false
            allowContentAccess = false
            mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
            mediaPlaybackRequiresUserGesture = false
        }
        w.webViewClient = object : WebViewClient() {
            override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean =
                request.isForMainFrame || request.url.scheme != "https"
        }
        var ready = false
        w.webChromeClient = object : WebChromeClient() {
            override fun onReceivedTitle(view: WebView, title: String?) {
                if (ticket != generation || finished || title == null || title.length >= 80) return
                if (title.startsWith("error:")) {
                    VideoDiagnostics.playback = Status(Playback.EMBED_ERROR, title.substringAfter(':').toIntOrNull())
                    fail("Embedding is unavailable for this video")
                    return
                }
                val data = runCatching { JSONArray(title) }.getOrNull() ?: return
                if (data.length() != 3) return
                val state = data.optInt(0, -2)
                val pos = data.optLong(1, -1)
                val duration = data.optLong(2, -1)
                if (state !in -1..5 || pos !in 0..604800000 || duration !in 0..604800000) return
                ready = true
                if (state == 1) VideoDiagnostics.playback = Status(Playback.EMBEDDED)
                w.keepScreenOn = state == 1
                if (state == 0) {
                    lastPosition = maxOf(lastPosition, pos)
                    lastDuration = maxOf(lastDuration, duration)
                    save(true, true)
                    finish()
                } else if ((state == 1 || state == 2) && pos > 0) {
                    lastPosition = pos
                    lastDuration = duration
                    if (state == 2) save(true)
                }
            }
        }
        root.removeAllViews()
        root.addView(w, -1, -1)
        w.loadDataWithBaseURL("https://$packageName/", html, "text/html", "UTF-8", null)
        ui.postDelayed(checkpoint, 5_000)
        ui.postDelayed({
            if (ticket == generation && !ready) {
                VideoDiagnostics.playback = Status(Playback.EMBED_TIMEOUT)
                fail("YouTube player timed out")
            }
        }, 35_000)
    }

    private fun save(immediate: Boolean, ended: Boolean = false) {
        if (finished) return
        val p = player
        val eof = ended || p?.playbackState == Player.STATE_ENDED
        if (p != null && (p.playbackState == Player.STATE_READY || eof)) {
            lastPosition = if (eof) maxOf(lastPosition, p.currentPosition) else p.currentPosition
            lastDuration = p.duration.coerceAtLeast(0)
        }
        if (!eof && (lastPosition < 1000 || lastSaved == lastPosition)) return
        if (lastPosition <= 0L) return
        val pos = lastPosition
        val duration = lastDuration
        val name = titleText
        val path = mode
        lastSaved = pos
        finished = eof
        val ctx = applicationContext
        VideoStore.io.execute {
            runCatching {
                VideoAccount.record(ctx, id, name, pos, duration, eof, path != "embed", immediate)
                if (path == "saved") store.position(id, VideoAccount.position(ctx, id))
            }.onFailure {
                if (path == "saved") runCatching { store.position(id, if (eof) 0 else pos) }
            }
        }
    }

    private fun fail(reason: String, needsAccount: Boolean = false) {
        if (isFinishing || failure != null) return
        release()
        root.removeAllViews()
        val dialog = AlertDialog.Builder(this).setTitle(reason)
            .setNegativeButton("Close") { _, _ -> finish() }
            .setPositiveButton("Retry") { _, _ -> failure = null; start() }
            .setOnCancelListener { finish() }
        if (needsAccount || mode == "embed") {
            dialog.setNeutralButton("YouTube web") { _, _ ->
                if (VideoWeb.watch(this, id, lastSaved)) finish()
                else {
                    failure = null
                    fail(reason, needsAccount)
                }
            }
        } else {
            dialog.setNeutralButton("YouTube player") { _, _ ->
                mode = "embed"
                failure = null
                start()
            }
        }
        failure = dialog.show()
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (web != null && event.action == KeyEvent.ACTION_DOWN) {
            val key = when (event.keyCode) {
                KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, KeyEvent.KEYCODE_DPAD_CENTER -> "toggle"
                KeyEvent.KEYCODE_MEDIA_PLAY -> "play"
                KeyEvent.KEYCODE_MEDIA_PAUSE -> "pause"
                KeyEvent.KEYCODE_DPAD_LEFT -> "back"
                KeyEvent.KEYCODE_DPAD_RIGHT -> "forward"
                else -> null
            }
            if (key != null) {
                web?.evaluateJavascript("remote('$key')", null)
                return true
            }
        }
        return view?.dispatchKeyEvent(event) == true || super.dispatchKeyEvent(event)
    }

    private fun release() {
        generation++
        task?.cancel(true)
        task = null
        ui.removeCallbacksAndMessages(null)
        save(true)
        view?.player = null
        val old = player
        player = null
        old?.release()
        view = null
        web?.let {
            it.stopLoading()
            root.removeView(it)
            it.destroy()
        }
        web = null
    }

    override fun onStop() {
        failure?.dismiss()
        failure = null
        if (::root.isInitialized) release()
        super.onStop()
    }
}

/** Keep separate MP4 and M4A timelines together through a seek or resume. */
@UnstableApi
internal fun videoTracks(video: MediaSource, audio: MediaSource?): MediaSource =
    if (audio == null) video else MergingMediaSource(true, true, video, audio)

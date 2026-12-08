package app.plexoffline

import android.annotation.SuppressLint
import android.app.PictureInPictureParams
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.util.Rational
import android.util.TypedValue
import android.view.GestureDetector
import android.view.Gravity
import android.view.MotionEvent
import android.view.View
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import androidx.activity.OnBackPressedCallback
import androidx.appcompat.app.AppCompatActivity
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.Format
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.MimeTypes
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.TrackSelectionOverride
import androidx.media3.common.Tracks
import androidx.media3.common.VideoSize
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DefaultDataSource
import androidx.media3.datasource.okhttp.OkHttpDataSource
import androidx.media3.exoplayer.DefaultRenderersFactory
import androidx.media3.exoplayer.ExoPlaybackException
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.mediacodec.MediaCodecRenderer
import androidx.media3.exoplayer.mediacodec.MediaCodecSelector
import androidx.media3.exoplayer.mediacodec.MediaCodecUtil
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.exoplayer.upstream.DefaultLoadErrorHandlingPolicy
import androidx.media3.session.MediaSession
import androidx.media3.ui.AspectRatioFrameLayout
import androidx.media3.ui.CaptionStyleCompat
import androidx.media3.ui.DefaultTrackNameProvider
import androidx.media3.ui.PlayerView
import androidx.media3.ui.SubtitleView
import androidx.media3.ui.TrackSelectionDialogBuilder
import java.io.File

/**
 * Full-screen Media3 (ExoPlayer) player for one core playback session. Requests arrive through
 * [PlayerBridge]; a new request while open replaces the media in place (next episode).
 *
 * Reports to the core: `loaded` once prepared, `progress` every 5 s while playing and on
 * pause/resume/seek, and exactly one `ended` per request (eof | stopped | error). Leaving the
 * player (back, closing PiP, the activity going away) is `stopped` at the current position.
 */
@UnstableApi
class PlayerActivity : AppCompatActivity() {
    companion object {
        private const val TAG = "PlexOffline"
        private const val PROGRESS_EVERY_MS = 5_000L
        private const val SEEK_STEP_MS = 10_000L
        /** After the session is over, close this much later unless a new request arrives. */
        private const val CLOSE_DELAY_MS = 800L
        /** After an `eof`, wait this long for the next episode before closing anyway. */
        private const val NEXT_WAIT_MS = 30_000L
        /** Network retries for streams before giving up (ExoPlayer backs off between them). */
        private const val STREAM_RETRIES = 12
    }

    private val ui = Handler(Looper.getMainLooper())
    private lateinit var root: FrameLayout
    private lateinit var view: PlayerView
    private lateinit var titleView: TextView
    private lateinit var topBar: LinearLayout
    private lateinit var messageView: TextView
    private lateinit var seekHint: TextView
    private var player: ExoPlayer? = null
    private var mediaSession: MediaSession? = null

    /** Decoders: hardware first; after a decoder error the software ones (see [codecSelector]). */
    private var preferSoftware = false

    private var cur: PlayRequest? = null
    private var ended = true
    private var loadedSent = false
    private var tracksChecked = false
    private var softwareRetried = false
    private var messageShown = false
    private var lastPosMs = 0L

    val sessionId: Long get() = cur?.sessionId ?: -1

    private val progressTick = object : Runnable {
        override fun run() {
            val p = player
            if (p != null && p.playWhenReady && p.playbackState != Player.STATE_ENDED) sendProgress()
            ui.postDelayed(this, PROGRESS_EVERY_MS)
        }
    }
    private val closeLater = Runnable { close() }
    private val hideMessage = Runnable { messageView.visibility = View.GONE }
    private val hideSeekHint = Runnable { seekHint.visibility = View.GONE }

    // ------------------------------------------------------------------ lifecycle

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        PlayerBridge.attach(this)
        val req = PlayerBridge.takePending()
        if (req == null) {
            // Recreated by the system without a request (e.g. after the process died).
            Log.i(TAG, "player: nothing to play")
            PlayerBridge.detach(this)
            finish()
            return
        }
        buildUi()
        createPlayer()
        enterFullscreen()
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                endWith("stopped")
                close()
            }
        })
        ui.postDelayed(progressTick, PROGRESS_EVERY_MS)
        load(req)
    }

    override fun onNewIntent(intent: android.content.Intent) {
        super.onNewIntent(intent)
        PlayerBridge.takePending()?.let { load(it) }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) enterFullscreen()
    }

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        // Android 12+ enters PiP by itself (setAutoEnterEnabled).
        if (Build.VERSION.SDK_INT < 31 && player?.isPlaying == true) enterPip()
    }

    override fun onStop() {
        super.onStop()
        // Backgrounded (not in PiP) or screen off: pause. The session stays open; the position
        // is reported.
        val screenOn = (getSystemService(POWER_SERVICE) as android.os.PowerManager).isInteractive
        if (!isInPip() || !screenOn) player?.pause()
    }

    override fun onPictureInPictureModeChanged(isInPictureInPictureMode: Boolean, newConfig: Configuration) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        view.useController = !isInPictureInPictureMode
        if (isInPictureInPictureMode) {
            view.hideController()
            topBar.visibility = View.GONE
            messageView.visibility = View.GONE
        } else if (!lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) {
            // The PiP window was dismissed.
            endWith("stopped")
            close()
        }
    }

    override fun onDestroy() {
        ui.removeCallbacksAndMessages(null)
        cur?.let {
            endWith("stopped")
            PlayerBridge.sessionClosed(it.sessionId)
        }
        PlayerBridge.detach(this)
        mediaSession?.release()
        mediaSession = null
        player?.release()
        player = null
        super.onDestroy()
    }

    private fun close() {
        cur?.let { PlayerBridge.sessionClosed(it.sessionId) }
        ui.removeCallbacks(closeLater)
        if (!isFinishing) {
            if (isInPip()) finishAndRemoveTask() else finish()
        }
    }

    /** A new item started from the app's UI while we're a PiP window: go full screen again. */
    fun bringToFront() {
        if (!isInPip()) return
        try {
            startActivity(
                android.content.Intent(this, PlayerActivity::class.java)
                    .addFlags(android.content.Intent.FLAG_ACTIVITY_REORDER_TO_FRONT)
            )
        } catch (e: Exception) {
            Log.w(TAG, "player: cannot leave PiP: $e")
        }
    }

    private fun isInPip(): Boolean = Build.VERSION.SDK_INT >= 24 && isInPictureInPictureMode

    // ------------------------------------------------------------------ requests and commands

    /** Play [req], replacing whatever plays now (that one ends as `stopped`). */
    fun load(req: PlayRequest) {
        ui.removeCallbacks(closeLater)
        if (cur != null && !ended) endWith("stopped")
        cur = req
        ended = false
        loadedSent = false
        tracksChecked = false
        softwareRetried = false
        messageShown = false
        lastPosMs = req.startMs.coerceAtLeast(0)
        titleView.text = req.title
        messageView.visibility = View.GONE
        val p = player ?: return
        applyTrackPreferences(p, req)
        p.setMediaSource(mediaSource(req), lastPosMs)
        p.prepare()
        p.playWhenReady = true
    }

    fun command(cmd: String, arg: Long) {
        val p = player
        when (cmd) {
            "stop" -> {
                endWith("stopped")
                p?.pause()
                ui.postDelayed(closeLater, CLOSE_DELAY_MS)
            }
            "close" -> if (ended) ui.postDelayed(closeLater, CLOSE_DELAY_MS)
            "pause" -> p?.pause()
            "resume" -> p?.play()
            "seek" -> p?.seekTo(arg.coerceAtLeast(0))
            else -> Log.w(TAG, "player: unknown command $cmd")
        }
    }

    // ------------------------------------------------------------------ player setup

    private val codecSelector = MediaCodecSelector { mime, secure, tunneling ->
        val infos = MediaCodecUtil.getDecoderInfos(mime, secure, tunneling)
        if (preferSoftware) infos.sortedBy { if (it.softwareOnly) 0 else 1 } else infos
    }

    private fun createPlayer() {
        val renderers = DefaultRenderersFactory(this)
            .setMediaCodecSelector(codecSelector)
            .setEnableDecoderFallback(true)
            // Extension decoders (FFmpeg audio, if bundled) for formats the device can't decode.
            .setExtensionRendererMode(DefaultRenderersFactory.EXTENSION_RENDERER_MODE_ON)
        val p = ExoPlayer.Builder(this, renderers)
            .setSeekBackIncrementMs(SEEK_STEP_MS)
            .setSeekForwardIncrementMs(SEEK_STEP_MS)
            .setAudioAttributes(
                AudioAttributes.Builder().setUsage(C.USAGE_MEDIA)
                    .setContentType(C.AUDIO_CONTENT_TYPE_MOVIE).build(),
                /* handleAudioFocus = */ true,
            )
            .setHandleAudioBecomingNoisy(true)
            .setWakeMode(C.WAKE_MODE_NETWORK)
            .build()
        p.addListener(listener)
        player = p
        view.player = p
        val s = mediaSession
        if (s == null) {
            mediaSession = try {
                MediaSession.Builder(this, p).setId("plexoffline-player-${System.nanoTime()}").build()
            } catch (e: Exception) {
                Log.w(TAG, "player: no media session: $e")
                null
            }
        } else {
            s.player = p
        }
    }

    private fun mediaSource(req: PlayRequest): MediaSource {
        val http = OkHttpDataSource.Factory(PlayerHttp.client)
            .setUserAgent("PlexOffline-Android")
            .setDefaultRequestProperties(req.headers)
        val retries = if (req.isStream) STREAM_RETRIES else 3
        val factory = DefaultMediaSourceFactory(DefaultDataSource.Factory(this, http))
            .setLoadErrorHandlingPolicy(DefaultLoadErrorHandlingPolicy(retries))
        val subs = req.subtitles.mapIndexedNotNull { i, s ->
            val mime = subtitleMime(s)
            if (mime == null) {
                Log.i(TAG, "player: skipping subtitle ${s.title} (format ${s.codec ?: "unknown"})")
                return@mapIndexedNotNull null
            }
            val uri = if (s.isRemote) Uri.parse(s.uri) else Uri.fromFile(File(s.uri))
            var flags = 0
            if (s.selected) flags = flags or C.SELECTION_FLAG_DEFAULT
            if (s.forced) flags = flags or C.SELECTION_FLAG_FORCED
            MediaItem.SubtitleConfiguration.Builder(uri)
                .setId(sidecarId(i))
                .setMimeType(mime)
                .setLanguage(s.language)
                .setLabel(s.title)
                .setSelectionFlags(flags)
                .setRoleFlags(if (s.hearingImpaired) C.ROLE_FLAG_DESCRIBES_MUSIC_AND_SOUND else 0)
                .build()
        }
        val uri = if (req.isStream) Uri.parse(req.uri) else Uri.fromFile(File(req.uri))
        val item = MediaItem.Builder()
            .setUri(uri)
            .setMediaId("${req.serverId}/${req.ratingKey}")
            .setMediaMetadata(MediaMetadata.Builder().setTitle(req.title).build())
            .setSubtitleConfigurations(subs)
            .build()
        return factory.createMediaSource(item)
    }

    private fun sidecarId(i: Int) = "plexoffline-sub-$i"

    private fun subtitleMime(s: SubtitleSpec): String? {
        val c = (s.codec ?: s.uri.substringBefore('?').substringAfterLast('.', "")).lowercase()
        return when (c) {
            "srt", "subrip" -> MimeTypes.APPLICATION_SUBRIP
            "vtt", "webvtt" -> MimeTypes.TEXT_VTT
            "ass", "ssa" -> MimeTypes.TEXT_SSA
            "ttml", "dfxp", "xml" -> MimeTypes.APPLICATION_TTML
            else -> null // image-based (PGS, VobSub) sidecars are not supported
        }
    }

    /** Language preferences of the request; subtitles/audio re-picked for every item. */
    private fun applyTrackPreferences(p: ExoPlayer, req: PlayRequest) {
        p.trackSelectionParameters = p.trackSelectionParameters.buildUpon()
            .clearOverrides()
            .setTrackTypeDisabled(C.TRACK_TYPE_TEXT, false)
            .setPreferredAudioLanguages(*req.audioLanguages.toTypedArray())
            .setPreferredTextLanguages(*req.subtitleLanguages.toTypedArray())
            .setSelectUndeterminedTextLanguage(false)
            .setIgnoredTextSelectionFlags(0)
            .build()
    }

    // ------------------------------------------------------------------ events

    private val listener = object : Player.Listener {
        override fun onPlaybackStateChanged(state: Int) {
            val p = player ?: return
            when (state) {
                Player.STATE_READY -> {
                    if (!loadedSent && cur != null && !ended) {
                        loadedSent = true
                        PlayerBridge.sendLoaded(sessionId, durationMs())
                        sendProgress()
                    }
                    if (!messageShown) {
                        messageShown = true
                        cur?.message?.let { showMessage(it, 5_000) }
                    }
                }
                Player.STATE_ENDED -> {
                    val d = durationMs()
                    endWith("eof", position = if (d > 0) d else p.currentPosition)
                    // The core autoplays the next episode (new request) or closes us.
                    showMessage("Up next…", NEXT_WAIT_MS)
                    ui.postDelayed(closeLater, NEXT_WAIT_MS)
                }
                else -> {}
            }
        }

        override fun onPlayWhenReadyChanged(playWhenReady: Boolean, reason: Int) {
            sendProgress()
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            view.keepScreenOn = isPlaying
            updatePipParams()
        }

        override fun onPositionDiscontinuity(
            oldPosition: Player.PositionInfo,
            newPosition: Player.PositionInfo,
            reason: Int,
        ) {
            if (reason == Player.DISCONTINUITY_REASON_SEEK) sendProgress()
        }

        override fun onVideoSizeChanged(videoSize: VideoSize) {
            updatePipParams()
        }

        override fun onTracksChanged(tracks: Tracks) {
            if (!tracksChecked && !tracks.isEmpty && !ended) {
                tracksChecked = true
                checkTracks(tracks)
            }
        }

        override fun onPlayerError(error: PlaybackException) {
            onError(error)
        }
    }

    /** First tracks of an item: log them, select the requested sidecar, flag unplayable ones. */
    private fun checkTracks(tracks: Tracks) {
        val p = player ?: return
        val req = cur ?: return
        for (g in tracks.groups) {
            val f = g.getTrackFormat(0)
            Log.i(
                TAG,
                "player: track type=${g.type} id=${f.id} lang=${f.language} label=${f.label} " +
                    "mime=${f.sampleMimeType} codecs=${f.codecs} supported=${g.isSupported(true)} selected=${g.isSelected}",
            )
        }
        val videos = tracks.groups.filter { it.type == C.TRACK_TYPE_VIDEO }
        if (videos.isNotEmpty() && videos.none { it.isSupported(true) }) {
            val f = videos[0].getTrackFormat(0)
            fail("This video's format can't be played on this device: ${codecName(f)}")
            return
        }
        val audios = tracks.groups.filter { it.type == C.TRACK_TYPE_AUDIO }
        if (audios.isNotEmpty() && audios.none { it.isSupported(true) }) {
            val f = audios[0].getTrackFormat(0)
            showMessage("This audio format can't be played on this device: ${codecName(f)}", 8_000)
        }
        // The core's subtitle pick (preferred language among the sidecars) wins.
        val want = req.subtitles.indexOfFirst { it.selected }
        if (want >= 0) {
            val id = sidecarId(want)
            val g = tracks.groups.firstOrNull {
                it.type == C.TRACK_TYPE_TEXT && it.getTrackFormat(0).id?.contains(id) == true
            }
            if (g != null && !g.isSelected) {
                p.trackSelectionParameters = p.trackSelectionParameters.buildUpon()
                    .setOverrideForType(TrackSelectionOverride(g.mediaTrackGroup, 0))
                    .build()
            }
        }
    }

    private fun onError(e: PlaybackException) {
        val p = player ?: return
        Log.w(TAG, "player: error ${e.errorCodeName}: ${e.message}")
        val decoder = e.errorCode in 4000..4999
        if (decoder && !softwareRetried && loadedSent) {
            // A hardware decoder failed mid-playback: retry once with software decoders first.
            softwareRetried = true
            preferSoftware = true
            val req = cur ?: return
            val pos = p.currentPosition
            val params = p.trackSelectionParameters
            Log.i(TAG, "player: retrying with software decoders at $pos ms")
            p.removeListener(listener)
            p.release()
            createPlayer()
            val np = player ?: return
            np.trackSelectionParameters = params
            np.setMediaSource(mediaSource(req), pos)
            np.prepare()
            np.playWhenReady = true
            return
        }
        val msg = if (decoder) {
            "This video's format can't be played on this device: ${errorCodec(e)}"
        } else when (e.errorCode) {
            PlaybackException.ERROR_CODE_IO_BAD_HTTP_STATUS -> "The server refused the stream (${e.cause?.message ?: e.message})"
            PlaybackException.ERROR_CODE_IO_FILE_NOT_FOUND -> "The file is missing."
            PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_FAILED,
            PlaybackException.ERROR_CODE_IO_NETWORK_CONNECTION_TIMEOUT -> "Connection to the server failed."
            PlaybackException.ERROR_CODE_IO_CLEARTEXT_NOT_PERMITTED -> "Plain HTTP to this server is not permitted."
            PlaybackException.ERROR_CODE_PARSING_CONTAINER_UNSUPPORTED,
            PlaybackException.ERROR_CODE_PARSING_CONTAINER_MALFORMED -> "The file can't be read (unsupported or damaged container)."
            else -> "${e.errorCodeName}: ${e.message}"
        }
        fail(msg)
    }

    /** Give up on the current item: `ended(error)`, tell the user; the core then closes us. */
    private fun fail(msg: String) {
        endWith("error", error = msg)
        player?.stop()
        Toast.makeText(this, msg, Toast.LENGTH_LONG).show()
        showMessage(msg, NEXT_WAIT_MS)
        ui.postDelayed(closeLater, NEXT_WAIT_MS)
    }

    private fun errorCodec(e: PlaybackException): String {
        (e as? ExoPlaybackException)?.takeIf { it.type == ExoPlaybackException.TYPE_RENDERER }
            ?.rendererFormat?.let { return codecName(it) }
        var c: Throwable? = e.cause
        while (c != null) {
            if (c is MediaCodecRenderer.DecoderInitializationException) return codecName(c.mimeType)
            c = c.cause
        }
        return "unknown codec"
    }

    private fun codecName(f: Format): String {
        val name = codecName(f.sampleMimeType)
        return if (f.codecs != null && name == f.sampleMimeType) "$name (${f.codecs})" else name
    }

    private fun codecName(mime: String?): String = when (mime) {
        MimeTypes.VIDEO_H265 -> "HEVC (H.265)"
        MimeTypes.VIDEO_H264 -> "H.264"
        MimeTypes.VIDEO_AV1 -> "AV1"
        MimeTypes.VIDEO_VP9 -> "VP9"
        MimeTypes.VIDEO_VP8 -> "VP8"
        MimeTypes.VIDEO_MPEG2 -> "MPEG-2"
        MimeTypes.VIDEO_VC1 -> "VC-1"
        MimeTypes.VIDEO_DOLBY_VISION -> "Dolby Vision"
        MimeTypes.AUDIO_AC3 -> "Dolby Digital (AC-3)"
        MimeTypes.AUDIO_E_AC3, MimeTypes.AUDIO_E_AC3_JOC -> "Dolby Digital Plus (E-AC-3)"
        MimeTypes.AUDIO_TRUEHD -> "Dolby TrueHD"
        MimeTypes.AUDIO_DTS, MimeTypes.AUDIO_DTS_HD, MimeTypes.AUDIO_DTS_EXPRESS -> "DTS"
        null -> "unknown codec"
        else -> mime
    }

    // ------------------------------------------------------------------ reporting

    private fun durationMs(): Long {
        val d = player?.duration ?: C.TIME_UNSET
        return if (d != C.TIME_UNSET && d > 0) d else (cur?.durationMs ?: 0)
    }

    private fun sendProgress() {
        val p = player ?: return
        if (cur == null || ended || !loadedSent) return
        lastPosMs = p.currentPosition
        PlayerBridge.sendProgress(sessionId, lastPosMs, durationMs(), !p.playWhenReady)
    }

    /** Send the one `ended` of the current request (no-op if already sent). */
    private fun endWith(reason: String, error: String? = null, position: Long? = null) {
        val req = cur ?: return
        if (ended) return
        ended = true
        val pos = position ?: player?.currentPosition ?: lastPosMs
        PlayerBridge.sendEnded(req.sessionId, if (loadedSent || reason == "eof") pos else -1, durationMs(), reason, error)
    }

    // ------------------------------------------------------------------ UI

    @SuppressLint("ClickableViewAccessibility")
    private fun buildUi() {
        // The screen stays on while playing: view.keepScreenOn follows isPlaying.
        if (Build.VERSION.SDK_INT >= 28) {
            window.attributes.layoutInDisplayCutoutMode =
                WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
        }
        root = FrameLayout(this).apply { setBackgroundColor(Color.BLACK) }
        view = PlayerView(this).apply {
            // Our own Audio/Subtitles pickers (top bar) name tracks by their titles; the
            // built-in subtitle button would show only the language ("English", "English").
            setShowSubtitleButton(false)
            setShowFastForwardButton(true)
            setShowRewindButton(true)
            setShowNextButton(false)
            setShowPreviousButton(false)
            setShowBuffering(PlayerView.SHOW_BUFFERING_WHEN_PLAYING)
            setKeepContentOnPlayerReset(true)
            resizeMode = AspectRatioFrameLayout.RESIZE_MODE_FIT
            controllerShowTimeoutMs = 3_500
            setControllerVisibilityListener(PlayerView.ControllerVisibilityListener { v ->
                topBar.visibility = if (isInPip()) View.GONE else v
                if (v == View.GONE) enterFullscreen()
            })
        }
        view.subtitleView?.apply {
            // Readable on any picture: white with an outline on a translucent box.
            setStyle(
                CaptionStyleCompat(
                    Color.WHITE, Color.argb(140, 0, 0, 0), Color.TRANSPARENT,
                    CaptionStyleCompat.EDGE_TYPE_OUTLINE, Color.BLACK, null,
                )
            )
            setFractionalTextSize(SubtitleView.DEFAULT_TEXT_SIZE_FRACTION * 1.2f)
            setApplyEmbeddedFontSizes(false)
            setBottomPaddingFraction(0.06f)
        }
        root.addView(view, FrameLayout.LayoutParams(-1, -1))

        val pad = dp(20)
        titleView = TextView(this).apply {
            setTextColor(Color.WHITE)
            setTextSize(TypedValue.COMPLEX_UNIT_SP, 18f)
            setShadowLayer(6f, 0f, 0f, Color.BLACK)
            maxLines = 1
            ellipsize = android.text.TextUtils.TruncateAt.END
        }
        topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(pad * 2, pad / 2, pad, pad / 2)
            visibility = View.GONE
            addView(titleView, LinearLayout.LayoutParams(0, -2, 1f))
            addView(barButton("Audio") { pickTracks(C.TRACK_TYPE_AUDIO, "Audio") })
            addView(barButton("Subtitles") { pickTracks(C.TRACK_TYPE_TEXT, "Subtitles") })
        }
        root.addView(topBar, FrameLayout.LayoutParams(-1, -2, Gravity.TOP))
        messageView = pill(18f)
        root.addView(messageView, FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.CENTER_HORIZONTAL).apply {
            topMargin = dp(56)
        })
        seekHint = pill(22f)
        root.addView(seekHint, FrameLayout.LayoutParams(-2, -2, Gravity.CENTER))
        setContentView(root)

        // Taps toggle the controls; double taps on the left/right third seek -/+10 s.
        val gestures = GestureDetector(this, object : GestureDetector.SimpleOnGestureListener() {
            override fun onDown(e: MotionEvent) = true
            override fun onSingleTapConfirmed(e: MotionEvent): Boolean {
                if (!view.useController) return false
                if (view.isControllerFullyVisible) view.hideController() else view.showController()
                return true
            }
            override fun onDoubleTap(e: MotionEvent): Boolean {
                val p = player ?: return false
                val third = view.width / 3f
                when {
                    e.x < third -> { p.seekBack(); showSeekHint("−10 s") }
                    e.x > 2 * third -> { p.seekForward(); showSeekHint("+10 s") }
                    else -> if (p.isPlaying) p.pause() else p.play()
                }
                return true
            }
        })
        view.setOnTouchListener { _, ev -> gestures.onTouchEvent(ev) }
    }

    private fun barButton(text: String, onClick: () -> Unit) = TextView(this).apply {
        this.text = text
        setTextColor(Color.WHITE)
        setTextSize(TypedValue.COMPLEX_UNIT_SP, 16f)
        setShadowLayer(6f, 0f, 0f, Color.BLACK)
        setPadding(dp(16), dp(12), dp(16), dp(12))
        isClickable = true
        isFocusable = true
        contentDescription = text
        setOnClickListener {
            view.showController()
            onClick()
        }
    }

    /** Track names: the title (Plex/the file) plus language; the default provider drops titles. */
    private val trackNames by lazy {
        val fallback = DefaultTrackNameProvider(resources)
        androidx.media3.ui.TrackNameProvider { f ->
            val base = fallback.getTrackName(f)
            val label = f.label?.trim().orEmpty()
            when {
                label.isEmpty() -> base
                label.contains(base, ignoreCase = true) || base.startsWith("Unknown") -> label
                else -> "$label · $base"
            }
        }
    }

    private fun pickTracks(type: Int, title: String) {
        val p = player ?: return
        if (p.currentTracks.groups.none { it.type == type }) {
            showMessage("No ${title.lowercase()} tracks", 2_000)
            return
        }
        TrackSelectionDialogBuilder(this, title, p, type)
            .setTrackNameProvider(trackNames)
            .setShowDisableOption(type == C.TRACK_TYPE_TEXT)
            .setAllowAdaptiveSelections(false)
            .build()
            .show()
    }

    private fun pill(sizeSp: Float) = TextView(this).apply {
        setTextColor(Color.WHITE)
        setTextSize(TypedValue.COMPLEX_UNIT_SP, sizeSp)
        setPadding(dp(18), dp(10), dp(18), dp(10))
        background = GradientDrawable().apply {
            cornerRadius = dp(20).toFloat()
            setColor(Color.argb(170, 0, 0, 0))
        }
        visibility = View.GONE
    }

    private fun showMessage(text: String, ms: Long) {
        if (isInPip()) return
        messageView.text = text
        messageView.visibility = View.VISIBLE
        ui.removeCallbacks(hideMessage)
        ui.postDelayed(hideMessage, ms)
    }

    private fun showSeekHint(text: String) {
        seekHint.text = text
        seekHint.visibility = View.VISIBLE
        ui.removeCallbacks(hideSeekHint)
        ui.postDelayed(hideSeekHint, 700)
    }

    private fun dp(v: Int) = (v * resources.displayMetrics.density).toInt()

    private fun enterFullscreen() {
        WindowCompat.setDecorFitsSystemWindows(window, false)
        WindowInsetsControllerCompat(window, window.decorView).apply {
            hide(WindowInsetsCompat.Type.systemBars())
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
    }

    // ------------------------------------------------------------------ picture-in-picture

    private fun pipSupported(): Boolean =
        packageManager.hasSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE)

    private fun pipParams(): PictureInPictureParams {
        val b = PictureInPictureParams.Builder()
        val vs = player?.videoSize
        if (vs != null && vs.width > 0 && vs.height > 0) {
            // Android accepts aspect ratios between 1:2.39 and 2.39:1.
            val w = vs.width * vs.pixelWidthHeightRatio
            val ratio = (w / vs.height).coerceIn(1 / 2.39f, 2.39f)
            b.setAspectRatio(Rational((ratio * 1000).toInt(), 1000))
        }
        if (Build.VERSION.SDK_INT >= 31) {
            b.setAutoEnterEnabled(player?.isPlaying == true)
            b.setSeamlessResizeEnabled(true)
        }
        return b.build()
    }

    private fun updatePipParams() {
        if (!pipSupported()) return
        try {
            setPictureInPictureParams(pipParams())
        } catch (e: Exception) {
            Log.w(TAG, "player: pip params: $e")
        }
    }

    private fun enterPip() {
        if (!pipSupported()) return
        try {
            enterPictureInPictureMode(pipParams())
        } catch (e: Exception) {
            Log.w(TAG, "player: cannot enter PiP: $e")
        }
    }
}

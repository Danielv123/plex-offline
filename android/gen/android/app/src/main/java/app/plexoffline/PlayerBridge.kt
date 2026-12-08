package app.plexoffline

import android.content.Context
import android.content.Intent
import android.os.Handler
import android.os.Looper
import android.util.Log
import org.json.JSONObject
import java.io.File
import java.util.concurrent.Executors

/**
 * The platform player seam on the Kotlin side (see ARCHITECTURE.md, "Player seam").
 *
 * Rust calls [play] / [command] from its own threads (through NativeBridge); both return at
 * once and hand the work to the main thread, where [PlayerActivity] (Media3/ExoPlayer) plays.
 * A play while the activity is open replaces the media in place (autoplay of the next
 * episode, or another item started from the UI), so the screen does not flicker.
 *
 * Events go back to Rust in order from one worker thread ([send]), never from the UI thread
 * and never synchronously from inside [play]: an `ended` may block there for a few seconds
 * while the core looks up the next episode.
 */
object PlayerBridge {
    private const val TAG = "PlexOffline"
    /** A started activity must pick its request up within this time, else the play fails. */
    private const val START_TIMEOUT_MS = 15_000L

    private val main = Handler(Looper.getMainLooper())
    private val events = Executors.newSingleThreadExecutor { r ->
        Thread(r, "player-events-kt").apply { isDaemon = true }
    }

    /** The open player activity (main thread only). */
    private var activity: PlayerActivity? = null
    /** A request waiting for its activity to start (main thread only). */
    private var pending: PlayRequest? = null
    private var pendingTimeout: Runnable? = null
    /**
     * Sessions whose player was closed (Back, PiP dismissed, stop, ...), newest last (main
     * thread only). The core may still be looking up the next episode of such a session when
     * the user closes the "Up next" screen; its autoplay must not reopen the player.
     */
    private val closedSessions = ArrayDeque<Long>()
    private const val CLOSED_SESSIONS_KEPT = 32

    fun unavailableReason(): String? = null

    /** Parse and start [json] (`NativePlayRequest`). null = ok, else an error for the user. */
    fun play(ctx: Context, json: String): String? {
        val req = try {
            PlayRequest.parse(json)
        } catch (e: Exception) {
            return "invalid play request: ${e.message}"
        }
        if (!req.isStream && !File(req.uri).isFile) return "The downloaded file is missing."
        Log.i(TAG, "player: play $req")
        val app = ctx.applicationContext
        main.post { deliver(app, req) }
        return null
    }

    /** "stop" | "pause" | "resume" | "seek" (arg = ms) | "close". */
    fun command(sessionId: Long, command: String, arg: Long): String? {
        main.post {
            val a = activity
            if (a != null && a.sessionId == sessionId) {
                a.command(command, arg)
            } else if (command == "stop" && pending?.sessionId == sessionId) {
                // Stopped before the activity came up.
                val p = takePending()!!
                sendEnded(p.sessionId, -1, 0, "stopped", null)
            }
        }
        return null
    }

    /** The player of [sessionId] was closed (main thread). */
    fun sessionClosed(sessionId: Long) {
        if (closedSessions.contains(sessionId)) return
        closedSessions.addLast(sessionId)
        while (closedSessions.size > CLOSED_SESSIONS_KEPT) closedSessions.removeFirst()
    }

    private fun deliver(ctx: Context, req: PlayRequest) {
        if (closedSessions.contains(req.sessionId)) {
            // Autoplay for a session the user already closed: don't reopen; end it at once.
            Log.i(TAG, "player: session ${req.sessionId} was closed; not playing the next item")
            sendEnded(req.sessionId, -1, 0, "stopped", null)
            return
        }
        val a = activity
        if (a != null && !a.isFinishing && !a.isDestroyed) {
            // Same session = the next episode (stay as we are, e.g. in PiP); another session
            // was started from the UI, so show it full screen.
            val fresh = a.sessionId != req.sessionId
            a.load(req)
            if (fresh) a.bringToFront()
            return
        }
        // A request that never reached an activity still gets its one `ended`.
        takePending()?.let { sendEnded(it.sessionId, -1, 0, "stopped", null) }
        pending = req
        val timeout = Runnable {
            if (pending === req) {
                pending = null
                Log.w(TAG, "player: activity did not start")
                sendEnded(req.sessionId, -1, 0, "error", "The player could not be opened.")
            }
        }
        pendingTimeout = timeout
        main.postDelayed(timeout, START_TIMEOUT_MS)
        try {
            ctx.startActivity(
                Intent(ctx, PlayerActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            )
        } catch (e: Exception) {
            Log.w(TAG, "player: cannot start the activity: $e")
            main.removeCallbacks(timeout)
            pending = null
            sendEnded(req.sessionId, -1, 0, "error", "The player could not be opened: ${e.message}")
        }
    }

    /** The request a newly created activity should play (main thread). */
    fun takePending(): PlayRequest? {
        pendingTimeout?.let { main.removeCallbacks(it) }
        pendingTimeout = null
        val p = pending
        pending = null
        return p
    }

    fun attach(a: PlayerActivity) {
        activity = a
    }

    fun detach(a: PlayerActivity) {
        if (activity === a) activity = null
    }

    // ------------------------------------------------------------------ events to Rust

    fun sendLoaded(sessionId: Long, durationMs: Long) =
        send(sessionId, JSONObject().put("type", "loaded").put("duration_ms", durationMs))

    fun sendProgress(sessionId: Long, positionMs: Long, durationMs: Long, paused: Boolean) =
        send(
            sessionId,
            JSONObject().put("type", "progress").put("position_ms", positionMs)
                .put("duration_ms", durationMs).put("paused", paused),
        )

    fun sendEnded(sessionId: Long, positionMs: Long, durationMs: Long, reason: String, error: String?) {
        Log.i(TAG, "player: session $sessionId ended ($reason) at $positionMs/$durationMs ms" +
            (error?.let { ": $it" } ?: ""))
        val o = JSONObject().put("type", "ended").put("position_ms", positionMs)
            .put("duration_ms", durationMs).put("reason", reason)
        if (error != null) o.put("error", error)
        send(sessionId, o)
    }

    private fun send(sessionId: Long, o: JSONObject) {
        val json = o.toString()
        events.execute {
            try {
                NativeBridge.nativeOnPlayerEvent(sessionId, json)
            } catch (e: Throwable) {
                Log.w(TAG, "player event: $e")
            }
        }
    }
}

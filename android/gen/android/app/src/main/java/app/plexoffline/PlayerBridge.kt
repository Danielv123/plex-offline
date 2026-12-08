package app.plexoffline

import android.content.Context

/**
 * Placeholder for the Media3 player (next phase). Contract (see ARCHITECTURE.md, "Player seam"):
 *
 * - play(json): parse NativePlayRequest, open a player activity for `uri` (local path or
 *   http(s) URL with `headers`), seek to `start_ms`, add `subtitles` (select the one with
 *   `selected`), prefer `audio_languages` / `subtitle_languages`; return null or an error.
 *   A later play() with the same session_id replaces the media (autoplay of the next episode).
 * - Report through NativeBridge.nativeOnPlayerEvent(sessionId, json):
 *   {"type":"loaded","duration_ms":N} once prepared;
 *   {"type":"progress","position_ms":N,"duration_ms":N,"paused":B} every few seconds while
 *   playing, after seeks and on every pause/resume;
 *   {"type":"ended","position_ms":N,"duration_ms":N,"reason":"eof"|"stopped"|"error","error":S}
 *   exactly once per play() (also after command "stop" or when the user leaves the player).
 */
object PlayerBridge {
    private const val UNAVAILABLE =
        "The Android player is not available yet. Downloads work; playback comes in a later version."

    fun unavailableReason(): String? = UNAVAILABLE

    fun play(ctx: Context, json: String): String? = UNAVAILABLE

    fun command(sessionId: Long, command: String, arg: Long): String? =
        if (command == "stop") null else UNAVAILABLE
}

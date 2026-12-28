package app.plexoffline

import android.content.ContentValues
import android.content.Context
import android.database.sqlite.SQLiteDatabase
import android.database.sqlite.SQLiteOpenHelper
import app.plexoffline.OfflineVideo.State
import java.io.File
import java.util.concurrent.Executors

/**
 * This library has no Plex item IDs or account tokens. A queued row stays
 * queued while the worker owns it, so process death leaves a resumable job.
 */
class VideoStore private constructor(ctx: Context) :
    SQLiteOpenHelper(ctx.applicationContext, "offline-videos.db", null, 1) {

    override fun onCreate(db: SQLiteDatabase) {
        db.execSQL("""
            CREATE TABLE videos(
              id TEXT PRIMARY KEY, title TEXT NOT NULL, quality TEXT NOT NULL, state TEXT NOT NULL,
              progress INTEGER NOT NULL DEFAULT 0, error TEXT NOT NULL DEFAULT '',
              position INTEGER NOT NULL DEFAULT 0)
        """.trimIndent())
    }

    override fun onUpgrade(db: SQLiteDatabase, oldVersion: Int, newVersion: Int) = Unit

    fun add(id: String, quality: VideoQuality): Boolean {
        require(VideoLink.validId(id))
        val values = ContentValues().apply {
            put("id", id)
            put("title", id)
            put("quality", quality.name)
            put("state", State.QUEUED.name)
        }
        return writableDatabase.insertWithOnConflict("videos", null, values, SQLiteDatabase.CONFLICT_IGNORE) != -1L
    }

    fun all(): List<OfflineVideo> = read(null, null, null)

    fun item(id: String): OfflineVideo? = read("id=?", arrayOf(id), "1").firstOrNull()

    fun next(): OfflineVideo? = read("state=?", arrayOf(State.QUEUED.name), "1").firstOrNull()

    private fun read(filter: String?, args: Array<String>?, limit: String?): List<OfflineVideo> =
        readableDatabase.query("videos", arrayOf("id","title","quality","state","progress","error","position"),
            filter, args, null, null, "rowid ASC", limit).use { rows ->
            buildList {
                while (rows.moveToNext()) {
                    add(OfflineVideo(rows.getString(0), rows.getString(1), VideoQuality.valueOf(rows.getString(2)),
                        State.valueOf(rows.getString(3)), rows.getInt(4), rows.getString(5), rows.getLong(6)))
                }
            }
        }

    /** A late completion can never undo a user's Pause or Remove. */
    fun transition(id: String, from: State, to: State, error: String = ""): Boolean {
        val values = ContentValues().apply {
            put("state", to.name)
            put("error", error)
            if (to == State.READY) put("progress", 100)
        }
        return writableDatabase.update("videos", values, "id=? AND state=?", arrayOf(id, from.name)) == 1
    }

    fun position(id: String, ms: Long) {
        writableDatabase.update("videos", ContentValues().apply { put("position", ms.coerceAtLeast(0)) },
            "id=? AND state=?", arrayOf(id, State.READY.name))
    }

    fun clearPositions() {
        writableDatabase.execSQL("UPDATE videos SET position=0")
    }

    fun update(id: String, progress: Int, title: String? = null) {
        writableDatabase.update("videos", ContentValues().apply {
            put("progress", progress.coerceIn(0, 99))
            if (!title.isNullOrBlank()) put("title", title.trim().take(300))
        }, "id=? AND state=?", arrayOf(id, State.QUEUED.name))
    }

    fun remove(ctx: Context, id: String) {
        if (item(id)?.state != State.REMOVING) return
        val dir = directory(ctx, id)
        // Only our own flat, per-ID directory. Refuse links and subdirectories.
        if (dir.exists()) {
            check(dir.listFiles()?.all { it.canonicalFile == it && it.isFile && it.delete() } == true && dir.delete()) {
                "Could not remove the saved video"
            }
        }
        writableDatabase.delete("videos", "id=? AND state=?", arrayOf(id, State.REMOVING.name))
    }

    companion object {
        val io = Executors.newSingleThreadExecutor { r -> Thread(r, "video-library") }
        val exports = Executors.newSingleThreadExecutor { r -> Thread(r, "video-export") }
        @Volatile private var instance: VideoStore? = null
        fun get(ctx: Context): VideoStore = instance ?: synchronized(this) {
            instance ?: VideoStore(ctx.applicationContext).also { instance = it }
        }

        fun directory(ctx: Context, id: String): File {
            require(VideoLink.validId(id))
            val base = checkNotNull(ctx.getExternalFilesDir(null)) { "App storage unavailable" }.canonicalFile
            val dir = File(File(base, "offline-videos"), id)
            check(dir.canonicalFile == dir) { "Unexpected video directory" }
            return dir
        }

        fun file(ctx: Context, id: String): File? = directory(ctx, id).listFiles()?.singleOrNull {
            it.name in setOf("video.mp4", "video.webm", "video.mkv", "video.mov") &&
                it.canonicalFile == it && it.isFile && it.length() > 0
        }
    }
}

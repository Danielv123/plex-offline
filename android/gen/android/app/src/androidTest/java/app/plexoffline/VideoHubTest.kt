package app.plexoffline

import android.app.Activity
import android.app.Application
import android.os.Bundle
import android.content.Intent
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import androidx.activity.result.ActivityResult
import androidx.lifecycle.SavedStateHandle
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import java.io.ByteArrayOutputStream
import java.util.UUID
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

@RunWith(AndroidJUnit4::class)
class VideoHubTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val app = instrumentation.targetContext
    private val id = UUID.randomUUID().toString().take(11)
    private val channel = "UC1111111111111111111111"

    @Test fun interruptedConsentReturnsToAnActionableStateAfterRecreation() {
        val options = VideoConnection.Request(devices = false, write = true, playlist = false, reporting = true)
        instrumentation.runOnMainSync {
            val saved = SavedStateHandle(mapOf("picker" to options))
            val model = VideoConnection(app.applicationContext as Application, saved)
            assertTrue(model.busy)
            model.setup()
            assertSame(VideoConnection.Waiting, model.step.value)
            model.returned(ActivityResult(Activity.RESULT_CANCELED, null))
            val failure = model.step.value as VideoConnection.Failed
            assertEquals(options, failure.request)
            assertEquals(VideoConnection.Issue.INCOMPLETE, failure.issue)
            assertFalse(model.busy)
            assertFalse(saved.contains("picker"))
            assertTrue(NativeBridge.videoDiagnostics().contains("YouTube API authorization: INCOMPLETE"))
            model.setup()
            assertSame(VideoConnection.Setup, model.step.value)
            model.acknowledge()
            model.returned(ActivityResult(Activity.RESULT_OK, Intent()))
            assertEquals(VideoConnection.Idle, model.step.value)
        }
    }

    @Test fun authorizationSeparatesSubscriptionPlaylistAndDriveAccess() {
        val base = "https://www.googleapis.com/auth/"
        fun scopes(drive: Boolean, write: Boolean) =
            VideoAccount.request(drive, write).requestedScopes.map { it.scopeUri }.toSet()
        assertEquals(setOf(base + "youtube.readonly"), scopes(false, false))
        assertEquals(setOf(base + "youtube", base + "drive.appdata"), scopes(true, true))
        assertEquals(setOf(base + "youtube"), scopes(false, true))
        assertEquals(setOf(base + "youtube.readonly", base + "drive.appdata"), scopes(true, false))
        val state = VideoAccount.call(app, "status")
        assertFalse(VideoAccount.enabled(state))
        assertEquals(0, state.getInt("queue"))
        assertFalse(state.getBoolean("remote_history"))
        assertFalse(state.getBoolean("reporting"))
        assertFalse(VideoAccount.hasReports(state))
        assertEquals(0, state.getJSONObject("progress").getInt("queued"))
        assertTrue(VideoAccount.enabled(JSONObject().put("reporting", true)))
        assertTrue(VideoAccount.hasReports(JSONObject().put("reporting", true)
            .put("progress", JSONObject().put("unconfirmed", 1))))
        for (shelf in listOf("watch_later", "liked", "history")) {
            val cached = VideoAccount.call(app, "saved_shelf") { put("shelf", shelf) }
            assertEquals(0, cached.getJSONArray("videos").length())
        }
        for (op in listOf("enable_report", "youtube_history", "sync_youtube")) {
            val error = runCatching { VideoAccount.call(app, op) { put("force", true); put("on", true) } }.exceptionOrNull()
            assertTrue(error is VideoAccount.Problem)
        }
    }

    @Test fun videoLinksOnlyOfferTheValidatedEntryPoint() {
        fun targets(path: String) = app.packageManager.queryIntentActivities(
            Intent(Intent.ACTION_VIEW, Uri.parse(path)).setPackage(app.packageName)
                .addCategory(Intent.CATEGORY_BROWSABLE), 0
        ).map { it.activityInfo.name }
        for (url in listOf(VideoLink.url(id), "https://youtu.be/$id", "https://youtube.com/shorts/$id")) {
            assertEquals(listOf(VideoEntryActivity::class.java.name), targets(url))
        }
        for (url in listOf("https://youtube.com/feed/downloads", "https://youtube.com/playlist?list=$id",
            "https://example.test/watch?v=$id")) assertTrue(targets(url).isEmpty())
        val remote = JSONObject().put("remote", true).put("position", 0).put("watched", false)
        assertEquals(1234L, VideoAccount.resume(remote, 1234L))
        assertEquals(0L, VideoAccount.resume(remote.put("watched",true), 1234L))
        assertEquals(9000L, VideoAccount.resume(remote.put("watched",false).put("position",9000), 1234L))
    }

    @Test fun progressAcrossNativeAndEmbeddedPlayback() {
        val clip = VideoAccount.clip(id, "Demo · 一")
        assertFalse(VideoAccount.call(app, "state").optBoolean("sync"))
        VideoAccount.call(app, "begin_interval") { put("id", id); put("position", 0); put("duration", 15000) }
        assertEquals(0L, VideoAccount.position(app,id))
        VideoAccount.record(app, id, "Demo · 一", 5170, 15000, false, true)
        assertEquals(5170L, VideoAccount.position(app, id))
        val local = OfflineVideo(id,"Demo",VideoQuality.HD,OfflineVideo.State.READY,100,"",0)
        assertEquals(5170L, VideoAccount.withProgress(app, listOf(local)).single().position)
        val page = VideoAccount.call(app, "page") { put("view", "continue") }.getJSONArray("videos")
        val row = (0 until page.length()).map { page.getJSONObject(it) }.first { it.getString("id") == id }
        assertEquals("Demo · 一", row.getString("title"))
        assertTrue(row.getBoolean("public"))
        val html = VideoAccount.call(app, "embed") {
            put("id", id); put("package", app.packageName); put("position", 5170)
        }.getString("html")
        assertTrue(html.contains("start: 5") && html.contains("https://" + app.packageName))
        assertFalse(html.contains("access_token"))
        VideoAccount.record(app, id, "Demo · 一", 6000, 15000, true, false)
        assertEquals(6000L, VideoAccount.position(app, id))
        VideoAccount.record(app, id, "Demo · 一", 15000, 15000, true, false)
        val saved = VideoAccount.call(app, "position") { put("id", id) }.getJSONObject("history")
        assertTrue(saved.getBoolean("watched") && saved.getBoolean("native"))
        assertTrue(VideoAccount.withProgress(app, listOf(local)).single().watched)
        assertEquals(0L, saved.getLong("position"))
        VideoAccount.call(app, "mark") { put("clip", clip); put("watched", false) }
        assertFalse(VideoAccount.call(app, "state").optBoolean("pending"))
        assertNull(NativeBridge.nativeVideoThumbnail("invalid", false))
    }

    @Test fun historyDocumentIsLocalAndDoesNotInventProgress() {
        assertTrue(NativeBridge.ensureCore(app))
        val file = java.io.File.createTempFile("history", ".json", app.cacheDir)
        fun read() = ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY).use { doc ->
            NativeBridge.nativeVideoHistory(doc.fd).also { assertTrue(doc.fileDescriptor.valid()) }
        }
        try {
            file.writeText("""[{"header":"YouTube","title":"Watched Native test","titleUrl":"https://youtu.be/$id","time":"2025-12-20T12:00:00Z"}]""")
            assertEquals(1, read())
            assertEquals(0, read())
            assertEquals(0, VideoTakeout.history(app, Uri.fromFile(file)))
            val (reader, writer) = ParcelFileDescriptor.createPipe()
            ParcelFileDescriptor.AutoCloseOutputStream(writer).use { it.write(file.readBytes()) }
            assertEquals(0, VideoTakeout.readHistory(app, reader))
            val state = VideoAccount.call(app, "position") { put("id", id) }.getJSONObject("history")
            assertTrue(state.getLong("seen") > 0)
            assertFalse(state.getBoolean("watched"))
            assertFalse(state.getBoolean("native"))
            assertEquals(0L, state.getLong("position"))
            assertEquals(9200L, VideoAccount.position(app, id, 9200L))
            file.writeText("not an export")
            assertEquals(-1, read())
            VideoAccount.call(app, "mark") { put("clip", VideoAccount.clip(id, "Native test")); put("watched", false) }
            assertEquals(0L, VideoAccount.position(app, id, 9200L))
        } finally {
            file.delete()
        }
    }

    @Test fun takeoutAddsOnlyNewValidChannels() {
        val local = "UC" + UUID.randomUUID().toString().take(22)
        val csv = "Channel Id,Channel Url,Channel Title\r\n$local,ignored,\"Teknikk, idé og DIY\"\r\n"
        fun add(s: String) = VideoAccount.call(app, "import") { put("csv", s) }.getInt("added")
        try {
            assertEquals(1, add(csv))
            assertEquals(0, add(csv))
            val list = VideoAccount.call(app, "state").getJSONArray("channels")
            val imported = (0 until list.length()).map { list.getJSONObject(it) }.single { it.getString("id") == local }
            assertTrue(imported.getBoolean("local"))
            assertEquals("Teknikk, idé og DIY", imported.getString("name"))
            assertFalse(VideoAccount.call(app, "status").has("channels"))
            val error = runCatching { add("unrelated,data") }.exceptionOrNull()
            assertTrue(error is VideoAccount.Problem && error.reason.contains("No YouTube channels"))
        } finally {
            VideoAccount.call(app, "follow") { put("id", local); put("name", ""); put("on", false) }
        }
    }

    @Test fun takeoutZipFeedsOnlyTheChosenComponentToTheNativeLibrary() {
        val local = "UC" + UUID.randomUUID().toString().take(22)
        val archive = ByteArrayOutputStream()
        ZipOutputStream(archive).use { zip ->
            zip.putNextEntry(ZipEntry("Takeout/subscriptions/subscriptions.csv"))
            zip.write("$local,ignored,Example".toByteArray())
            zip.closeEntry()
            zip.putNextEntry(ZipEntry("Takeout/history/watch-history.json"))
            zip.write("""[{"header":"YouTube","title":"Watched Sample","titleUrl":"https://youtu.be/$id","time":"2025-12-20T12:00:00Z"}]""".toByteArray())
            zip.closeEntry()
        }
        val file = java.io.File.createTempFile("takeout-fixture", ".zip", app.cacheDir)
        fun channelPresent(): Boolean {
            val channels = VideoAccount.call(app, "state").getJSONArray("channels")
            return (0 until channels.length()).any { channels.getJSONObject(it).getString("id") == local }
        }
        try {
            file.writeBytes(archive.toByteArray())
            val uri = Uri.fromFile(file)
            assertEquals(1, VideoTakeout.history(app, uri))
            assertFalse(channelPresent())
            assertEquals(1, VideoTakeout.subscriptions(app, uri))
            assertTrue(channelPresent())
            assertEquals(0, VideoTakeout.subscriptions(app, uri))
            assertEquals(0, VideoTakeout.history(app, uri))
            val entry = VideoAccount.call(app, "position") { put("id", id) }.getJSONObject("history")
            assertFalse(entry.getBoolean("watched"))
            assertEquals(0L, entry.getLong("position"))
        } finally {
            file.delete()
            VideoAccount.call(app, "follow") { put("id", local); put("name", ""); put("on", false) }
        }
    }

    @Test fun followAndSearchMetadata() {
        val clip = VideoAccount.clip(id, "Native test")
            .put("channel", channel).put("author", "Local studio")
        val page = VideoAccount.call(app, "search") { put("videos", JSONArray().put(clip)) }
        val video = HubVideo.parse(page.getJSONArray("videos").getJSONObject(0), false)
        assertEquals("Local studio", video.author)
        assertTrue(video.public)
        fun setFollow(on: Boolean) {
            VideoAccount.call(app, "follow") { put("id", channel); put("name", "Local studio"); put("on", on) }
        }
        setFollow(true)
        try {
            val channels = VideoAccount.call(app, "state").getJSONArray("channels")
            assertTrue((0 until channels.length()).any { channels.getJSONObject(it).getString("id") == channel })
        } finally {
            setFollow(false)
        }
        assertTrue(PublicVideo.validCdn("https://media.googlevideo.com/videoplayback"))
        for (url in listOf("http://media.googlevideo.com/x", "https://googlevideo.com.evil.invalid/",
            "file:///tmp/a", "https://localhost", "https://abc@media.googlevideo.com/x")) {
            assertFalse(PublicVideo.validCdn(url))
        }
    }

    /** Optional metadata-only lookup. The resolver never opens the CDN URL. */
    @Test fun publicLookupWhenRequested() {
        if (InstrumentationRegistry.getArguments().getString("publicLookup") != "true") return
        val time = SystemClock.elapsedRealtime()
        val hits = PublicVideo.search(app, "Google for Developers Android")
        assertTrue(hits.length() > 0)
        assertTrue((0 until hits.length()).any { hits.getJSONObject(it).getString("channel").length == 24 })
        val related = VideoAccount.call(app,"related") { put("id", hits.getJSONObject(0).getString("id")) }
        assertTrue(related.getJSONArray("videos").length()>0)
        val searchEnd = SystemClock.elapsedRealtime()
        instrumentation.sendStatus(2, Bundle().apply { putLong("searchMs", searchEnd - time) })
        check(NativeBridge.ensureCore(app))
        val thumb = NativeBridge.nativeVideoThumbnail(hits.getJSONObject(0).getString("id"), true)
        assertTrue(thumb != null && thumb.size in 1..512*1024)
        val stream = PublicVideo.resolve(app,"DTi8wZ1a1TA", VideoQuality.SD)
        assertTrue(PublicVideo.validCdn(stream.video.url))
        stream.audio?.let { assertTrue(PublicVideo.validCdn(it.url)) }
        instrumentation.sendStatus(2, Bundle().apply { putLong("lookupMs", SystemClock.elapsedRealtime() - searchEnd) })
    }
}

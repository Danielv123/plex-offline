package app.plexoffline

import android.media.MediaMetadataRetriever
import android.os.Bundle
import android.os.SystemClock
import android.system.Os
import android.system.OsConstants
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import app.plexoffline.OfflineVideo.State
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.net.InetAddress
import java.net.ServerSocket
import java.net.SocketException
import java.util.UUID
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference
import kotlin.concurrent.thread

/** Exercise the APK's actual Python, yt-dlp, and FFmpeg entirely on loopback.
 * The two test assets are a 15 s FFmpeg testsrc pattern and anullsrc silence. */
@RunWith(AndroidJUnit4::class)
class VideoRuntimeTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val app = instrumentation.targetContext
    private val store = VideoStore.get(app)
    private val id = UUID.randomUUID().toString().take(11)

    private fun discard() {
        val row = store.item(id) ?: return
        store.transition(id, row.state, State.REMOVING)
        store.remove(app, id)
    }

    @Test fun queueStateAndSafeRemoval() {
        assertTrue(store.add(id, VideoQuality.SD))
        try {
            assertFalse(store.add(id, VideoQuality.HD))
            assertEquals(VideoQuality.SD, store.item(id)?.quality)
            val dir = VideoStore.directory(app, id)
            assertTrue(dir.mkdirs())
            File(dir, "video.mp4.part").writeText("partial")
            assertNull(VideoStore.file(app, id))
            store.update(id, 17, "Test")
            assertTrue(store.transition(id, State.QUEUED, State.PAUSED))
            assertFalse(store.transition(id, State.QUEUED, State.READY))
            store.update(id, 61)
            assertEquals(17, store.item(id)?.progress)
            assertTrue(store.transition(id, State.PAUSED, State.QUEUED))
            assertTrue(store.transition(id, State.QUEUED, State.REMOVING))
            assertFalse(store.transition(id, State.QUEUED, State.READY))
            store.remove(app, id)
            assertFalse(dir.exists())
            assertNull(store.item(id))
        } finally {
            discard()
        }
    }

    @Test fun bundledRuntimeResumesAndMerges() {
        val pageSize = Os.sysconf(OsConstants._SC_PAGESIZE)
        instrumentation.sendStatus(2, Bundle().apply { putLong("pageSize", pageSize) })
        InstrumentationRegistry.getArguments().getString("requirePageSize")?.let {
            assertEquals("Unexpected device page size", it.toLong(), pageSize)
        }
        VideoDownload.initialize(app)
        val version = YoutubeDL.execute(YoutubeDLRequest(emptyList()).addOption("--version")).out.trim()
        assertEquals(BuildConfig.YT_DLP_VERSION, version)
        val video = instrumentation.context.assets.open("pattern.mp4").use { it.readBytes() }
        val audio = instrumentation.context.assets.open("silence.m4a").use { it.readBytes() }
        val firstBlock = CountDownLatch(1)
        val releaseFirst = CountDownLatch(1)
        val resumed = AtomicInteger(-1)
        val socket = ServerSocket(0, 4, InetAddress.getByName("127.0.0.1"))
        val server = thread(isDaemon = true) {
            try {
                while (!socket.isClosed) socket.accept().use { client ->
                    client.soTimeout = 5000
                    val reader = client.getInputStream().bufferedReader()
                    val first = reader.readLine() ?: return@use
                    val headers = generateSequence { reader.readLine()?.takeIf { it.isNotEmpty() } }.toList()
                    val isVideo = first.contains("/pattern.mp4 ")
                    val bytes = if (isVideo) video else audio
                    val range = headers.firstNotNullOfOrNull {
                        Regex("Range: bytes=(\\d+)-", RegexOption.IGNORE_CASE).find(it)?.groupValues?.get(1)?.toInt()
                    }
                    val start = range ?: 0
                    val type = if (isVideo) "video/mp4" else "audio/mp4"
                    val status = if (range == null) "200 OK" else
                        "206 Partial Content\r\nContent-Range: bytes $start-" + (bytes.size - 1) + "/" + bytes.size
                    val response = "HTTP/1.1 $status\r\nConnection: close\r\nContent-Type: $type\r\n" +
                        "Accept-Ranges: bytes\r\nContent-Length: " + (bytes.size - start) + "\r\n\r\n"
                    val stream = client.getOutputStream()
                    stream.write(response.toByteArray())
                    if (first.startsWith("HEAD ")) return@use
                    if (isVideo && firstBlock.count > 0) {
                        // Leave the first transfer in flight until the worker is interrupted.
                        stream.write(bytes, 0, 18 * 1024)
                        stream.flush()
                        firstBlock.countDown()
                        releaseFirst.await(20, TimeUnit.SECONDS)
                    } else {
                        if (isVideo) resumed.set(start)
                        stream.write(bytes, start, bytes.size - start)
                    }
                }
            } catch (e: SocketException) {
                if (!socket.isClosed) throw e
            }
        }
        val info = File(app.cacheDir, "$id.info.json")
        var keep = false
        try {
            assertTrue(store.add(id, VideoQuality.HD))
            val dir = VideoStore.directory(app, id)
            assertTrue(dir.mkdirs())
            val base = "http://127.0.0.1:" + socket.localPort
            info.writeText("""
                {"id":"$id","title":"Offline test pattern","extractor":"fixture","extractor_key":"Fixture",
                 "webpage_url":"$base/","is_live":false,"live_status":"not_live","duration":15,
                 "formats":[
                   {"format_id":"v","ext":"mp4","vcodec":"avc1","acodec":"none","width":192,"height":108,
                    "url":"$base/pattern.mp4","filesize":${video.size}},
                   {"format_id":"a","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":32,
                    "url":"$base/silence.m4a","filesize":${audio.size}}]}
            """.trimIndent())
            // Use production flags and paths. Only this test replaces the input URL.
            val args = VideoDownload.request(checkNotNull(store.item(id)), dir).buildCommand()
            assertEquals(VideoLink.url(id), args.last())
            fun request() = YoutubeDLRequest(emptyList()).addCommands(args.dropLast(1))
                .addOption("--load-info-json", info.absolutePath).addOption("--verbose")
            val partial = File(dir, "video.fv.mp4.part")
            val stopped = AtomicReference<Throwable?>()
            val worker = thread(isDaemon = true) {
                stopped.set(runCatching { YoutubeDL.execute(request(), "fixture-$id", false) }.exceptionOrNull())
            }
            try {
                assertTrue("No fixture request", firstBlock.await(20, TimeUnit.SECONDS))
                val until = SystemClock.elapsedRealtime() + 5000
                while (partial.length() < 8192 && SystemClock.elapsedRealtime() < until) Thread.sleep(30)
                assertTrue(store.transition(id, State.QUEUED, State.PAUSED))
                assertNull(VideoStore.file(app, id))
            } finally {
                worker.interrupt()
                worker.join(5000)
                releaseFirst.countDown()
            }
            assertTrue("Expected interruption, got ${stopped.get()}", stopped.get() is InterruptedException)
            val prefix = partial.readBytes()
            assertTrue(prefix.size in 1 until video.size)
            assertArrayEquals(video.copyOf(prefix.size), prefix)
            assertTrue(store.transition(id, State.PAUSED, State.QUEUED))
            val reports = java.util.concurrent.CopyOnWriteArrayList<VideoDownload.Transfer>()
            val result = YoutubeDL.execute(request(), "fixture-$id", false) { _, _, line ->
                VideoDownload.transfer(line)?.let { reports.add(it) }
            }
            val runtimes = result.err.lineSequence().firstOrNull { "JS runtimes:" in it }.orEmpty()
            assertTrue("Expected a supported QuickJS runtime, got $runtimes",
                "quickjs" in runtimes && "unsupported" !in runtimes && "unknown" !in runtimes)
            assertTrue(result.out, result.out.contains("po-title:\"Offline test pattern\""))
            assertTrue(result.out, reports.any { it.percent != null && it.part == "Video" })
            assertTrue(result.out, reports.any { it.percent != null && it.part == "Audio" })
            assertEquals("yt-dlp did not request the missing range", prefix.size, resumed.get())
            instrumentation.sendStatus(2, Bundle().apply {
                putInt("resumedAtByte", resumed.get())
                putString("javascript", runtimes.substringAfter("JS runtimes: "))
            })
            val file = checkNotNull(VideoStore.file(app, id))
            val metadata = MediaMetadataRetriever()
            try {
                metadata.setDataSource(file.absolutePath)
                assertEquals("yes", metadata.extractMetadata(MediaMetadataRetriever.METADATA_KEY_HAS_AUDIO))
                assertEquals("yes", metadata.extractMetadata(MediaMetadataRetriever.METADATA_KEY_HAS_VIDEO))
                assertEquals("192", metadata.extractMetadata(MediaMetadataRetriever.METADATA_KEY_VIDEO_WIDTH))
            } finally {
                metadata.release()
            }
            store.update(id, 99, "Offline test pattern")
            assertTrue(store.transition(id, State.QUEUED, State.READY))
            store.position(id, 5000)
            assertEquals(5000L, store.item(id)?.position)
            store.position(id, 0)
            keep = InstrumentationRegistry.getArguments().getString("keepFixture") == "true"
        } finally {
            releaseFirst.countDown()
            socket.close()
            server.join(2000)
            info.delete()
            if (!keep) discard()
        }
    }
}

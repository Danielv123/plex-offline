package app.plexoffline

import android.net.Uri
import android.os.Bundle
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DefaultDataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

@RunWith(AndroidJUnit4::class)
@UnstableApi
class VideoPlayerTest {
    private val runner = InstrumentationRegistry.getInstrumentation()
    private val app = runner.targetContext

    /** Exercise real yt-dlp format selection with local metadata and no media requests. */
    @Test fun progressiveAndSeparateTracksObserveQualityAndValidateBothHosts() {
        val id = "v12345678_A"
        VideoDownload.initialize(app, merging = false)
        val info = File.createTempFile("tracks", ".info.json", app.cacheDir)
        try {
            info.writeText("""
                {"id":"$id","title":"Test","extractor":"fixture","extractor_key":"Fixture","is_live":false,
                 "webpage_url":"https://example.invalid/","live_status":"not_live","duration":15,
                 "formats":[
                   {"format_id":"b","ext":"mp4","vcodec":"avc1","acodec":"mp4a.40.2","height":360,
                    "url":"https://example.invalid/combined.mp4"},
                   {"format_id":"v","ext":"mp4","vcodec":"avc1","acodec":"none","height":720,
                    "url":"https://example.invalid/video.mp4"},
                   {"format_id":"a","ext":"m4a","vcodec":"none","acodec":"mp4a.40.2","abr":96,
                    "url":"https://example.invalid/audio.m4a"}]}
            """.trimIndent())
            fun select(quality: VideoQuality): JSONObject {
                val args = PublicVideo.streamRequest(id, quality).buildCommand()
                assertEquals(VideoLink.url(id), args.last())
                assertTrue("--skip-download" in args)
                val request = YoutubeDLRequest(emptyList()).addCommands(args.dropLast(1))
                    .addOption("--no-check-formats").addOption("--simulate")
                    .addOption("--load-info-json", info.absolutePath)
                val result = YoutubeDL.execute(request).out.trim()
                return JSONObject(result)
            }
            val sd = select(VideoQuality.SD)
            assertTrue(sd.getString("url").endsWith("/combined.mp4"))
            assertTrue(runCatching { PublicVideo.parseStream(id, sd) }.isFailure)
            sd.put("url","https://demo.googlevideo.com/combined.mp4")
            assertNull(PublicVideo.parseStream(id,sd).audio)
            val hd = select(VideoQuality.HD)
            val tracks = hd.getJSONArray("requested_formats")
            assertEquals(2, tracks.length())
            tracks.getJSONObject(0).put("url","https://demo.googlevideo.com/video.mp4")
            assertTrue(runCatching { PublicVideo.parseStream(id,hd) }.isFailure)
            val audio = tracks.getJSONObject(1).put("url","https://demo.googlevideo.com/audio.m4a")
            assertNotNull(PublicVideo.parseStream(id,hd).audio)
            audio.put("has_drm", true)
            assertTrue(runCatching { PublicVideo.parseStream(id,hd) }.isFailure)
        } finally {
            info.delete()
        }
    }

    /** Media3 reads a silent M4A and an independent test pattern on the same timeline. */
    @Test fun separateLocalTracksResumeSeekAndEndTogether() {
        val dir = File.createTempFile("player", ".local", app.cacheDir)
        assertTrue(dir.delete() && dir.mkdir())
        val results = AtomicReference<String?>()
        val done = CountDownLatch(1)
        var player: ExoPlayer? = null
        try {
            for (asset in listOf("pattern.mp4","silence.m4a")) {
                runner.context.assets.open(asset).use { input -> File(dir,asset).outputStream().use { input.copyTo(it) } }
            }
            runner.runOnMainSync {
                val p = ExoPlayer.Builder(app).build()
                player = p
                p.volume = 0f
                val source = ProgressiveMediaSource.Factory(DefaultDataSource.Factory(app))
                fun track(name: String) = source.createMediaSource(MediaItem.fromUri(Uri.fromFile(File(dir, name))))
                var sought = false
                p.addListener(object : Player.Listener {
                    override fun onPlayerError(error: PlaybackException) {
                        results.set(error.errorCodeName)
                        done.countDown()
                    }
                    override fun onPlaybackStateChanged(state: Int) {
                        if (state == Player.STATE_READY && !sought) {
                            val audio = p.currentTracks.isTypeSelected(C.TRACK_TYPE_AUDIO)
                            val video = p.currentTracks.isTypeSelected(C.TRACK_TYPE_VIDEO)
                            if (!audio || !video || p.currentPosition !in 4800L..5200L || p.duration !in 14500L..15500L) {
                                results.set("audio=$audio video=$video position=${p.currentPosition} duration=${p.duration}")
                                done.countDown()
                                return
                            }
                            sought = true
                            p.seekTo(13_000L)
                            p.play()
                        } else if (state == Player.STATE_ENDED) {
                            if (!sought || p.currentPosition < 14500L) results.set("Early end of playback")
                            runner.sendStatus(2, Bundle().apply { putLong("mergedPlaybackMs", p.currentPosition) })
                            done.countDown()
                        }
                    }
                })
                p.setMediaSource(videoTracks(track("pattern.mp4"),track("silence.m4a")), 5000)
                p.prepare()
            }
            assertTrue("Playback timed out", done.await(30, TimeUnit.SECONDS))
            assertNull(results.get())
        } finally {
            runner.runOnMainSync { player?.release() }
            File(dir,"pattern.mp4").delete()
            File(dir,"silence.m4a").delete()
            dir.delete()
        }
    }
}

package app.plexoffline

import org.junit.Assert.*
import org.junit.Test
import java.io.File

class VideoLinkTest {
    private val id = "-A1_b2C3d4E"
    private val video = OfflineVideo(id, "../Example: #1? \"test\" /", VideoQuality.HD,
        OfflineVideo.State.QUEUED, 0, "", 0)

    @Test fun parsesOnlySingleVideoIds() {
        listOf(
            "https://www.youtube.com/watch?v=$id&list=playlist&t=12",
            "https://m.youtube.com/watch?feature=share&v=$id",
            "https://music.youtube.com/watch?v=$id&list=radio",
            "http://youtube.com/shorts/$id?si=tracking",
            " https://youtu.be/$id#test ",
            "https://youtube.com/live/$id", "https://youtube.com/embed/$id"
        ).forEach { assertEquals(it, id, VideoLink.parse(it)) }
        assertEquals(id, VideoLink.shared("Watch this\nhttps://youtu.be/$id?si=example"))
        assertEquals("https://www.youtube.com/watch?v=$id", VideoLink.url(id))
    }

    @Test fun rejectsAmbiguousOrNonVideoInput() {
        listOf(
            "", "--help", "https://youtube.com.evil.test/watch?v=$id", "file:///watch?v=$id",
            "https://youtu.be/$id/more", "https://youtu.be/$id%2F", "https://youtu.be:443/$id",
            "https://user@youtube.com/watch?v=$id", "https://example.org@youtu.be/$id",
            "https://youtube.com/watch?v=$id&v=$id", "https://youtube.com/watch?v=short",
            "https://youtube.com/playlist?list=$id", "https://youtube.com/watch?list=$id",
            "https://youtube.com/watch?v=$id\n-o file", "https://youtu.be/$id?x=" + "a".repeat(4100)
        ).forEach { assertNull(it, VideoLink.parse(it)) }
        assertNull(VideoLink.shared("https://youtu.be/$id https://youtu.be/$id"))
        assertThrows(IllegalArgumentException::class.java) { VideoLink.url("../bad") }
    }

    @Test fun browserResumeUsesOnlyAValidatedIdAndWholeSeconds() {
        for (position in listOf(-1L, 0L, 999L)) {
            assertEquals(VideoLink.url(id), VideoLink.resumeUrl(id, position))
        }
        assertEquals("https://www.youtube.com/watch?v=$id&t=72s", VideoLink.resumeUrl(id, 72_999))
        assertEquals(id, VideoLink.parse(VideoLink.resumeUrl(id, 3_600_001)))
        assertThrows(IllegalArgumentException::class.java) { VideoLink.resumeUrl("$id&list=WL", 2000) }
    }

    @Test fun accountPagesUseFixedYouTubeWebDestinations() {
        assertEquals(listOf(
            "https://www.youtube.com/signin?next=%2Ffeed%2Fsubscriptions",
            "https://www.youtube.com/",
            "https://www.youtube.com/feed/subscriptions",
            "https://www.youtube.com/feed/history",
            "https://www.youtube.com/playlist?list=WL",
            "https://www.youtube.com/playlist?list=LL"
        ), VideoWeb.Page.entries.map { it.url })
        VideoWeb.Page.entries.forEach { assertNull(VideoLink.parse(it.url)) }
    }

    @Test fun requestUsesOneCanonicalUrlAndFixedPaths() {
        val dir = File("saved")
        val r = VideoDownload.request(video, dir)
        assertEquals(VideoLink.url(id), r.buildCommand().last())
        assertEquals(File(dir, "video.%(ext)s").absolutePath, r.getOption("--output"))
        assertEquals("bv[height<=720]+ba/b[height<=720]", r.getOption("--format"))
        assertEquals("bv+ba/b", VideoQuality.ORIGINAL.format())
        assertFalse(r.hasOption("--limit-rate"))
        assertEquals("327680", VideoDownload.request(video, dir, 320).getOption("--limit-rate"))
        listOf("--ignore-config", "--no-playlist", "--part", "--continue",
            "--no-plugin-dirs", "--no-remote-components").forEach { assertTrue(it, r.hasOption(it)) }
        assertFalse(r.hasOption("--cookies"))
        assertFalse(r.buildCommand().contains(video.title))
    }

    @Test fun progressOnlyMarksReadyAfterSuccessfulMerge() {
        assertEquals(VideoDownload.Transfer(17, "Video", 320, 317L),
            VideoDownload.transfer("po-progress: 17.6%|327680.9|317|avc1|none"))
        assertEquals(VideoDownload.Transfer(99, "Audio", null, null),
            VideoDownload.transfer("po-progress:100%|NA|NA|none|aac"))
        assertEquals(VideoDownload.Transfer(null, "Saving", 128, null),
            VideoDownload.transfer("po-progress:Unknown %|131072|NA|avc1|aac"))
        listOf("po-title:100%", "po-progress: NaN", "po-progress:-1%", "po-progress:101%", "[99%]")
            .forEach { assertNull(it, VideoDownload.transfer(it)?.percent) }
    }

    @Test fun extractorErrorsNeverExposeMediaUrls() {
        val reason = "Sign in at https://example.org/?private=abc"
        assertEquals("Requires YouTube sign-in",
            VideoDownload.failure(com.yausername.youtubedl_android.YoutubeDLException(reason)))
        assertEquals("Video unavailable or transfer failed", VideoDownload.failure(Exception(reason)))
    }

    @Test fun portableFileNameKeepsIdAndExtension() {
        assertEquals("Example #1 test [$id].mp4", VideoLink.exportName(video, "mp4"))
        assertEquals("[$id].webm", VideoLink.exportName(video.copy(title = id), "webm"))
        assertThrows(IllegalArgumentException::class.java) { VideoLink.exportName(video, "../bad") }
    }
}

package app.plexoffline

import app.plexoffline.VideoTakeout.Part
import org.junit.Assert.*
import org.junit.Test
import java.io.ByteArrayOutputStream
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

class VideoTakeoutTest {
    private fun zip(vararg files: Pair<String, ByteArray>): ByteArray {
        val output = ByteArrayOutputStream()
        ZipOutputStream(output).use { zip ->
            for ((name, bytes) in files) {
                zip.putNextEntry(ZipEntry(name))
                zip.write(bytes)
                zip.closeEntry()
            }
        }
        return output.toByteArray()
    }

    private fun read(bytes: ByteArray, part: Part): ByteArray {
        val result = ByteArrayOutputStream()
        bytes.inputStream().buffered().use { input ->
            VideoTakeout.read(input, part) { data, n -> result.write(data, 0, n) }
        }
        return result.toByteArray()
    }

    @Test fun picksOnlyTheRequestedComponentAndPreservesPlainCsv() {
        val csv = "Channel Id,Channel Url,Channel Title\r\nUC1111111111111111111111,,Teknikk og idé".toByteArray()
        val history = """[{"header":"YouTube","title":"Watched Test"}]""".toByteArray()
        val root = "Takeout/YouTube and YouTube Music"
        val archive = zip("archive_browser.html" to ByteArray(32000),
            "$root/subscriptions/other-subscriptions.csv" to "wrong".toByteArray(),
            "$root/subscriptions/subscriptions.csv" to csv, "$root/history/watch-history.json" to history)
        assertArrayEquals(csv, read(csv, Part.CHANNELS))
        assertArrayEquals(csv, read(archive, Part.CHANNELS))
        assertArrayEquals(history, read(archive, Part.HISTORY))
    }

    @Test fun rejectsMissingComponentsAndOversizeInflatedInput() {
        val html = zip("history/watch-history.html" to byteArrayOf(1))
        assertThrows(VideoAccount.Problem::class.java) { read(html, Part.HISTORY) }
        val large = ByteArray(Part.CHANNELS.limit + 1)
        assertThrows(VideoAccount.Problem::class.java) { read(large, Part.CHANNELS) }
        assertThrows(VideoAccount.Problem::class.java) {
            read(zip("subscriptions.csv" to large), Part.CHANNELS)
        }
    }
}

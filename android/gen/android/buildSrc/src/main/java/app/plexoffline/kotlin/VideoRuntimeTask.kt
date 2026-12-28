import java.net.URI
import java.security.MessageDigest
import org.gradle.api.DefaultTask
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.provider.Property
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.TaskAction

internal fun verifiedDownload(url: String, sha256: String): ByteArray {
    val connection = URI.create(url).toURL().openConnection().apply {
        connectTimeout = 30_000
        readTimeout = 60_000
    }
    val bytes = connection.getInputStream().use { it.readNBytes(16 * 1024 * 1024) }
    val digest = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }
    check(digest == sha256) { "Checksum mismatch for $url" }
    return bytes
}

/** Overlay the wrapper's old raw resource at build time. No code updates on the device. */
abstract class VideoRuntimeTask : DefaultTask() {
    @get:Input abstract val version: Property<String>
    @get:Input abstract val sha256: Property<String>
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun fetch() {
        val release = version.get()
        val url = "https://github.com/yt-dlp/yt-dlp/releases/download/$release/yt-dlp"
        val bytes = verifiedDownload(url, sha256.get())
        val target = outputDir.file("raw/ytdlp").get().asFile
        target.parentFile.mkdirs()
        target.writeBytes(bytes)
    }
}

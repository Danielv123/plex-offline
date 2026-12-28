import java.io.File
import javax.inject.Inject
import org.apache.commons.compress.archivers.zip.ZipArchiveEntry
import org.apache.commons.compress.archivers.zip.ZipArchiveOutputStream
import org.apache.commons.compress.archivers.zip.ZipFile
import org.gradle.api.DefaultTask
import org.gradle.api.file.ArchiveOperations
import org.gradle.api.file.ConfigurableFileCollection
import org.gradle.api.file.FileSystemOperations
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.Property
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.InputFiles
import org.gradle.api.tasks.OutputFile
import org.gradle.api.tasks.TaskAction
import org.gradle.process.ExecOperations

/**
 * youtubedl-android 0.18.1 ships a nested FFmpeg archive. Its WebP libraries
 * still require 4 KiB pages, even on arm64. Rebuild just those libraries
 * with the same NDK as the app. Preserve the other libraries and symlinks.
 */
abstract class FfmpegRuntimeTask @Inject constructor(
    private val archives: ArchiveOperations,
    private val files: FileSystemOperations,
    private val processes: ExecOperations,
) : DefaultTask() {
    @get:InputFiles abstract val upstream: ConfigurableFileCollection
    @get:Input abstract val ndkHome: Property<String>
    @get:OutputFile abstract val outputAar: RegularFileProperty

    private fun rebuildWebP() {
        val src = File(temporaryDir, "libwebp-1.6.0.tar.gz")
        src.writeBytes(verifiedDownload(
            "https://storage.googleapis.com/downloads.webmproject.org/releases/webp/libwebp-1.6.0.tar.gz",
            "e4ab7009bf0629fd11982d4c2aa83964cf244cffba7347ecd39019a9e38c4564",
        ))
        files.copy {
            from(archives.tarTree(archives.gzip(src)))
            into(temporaryDir)
        }
        val tool = if (File.separatorChar == '\\') "ndk-build.cmd" else "ndk-build"
        processes.exec {
            workingDir(temporaryDir)
            commandLine(File(ndkHome.get(), tool).absolutePath,
                "NDK_PROJECT_PATH=null", "APP_BUILD_SCRIPT=libwebp-1.6.0/Android.mk",
                "NDK_OUT=obj", "NDK_LIBS_OUT=libs", "APP_ABI=arm64-v8a x86_64",
                "APP_MODULES=webp webpmux webpdecoder webpdemux", "APP_PLATFORM=android-26",
                "ENABLE_SHARED=1", "APP_SUPPORT_FLEXIBLE_PAGE_SIZES=true", "-j4")
        }
    }

    private fun rewrite(source: File, dest: File, remove: Set<String>, replacements: Map<String, File>) {
        ZipFile.builder().setFile(source).get().use { zip ->
            ZipArchiveOutputStream(dest).use { output ->
                for (entry in zip.entries) {
                    if (entry.name !in remove && entry.name !in replacements) {
                        zip.getRawInputStream(entry).use { output.addRawArchiveEntry(entry, it) }
                    }
                }
                for ((name, file) in replacements) {
                    val entry = ZipArchiveEntry(name)
                    entry.unixMode = 0x81a4 // regular file, 0644
                    entry.time = 315532800000L
                    output.putArchiveEntry(entry)
                    file.inputStream().use { it.copyTo(output) }
                    output.closeArchiveEntry()
                }
            }
        }
    }

    @TaskAction
    fun assemble() {
        rebuildWebP()
        val original = upstream.singleFile
        val replacements = mutableMapOf<String, File>()
        ZipFile.builder().setFile(original).get().use { aar ->
            for (abi in listOf("arm64-v8a", "x86_64")) {
                val entry = "jni/$abi/libffmpeg.zip.so"
                val input = File(temporaryDir, "$abi-original.zip")
                aar.getInputStream(checkNotNull(aar.getEntry(entry))).use { stream ->
                    input.outputStream().use { stream.copyTo(it) }
                }
                val aligned = File(temporaryDir, "$abi-aligned.zip")
                val libraries = listOf("webp", "webpdecoder", "webpdemux", "webpmux").associate {
                    "usr/lib/lib$it.so" to File(temporaryDir, "libs/$abi/lib$it.so")
                }
                // The upstream Android makefile links SharpYUV into libwebp.
                rewrite(input, aligned, setOf("usr/lib/libsharpyuv.so"), libraries)
                replacements[entry] = aligned
            }
        }
        for (file in listOf("COPYING", "PATENTS")) {
            replacements["assets/licenses/libwebp/$file"] = File(temporaryDir, "libwebp-1.6.0/$file")
        }
        rewrite(original, outputAar.get().asFile, emptySet(), replacements)
    }
}

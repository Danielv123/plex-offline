package app.plexoffline

import android.content.Context
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.system.Os
import android.system.OsConstants
import java.io.BufferedInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.InputStream
import java.io.RandomAccessFile
import java.util.zip.ZipInputStream

/** Import only the file the user chose. Never extract archive paths or follow
 * links from an export. Membership and watch history have separate consent. */
internal object VideoTakeout {
    private const val MIB = 1024 * 1024
    enum class Part(val filename: String, val limit: Int) {
        CHANNELS("subscriptions.csv", 2 * MIB),
        HISTORY("watch-history.json", 128 * MIB)
    }

    fun subscriptions(ctx: Context, uri: Uri): Int {
        val bytes = ByteArrayOutputStream()
        checkNotNull(ctx.contentResolver.openInputStream(uri)).buffered().use { input ->
            read(input, Part.CHANNELS) { data, n -> bytes.write(data, 0, n) }
        }
        return VideoAccount.call(ctx, "import") { put("csv", bytes.toString("UTF-8")) }.getInt("added")
    }

    fun history(ctx: Context, uri: Uri): Int {
        check(NativeBridge.ensureCore(ctx))
        val document = checkNotNull(ctx.contentResolver.openFileDescriptor(uri, "r"))
        return readHistory(ctx, document)
    }

    /** Takes ownership of the file descriptor, including non-seekable cloud documents. */
    internal fun readHistory(ctx: Context, document: ParcelFileDescriptor): Int {
        return ParcelFileDescriptor.AutoCloseInputStream(document).buffered().use { input ->
            // Rewind a regular file for the Rust parser. A document provider can
            // also supply a one-shot pipe, so never reopen the selected URI.
            if (isZip(input) || runCatching { Os.lseek(document.fileDescriptor, 0, OsConstants.SEEK_SET) }.isFailure)
                return@use stagedHistory(ctx, input)
            if (document.statSize > Part.HISTORY.limit) throw VideoAccount.Problem("Choose a history file under 128 MiB")
            NativeBridge.nativeVideoHistory(document.fd).also { check(it >= 0) }
        }
    }

    private fun stagedHistory(ctx: Context, input: BufferedInputStream): Int {
        // Unlink the empty temporary file before writing. The private descriptor
        // remains usable and Android reclaims the space even if the process dies.
        val file = File.createTempFile("takeout", ".tmp", ctx.cacheDir)
        return RandomAccessFile(file, "rw").use { data ->
            check(file.delete())
            read(input, Part.HISTORY) { bytes, n -> data.write(bytes, 0, n) }
            data.seek(0)
            ParcelFileDescriptor.dup(data.fd).use { doc ->
                NativeBridge.nativeVideoHistory(doc.fd).also { check(it >= 0) }
            }
        }
    }

    private fun isZip(input: BufferedInputStream): Boolean {
        input.mark(4)
        val zip = input.read() == 0x50 && input.read() == 0x4b && input.read() == 3 && input.read() == 4
        input.reset()
        return zip
    }

    internal fun read(input: BufferedInputStream, part: Part, write: (ByteArray, Int) -> Unit) {
        val buffer = ByteArray(32 * 1024)
        var scanned = 0
        fun copy(source: InputStream, selected: Boolean) {
            var size = 0
            while (true) {
                val n = source.read(buffer)
                if (n < 0) break
                scanned += n
                if (scanned > 256 * MIB) throw VideoAccount.Problem("Extract ${part.filename} from this large archive")
                if (selected) {
                    size += n
                    if (size > part.limit) throw VideoAccount.Problem("${part.filename} exceeds ${part.limit / MIB} MiB")
                    write(buffer, n)
                }
            }
        }
        if (!isZip(input)) return copy(input, true)
        ZipInputStream(input).use { zip ->
            // Explicitly count skipped entries as ZipInputStream.closeEntry()
            // would otherwise inflate an arbitrary amount of unrelated data.
            for (index in 0 until 4096) {
                val entry = zip.nextEntry ?: break
                val selected = !entry.isDirectory && entry.name.substringAfterLast('/').equals(part.filename, true)
                copy(zip, selected)
                if (selected) return
            }
        }
        throw VideoAccount.Problem("Choose a Takeout ZIP containing ${part.filename}")
    }
}

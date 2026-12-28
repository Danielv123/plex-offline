package app.plexoffline

import android.content.Context
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.os.Build
import java.io.File
import java.security.MessageDigest

/** Only the signed regular APK from the project's GitHub release can be offered. */
internal object AppUpdate {
    const val REGULAR = "app.plexoffline"
    const val PREVIEW = "app.plexoffline.preview"
    // Public signing certificate of the published v0.1.3 APK. CI checks this before release.
    const val CERTIFICATE = "210349f4bf8b06ba76d03a1664454cf1e0a73c42e65917740f398e215d26b832"

    // GET_SIGNATURES also works on API 26 and returns the original signer after key rotation.
    @Suppress("DEPRECATION")
    fun installed(ctx: Context): PackageInfo? = try {
        ctx.packageManager.getPackageInfo(REGULAR, PackageManager.GET_SIGNATURES)
    } catch (_: PackageManager.NameNotFoundException) {
        null
    }

    @Suppress("DEPRECATION")
    private fun PackageInfo.identity(): Identity {
        val signer = signatures?.singleOrNull()?.toByteArray()?.let { cert ->
            MessageDigest.getInstance("SHA-256").digest(cert).joinToString("") { "%02x".format(it) }
        }
        val code = if (Build.VERSION.SDK_INT >= 28) longVersionCode else versionCode.toLong()
        return Identity(packageName, versionName.orEmpty(), code, signer)
    }

    internal data class Identity(val id: String, val version: String, val code: Long, val signer: String?)

    @Suppress("DEPRECATION")
    fun validate(ctx: Context, file: File, separate: Boolean): String? {
        if (file.canonicalFile.parentFile != File(ctx.cacheDir, "updates").canonicalFile ||
            !file.isFile || file.extension != "apk") return "Invalid APK path"
        val apk = ctx.packageManager.getPackageArchiveInfo(file.path, PackageManager.GET_SIGNATURES)
            ?: return "Android could not read the signed APK"
        return checkRelease(ctx.packageName, separate, file.name, apk.identity(), installed(ctx)?.identity())
    }

    internal fun checkRelease(
        caller: String, separate: Boolean, fileName: String, apk: Identity, installed: Identity?
    ): String? {
        if (caller != (if (separate) PREVIEW else REGULAR)) return "Wrong installer for this build"
        if (apk.id != REGULAR || apk.signer != CERTIFICATE) return "Unexpected app or signing certificate"
        val parts = apk.version.split('.').map { it.toLongOrNull() ?: return "Invalid APK version" }
        if (parts.size != 3 || parts[0] !in 0..2100L || parts[1] !in 0..999L || parts[2] !in 0..999L ||
            apk.code != parts[0] * 1_000_000 + parts[1] * 1000 + parts[2] ||
            !fileName.startsWith("v${apk.version}-plex-offline-")) return "APK version differs from the release"
        if (!separate && installed == null) return "Cannot verify the installed app"
        if (installed != null) {
            if (installed.signer != apk.signer) return "Installed app uses a different signing key"
            if (installed.code >= apk.code) return "The regular app is already up to date"
        }
        return null
    }
}

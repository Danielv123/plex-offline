package app.plexoffline

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File

@RunWith(AndroidJUnit4::class)
class AppUpdateDeviceTest {
    private val app = InstrumentationRegistry.getInstrumentation().targetContext

    @Test fun packageManagerAndProviderRejectWrongFiles() {
        NativeBridge.attach(app)
        assertEquals(AppUpdate.installed(app)?.versionName, NativeBridge.regularVersion())
        val separate = app.packageName == AppUpdate.PREVIEW
        assertEquals("Invalid APK path", NativeBridge.installApk(app.applicationInfo.sourceDir, separate))
        val dir = File(app.cacheDir, "updates").apply { mkdirs() }
        val file = File.createTempFile("invalid", ".apk", dir)
        try {
            file.writeText("invalid package")
            assertNotNull(NativeBridge.installApk(file.path, separate))
            val uri = androidx.core.content.FileProvider.getUriForFile(
                app, "${app.packageName}.fileprovider", file)
            assertEquals("${app.packageName}.fileprovider", uri.authority)
        } finally {
            file.delete()
        }
    }

    @Test fun installedReleaseIsNeverOfferedForReinstallation() {
        val expectRelease = InstrumentationRegistry.getArguments().getString("expectSignedRelease") == "true"
        val installed = AppUpdate.installed(app)
        if (expectRelease) assertNotNull("Expected the signed regular app", installed)
        if (installed == null) return
        val dir = File(app.cacheDir, "updates").apply { mkdirs() }
        val file = File(dir, "v${installed.versionName}-plex-offline-device-test.apk")
        assertTrue(file.createNewFile())
        try {
            File(installed.applicationInfo!!.sourceDir).inputStream().use { src ->
                file.outputStream().use { dst -> src.copyTo(dst) }
            }
            val message = AppUpdate.validate(app, file, app.packageName == AppUpdate.PREVIEW)
            assertTrue(message, message == "The regular app is already up to date" ||
                message == "Unexpected app or signing certificate")
            if (expectRelease) {
                assertEquals("The regular app is already up to date", message)
            }
        } finally {
            file.delete()
        }
    }
}

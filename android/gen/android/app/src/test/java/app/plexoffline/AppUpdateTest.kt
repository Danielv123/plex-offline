package app.plexoffline

import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test

class AppUpdateTest {
    private val release = AppUpdate.Identity(AppUpdate.REGULAR, "0.3.12", 3012, AppUpdate.CERTIFICATE)
    private val old = release.copy(version = "0.1.3", code = 1003)
    private val name = "v0.3.12-plex-offline-arm64-v8a.apk"

    @Test fun previewRequiresExplicitSeparateInstall() {
        assertNull(AppUpdate.checkRelease(AppUpdate.PREVIEW, true, name, release, null))
        assertNull(AppUpdate.checkRelease(AppUpdate.PREVIEW, true, name, release, old))
        assertNotNull(AppUpdate.checkRelease(AppUpdate.PREVIEW, false, name, release, old))
        assertNotNull(AppUpdate.checkRelease(AppUpdate.REGULAR, true, name, release, old))
        assertNotNull(AppUpdate.checkRelease("unrelated", true, name, release, null))
    }

    @Test fun inPlaceRequiresMatchingPackageVersionAndSignature() {
        assertNull(AppUpdate.checkRelease(AppUpdate.REGULAR, false, name, release, old))
        for (invalid in listOf(release.copy(id = AppUpdate.PREVIEW), release.copy(signer = "debug"),
                release.copy(signer = null), release.copy(code = 4012), release.copy(version = "0.3.13"),
                release.copy(version = "0.3.12-rc1"))) {
            assertNotNull(AppUpdate.checkRelease(AppUpdate.REGULAR, false, name, invalid, old))
            assertNotNull(AppUpdate.checkRelease(AppUpdate.PREVIEW, true, name, invalid, null))
        }
        assertNotNull(AppUpdate.checkRelease(AppUpdate.REGULAR, false, name, release, null))
        for (installed in listOf(release, release.copy(code = 3013), old.copy(signer = "debug"))) {
            assertNotNull(AppUpdate.checkRelease(AppUpdate.REGULAR, false, name, release, installed))
            assertNotNull(AppUpdate.checkRelease(AppUpdate.PREVIEW, true, name, release, installed))
        }
    }
}

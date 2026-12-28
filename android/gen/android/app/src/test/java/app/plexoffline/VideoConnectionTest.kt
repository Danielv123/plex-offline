package app.plexoffline

import app.plexoffline.VideoConnection.Issue
import com.google.android.gms.common.api.CommonStatusCodes
import com.yausername.youtubedl_android.YoutubeDLException
import org.junit.Assert.*
import org.junit.Test

class VideoConnectionTest {
    @Test fun separatesCanceledPickerFromOAuthConfigurationAndTransport() {
        assertEquals(Issue.INCOMPLETE, VideoConnection.googleIssue(CommonStatusCodes.CANCELED))
        assertEquals(Issue.CLIENT, VideoConnection.googleIssue(CommonStatusCodes.DEVELOPER_ERROR))
        assertEquals(Issue.NETWORK, VideoConnection.googleIssue(CommonStatusCodes.NETWORK_ERROR))
        assertEquals(Issue.ACCESS, VideoConnection.googleIssue(null))
        assertEquals(Issue.API_DISABLED, VideoConnection.accountIssue("YouTube Data API disabled"))
        assertEquals(Issue.QUOTA, VideoConnection.accountIssue("YouTube quota exceeded"))
        assertEquals(Issue.CHANNEL, VideoConnection.accountIssue("Choose a YouTube channel"))
        assertEquals(Issue.ACCOUNT, VideoConnection.accountIssue("Select the connected YouTube account"))
        assertEquals(Issue.LIBRARY, VideoConnection.accountIssue("private response"))
    }

    @Test fun sourceFailuresAreSpecificAndNeverExposeExtractorOutput() {
        val hidden = "https://example.invalid/video?private=value"
        val problems = listOf(
            ExceptionInInitializerError(hidden) to VideoDownload.Failure.RUNTIME,
            VideoDownload.RuntimeUnavailable() to VideoDownload.Failure.RUNTIME,
            YoutubeDLException("Sign in $hidden") to VideoDownload.Failure.SIGN_IN,
            YoutubeDLException("Timed out $hidden") to VideoDownload.Failure.NETWORK,
            YoutubeDLException("Requested format is not available $hidden") to VideoDownload.Failure.QUALITY,
            IllegalArgumentException(hidden) to VideoDownload.Failure.UNAVAILABLE
        )
        for ((error, expected) in problems) {
            val category = VideoDownload.classify(error)
            assertEquals(expected, category)
            val text = PublicVideo.streamError(category)
            assertFalse("private" in text)
            assertEquals(category == VideoDownload.Failure.QUALITY, "MP4" in text)
        }
        assertEquals("CLIENT (10)", VideoDiagnostics.Status(Issue.CLIENT, 10).toString())
    }
}

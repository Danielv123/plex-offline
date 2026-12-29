package app.plexoffline

import org.junit.Assert.*
import org.junit.Test

class VideoFeedTest {
    @Test fun signInReturnsToTheSelectedFeedAndNeverAcceptsCardsItself() {
        for (page in VideoFeed.entries) {
            val signIn = java.net.URI(page.signInUrl)
            assertEquals("www.youtube.com", VideoFeed.host(page.signInUrl))
            assertEquals("/signin", signIn.path)
            assertEquals("next=" + page.path, signIn.query)
            assertNull(VideoFeed.page(page.signInUrl))
        }
    }

    @Test fun onlyTheThreeExactFeedPagesCanSupplyCards() {
        for (page in VideoFeed.entries) {
            assertSame(page, VideoFeed.page(page.url))
            assertSame(page, VideoFeed.page(page.url.replace("://m.", "://www.") + "?feature=share#x"))
            assertSame(page, VideoFeed.named(page.view))
        }
        for (host in listOf("accounts.google.com", "consent.youtube.com", "myaccount.google.com")) {
            val link = "https://$host/feed/history"
            assertEquals(host, VideoFeed.host(link))
            assertNull(VideoFeed.page(link))
        }
        for (link in listOf("https://m.youtube.com/signin?next=/feed/subscriptions",
            "https://m.youtube.com/watch?v=v12345678_A", "https://m.youtube.com/feed/history/extra",
            "https://www.youtube.com/%66eed/history", "https://m.youtube.com/playlist?list=WL",
            "https://m.youtube.com/feed/channels", "https://www.youtube.com/results?search_query=test")) {
            assertNotNull(link, VideoFeed.host(link))
            assertNull(link, VideoFeed.page(link))
        }
        assertNull(VideoFeed.named("continue"))
    }

    @Test fun rejectAmbiguousNavigationAndNonBrowserDestinations() {
        for (link in listOf(null, "https://www.youtube.com:8443/", "http://m.youtube.com/",
            "https://accounts.google.com.example.com/", "https://m.youtube.com@site.invalid/feed/history",
            "https://m.youtube.com\\@site.invalid/", "https://site.invalid/?https://www.youtube.com/",
            "https://m.youtube.com%40site.invalid/", "https://unrelated.google.com/",
            "https://x.m.youtube.com/", "file:///feed/history", "about:blank", "intent://m.youtube.com/")) {
            assertNull(link, VideoFeed.host(link))
            assertNull(link, VideoFeed.page(link))
        }
    }
}

package app.plexoffline

import android.annotation.SuppressLint
import android.app.Activity
import android.app.Application
import android.app.Instrumentation
import android.content.ComponentName
import android.content.Intent
import android.os.SystemClock
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.test.core.app.ActivityScenario
import androidx.test.espresso.Espresso.onView
import androidx.test.espresso.action.ViewActions.click
import androidx.test.espresso.action.ViewActions.scrollTo
import androidx.test.espresso.assertion.ViewAssertions.matches
import androidx.test.espresso.matcher.ViewMatchers.isDisplayed
import androidx.test.espresso.matcher.ViewMatchers.withText
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener
import org.junit.Assert.*
import org.junit.Assume.assumeFalse
import org.junit.Test
import org.junit.runner.RunWith
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

@RunWith(AndroidJUnit4::class)
class VideoReaderTest {
    private val runner = InstrumentationRegistry.getInstrumentation()
    private val app = runner.targetContext.applicationContext as Application
    private val id = "v12345678_R"
    private val channel = "UC1111111111111111111111"

    private fun tile(title: String) = JSONObject().put("title", title).put("id", id)
        .put("channel", channel).put("author", "Studio").put("duration", 120000).put("percent", 40)

    @Test fun readerIsPrivateRejectsUnexpectedDataAndKeepsConnectionsSeparate() {
        val activity = ComponentName(app, VideoReaderActivity::class.java)
        @Suppress("DEPRECATION")
        assertFalse(app.packageManager.getActivityInfo(activity, 0).exported)
        assertNotNull(VideoFeeds.checked(JSONArray().put(tile("Æ 🚀"))))
        assertNull(VideoFeeds.checked(JSONArray()))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("A").put("percent", 1.2))))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("A").put("duration", -1))))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("A").put("percent", 101))))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("A").put("author", JSONObject.NULL))))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("A").put("id", "short"))))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("A").put("channel", "@studio"))))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("A").put("url", "discard"))))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("Too\nlong"))))
        assertNull(VideoFeeds.checked(JSONArray().put(tile("x".repeat(241)))))
        val large = JSONArray()
        repeat(121) { large.put(tile("A")) }
        assertNull(VideoFeeds.checked(large))
        assertThrows(IllegalArgumentException::class.java) {
            VideoReaderActivity.watch(app, "https://untrusted.invalid", 0)
        }
        val link = VideoReaderActivity.watch(app, id, 2500)
        assertEquals(activity, link.component)
        assertNull(link.data)
        assertEquals(id, link.getStringExtra("video"))
        assertEquals(2500L, link.getLongExtra("position", 0))
        assertFalse(link.hasExtra(VideoReaderActivity.FEED))
    }

    /** Exercise the very same extension parser with real layout and links.
     * This isolated test document has no network access or browser profile data. */
    @SuppressLint("SetJavaScriptEnabled")
    @Test fun renderedDesktopAndMobileCardsHaveOnlyVideoMetadataInOrder() {
        val parser = app.assets.open("youtube-reader/cards.js").bufferedReader().use { it.readText() }
        val html = """
            <meta charset="utf-8">
            <ytm-rich-item-renderer><ytm-video-with-context-renderer>
              <a href="/watch?v=$id&amp;list=WL&amp;si=discard"><span class="time-status">2:00</span></a>
              <a href="/watch?v=$id"><h3 class="media-item-headline">Demo · épisode</h3></a>
              <a href="/channel/$channel" aria-label="Channel"></a>
              <ytm-badge-and-byline-renderer><span class="ytmBadgeAndBylineRendererItemByline">Studio</span></ytm-badge-and-byline-renderer>
              <yt-thumbnail-overlay-progress-bar-view-model><div style="width:40%">&nbsp;</div></yt-thumbnail-overlay-progress-bar-view-model>
            </ytm-video-with-context-renderer></ytm-rich-item-renderer>
            <ytd-video-renderer><a id="video-title" href="https://www.youtube.com/watch?v=v12345678_X">Desktop</a>
              <ytd-thumbnail-overlay-time-status-renderer>1:23:45</ytd-thumbnail-overlay-time-status-renderer>
              <ytd-thumbnail-overlay-resume-playback-renderer><div id="progress" style="width:100%">&nbsp;</div></ytd-thumbnail-overlay-resume-playback-renderer>
              <ytd-channel-name>Lab</ytd-channel-name></ytd-video-renderer>
            <yt-lockup-view-model><a href="/shorts/v12345678_Y"><h3>Short</h3></a></yt-lockup-view-model>
            <ytd-video-renderer><a href="/watch?v=$id"><h3>Duplicate</h3></a></ytd-video-renderer>
            <ytm-compact-video-renderer hidden><a href="/watch?v=v12345678_Z"><h3>Hidden</h3></a></ytm-compact-video-renderer>
            <ytm-ad-slot-renderer><ytm-rich-item-renderer><a href="/watch?v=v12345678_F"><h3>Ad</h3></a></ytm-rich-item-renderer></ytm-ad-slot-renderer>
            <ytm-rich-item-renderer><a href="https://untrusted.invalid/watch?v=v12345678_P"><h3>Link</h3></a></ytm-rich-item-renderer>
            <a hidden href="/signin">Sign in</a><form><input value="discard"></form>
        """.trimIndent()
        val response = AtomicReference<String>()
        val finish = CountDownLatch(1)
        lateinit var web: WebView
        runner.runOnMainSync {
            web = WebView(app).apply {
                settings.blockNetworkLoads = true
                settings.javaScriptEnabled = true
                settings.allowFileAccess = false
                settings.allowContentAccess = false
                layout(0, 0, 720, 1500)
                webViewClient = object : WebViewClient() {
                    override fun onPageFinished(view: WebView, url: String) {
                        view.evaluateJavascript("""(function(){
                            $parser
                            const rows = videoCards.read(document);
                            document.querySelector("a[hidden]").hidden = false;
                            if (videoCards.read(document).length !== 0) return "Signed-out feed accepted";
                            return JSON.stringify(rows);
                        })()""") {
                            response.set(it)
                            finish.countDown()
                        }
                    }
                }
                loadDataWithBaseURL("https://fixture.invalid/", html, "text/html", "UTF-8", null)
            }
        }
        try {
            assertTrue(finish.await(15, TimeUnit.SECONDS))
            val data = JSONTokener(response.get()).nextValue() as String
            val videos = JSONArray(data)
            assertNotNull(VideoFeeds.checked(videos))
            assertFalse(data.contains("discard"))
            assertFalse(data.contains("http"))
            assertEquals(3, videos.length())
            assertEquals("Demo · épisode", videos.getJSONObject(0).getString("title"))
            assertEquals("Studio", videos.getJSONObject(0).getString("author"))
            assertEquals(channel, videos.getJSONObject(0).getString("channel"))
            assertEquals("Short", videos.getJSONObject(2).getString("title"))
            for (page in VideoFeed.entries) {
                val out = VideoAccount.call(app, "reader") {
                    put("view", page.view)
                    put("videos", videos)
                }.getJSONArray("videos")
                val first = HubVideo.parse(out.getJSONObject(0), true)
                assertTrue(first.saved)
                assertEquals(48000L, first.position)
                assertEquals(120000L, first.duration)
                val second = HubVideo.parse(out.getJSONObject(1), false)
                assertTrue(second.watched)
                assertEquals(5025000L, second.duration)
                assertEquals(0L, second.position)
                val last = HubVideo.parse(out.getJSONObject(2), false)
                assertEquals(page == VideoFeed.HISTORY, last.label.contains("Viewed on YouTube"))
            }
        } finally {
            runner.runOnMainSync { web.destroy() }
        }
    }

    private fun displayed(text: String) {
        val limit = SystemClock.elapsedRealtime() + 7000
        do {
            if (runCatching { onView(withText(text)).check(matches(isDisplayed())) }.isSuccess) return
            SystemClock.sleep(100)
        } while (SystemClock.elapsedRealtime() < limit)
        onView(withText(text)).check(matches(isDisplayed()))
    }

    @Test fun liveTabsRefreshNativeListsAndReturnToDeviceWithoutCreatingAnApiGrant() {
        assumeFalse("Use a clean test profile", VideoFeeds.enabled(app))
        val feedState = VideoFeeds(app)
        val before = VideoAccount.call(app, "status")
        val expected = AtomicReference(VideoFeed.SUBSCRIPTIONS)
        val launches = mutableListOf<String>()
        var cancel = true
        var title = "Subscription sample"
        val monitor = object : Instrumentation.ActivityMonitor() {
            override fun onStartActivity(intent: Intent): Instrumentation.ActivityResult? {
                if (intent.component?.className != VideoReaderActivity::class.java.name) return null
                val page = VideoFeed.named(intent.getStringExtra(VideoReaderActivity.FEED)) ?: return null
                assertSame(expected.get(), page)
                assertNull(intent.data)
                launches.add(page.view)
                if (cancel) return Instrumentation.ActivityResult(Activity.RESULT_CANCELED, null)
                val result = Intent()
                    .putExtra(VideoReaderActivity.REVISION, intent.getLongExtra(VideoReaderActivity.REVISION, -1))
                    .putExtra(VideoReaderActivity.SETUP, intent.getBooleanExtra(VideoReaderActivity.SETUP, false))
                    .putExtra(VideoReaderActivity.FEED, page.view)
                    .putExtra(VideoReaderActivity.ROWS, JSONArray().put(tile(title)).toString())
                return Instrumentation.ActivityResult(Activity.RESULT_OK, result)
            }
        }
        try {
            runner.addMonitor(monitor)
            ActivityScenario.launch(VideoHubActivity::class.java).use { hub ->
                fun start() {
                    onView(withText("Live feeds")).perform(click())
                    onView(withText("Open YouTube")).perform(click())
                }
                start()
                assertFalse(VideoFeeds.enabled(app))
                cancel = false
                start()
                displayed(title)
                assertTrue(VideoFeeds.enabled(app))
                onView(withText("Resume 00:48  ·  Studio")).check(matches(isDisplayed()))
                expected.set(VideoFeed.HOME)
                title = "Home sample"
                onView(withText("Home")).perform(click())
                displayed(title)
                expected.set(VideoFeed.HISTORY)
                title = "History sample"
                onView(withText("History")).perform(scrollTo(), click())
                displayed(title)
                hub.recreate()
                displayed(title)
                cancel = true
                onView(withText("Refresh")).perform(click())
                displayed("Cached  ·  1")
                displayed(title)
                cancel = false
                title = "New view"
                onView(withText("Refresh")).perform(click())
                displayed(title)
                onView(withText("Subscriptions")).perform(scrollTo(), click())
                displayed("Subscription sample")
                onView(withText("On device")).perform(click())
                displayed("Picks")
                assertEquals(listOf("subscriptions", "subscriptions", "recommended", "history",
                    "history", "history"), launches)
                for (page in VideoFeed.entries) {
                    assertTrue(VideoDiagnostics.report().contains(page.label + " DISPLAYED (1)"))
                }
                assertFalse(VideoDiagnostics.report().contains(id))
                assertFalse(VideoDiagnostics.report().contains(title))
                assertEquals(before.getString("account"), VideoAccount.call(app, "status").getString("account"))
            }
        } finally {
            runner.removeMonitor(monitor)
            feedState.disconnect()
            // The instrumentation process can be killed immediately after this test.
            // Wait for queued preference writes before handing the profile back.
            assertTrue(app.getSharedPreferences("youtube-reader", 0).edit().commit())
            assertFalse(VideoFeeds.enabled(app))
        }
    }
}

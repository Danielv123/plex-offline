package app.plexoffline

import android.app.Activity
import android.app.Instrumentation
import android.app.PendingIntent
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import androidx.browser.customtabs.CustomTabsIntent
import androidx.test.core.app.ActivityScenario
import androidx.test.espresso.Espresso.onView
import androidx.test.espresso.action.ViewActions.click
import androidx.test.espresso.assertion.ViewAssertions.matches
import androidx.test.espresso.matcher.ViewMatchers.isDisplayed
import androidx.test.espresso.matcher.ViewMatchers.withText
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.util.concurrent.atomic.AtomicReference

@RunWith(AndroidJUnit4::class)
class VideoWebTest {
    private val runner = InstrumentationRegistry.getInstrumentation()
    private val app = runner.targetContext
    private val id = "v12345678_A"

    @Test fun signInOpensTheBrowserWithoutGrantingNativeAccountAccess() {
        val browsers = VideoWeb.browsers(app)
        assertFalse(browsers.any { it == app.packageName || it == "com.google.android.youtube" })
        assumeTrue("Requires one default browser", browsers.size == 1)
        assumeTrue("No active live reader", !VideoFeeds.enabled(app))
        val before = VideoAccount.call(app, "status")
        val api = VideoDiagnostics.apiSignIn
        val captured = AtomicReference<Intent>()
        // Intercept navigation before the browser starts. No network or real login is needed.
        val monitor = object : Instrumentation.ActivityMonitor() {
            override fun onStartActivity(intent: Intent): Instrumentation.ActivityResult? {
                if (intent.action != Intent.ACTION_VIEW) return null
                captured.set(intent)
                return Instrumentation.ActivityResult(Activity.RESULT_CANCELED, null)
            }
        }
        try {
            runner.addMonitor(monitor)
            ActivityScenario.launch(VideoHubActivity::class.java).use { hub ->
                onView(withText("Account")).perform(click())
                onView(withText("Other browser…")).perform(click())
                onView(withText("Sign in on YouTube")).perform(click())
                val intent = requireNotNull(captured.get())
                assertEquals(browsers.single(), intent.`package`)
                assertEquals(VideoWeb.Page.SIGN_IN.url, intent.dataString)
                assertFalse(VideoFeeds.enabled(app))
                onView(withText("Account")).perform(click())
                onView(withText("Other browser…")).perform(click())
                onView(withText("Watch later")).perform(click())
                assertEquals(VideoWeb.Page.WATCH_LATER.url, captured.get().dataString)
                hub.onActivity { VideoWeb.watch(it, id, 12_999) }
                assertEquals("https://www.youtube.com/watch?v=$id&t=12s", captured.get().dataString)
                assertEquals(browsers.single(), captured.get().`package`)
            }
            assertSame(api, VideoDiagnostics.apiSignIn)
            val after = VideoAccount.call(app, "status")
            assertEquals(before.getString("account"), after.getString("account"))
            assertEquals(before.getBoolean("reporting"), after.getBoolean("reporting"))
            assertFalse(VideoDiagnostics.report().contains("https://"))
        } finally {
            runner.removeMonitor(monitor)
        }
    }

    @Test fun choosingWebPlaybackAndReopeningTheHubPreservesThePreference() {
        val prefs = app.getSharedPreferences("video-library", Context.MODE_PRIVATE)
        val old = prefs.all["webPlayback"] as? Boolean
        try {
            prefs.edit().remove("webPlayback").commit()
            ActivityScenario.launch(VideoHubActivity::class.java).use { hub ->
                onView(withText("Account")).perform(click())
                onView(withText("Online player  ·  Plex Offline")).perform(click())
                onView(withText("YouTube web")).perform(click())
                hub.recreate()
                onView(withText("Account")).perform(click())
                onView(withText("Online player  ·  YouTube web")).perform(click())
                onView(withText("Plex Offline")).perform(click())
                assertFalse(prefs.getBoolean("webPlayback", true))
            }
        } finally {
            val edit = prefs.edit()
            if (old == null) edit.remove("webPlayback") else edit.putBoolean("webPlayback", old)
            edit.commit()
        }
    }

    @Suppress("DEPRECATION")
    @Test fun browserAndCustomTabRouteToTheSameProfileWithAPrivateCallback() {
        val destination = VideoLink.resumeUrl(id, 12_345)
        fun browser(tab: Boolean) = VideoWeb.browserIntent(app, destination, "example.browser", tab)
        val plain = browser(false)
        val tab = browser(true)
        for (intent in listOf(plain, tab)) {
            assertEquals(Intent.ACTION_VIEW, intent.action)
            assertEquals("example.browser", intent.`package`)
            assertEquals(destination, intent.dataString)
            assertTrue(intent.hasCategory(Intent.CATEGORY_BROWSABLE))
        }
        assertNull(plain.extras)
        val button = requireNotNull(tab.getBundleExtra(CustomTabsIntent.EXTRA_ACTION_BUTTON_BUNDLE))
        val menu = tab.getParcelableArrayListExtra<Bundle>(CustomTabsIntent.EXTRA_MENU_ITEMS)!!.single()
        val select = requireNotNull(button.getParcelable<PendingIntent>(CustomTabsIntent.KEY_PENDING_INTENT))
        assertEquals(app.packageName, select.creatorPackage)
        assertEquals(select, menu.getParcelable<PendingIntent>(CustomTabsIntent.KEY_PENDING_INTENT))
        val callback = ComponentName(app, VideoWebSelectionActivity::class.java)
        assertFalse(app.packageManager.getActivityInfo(callback, 0).exported)
    }

    @Test fun browserSelectionOnlyPrefillsACanonicalVideoLink() {
        val url = "https://m.youtube.com/watch?list=WL&v=$id&t=30s&si=discard"
        val intent = requireNotNull(VideoWeb.selection(app, url))
        assertEquals(ComponentName(app, VideoLibraryActivity::class.java), intent.component)
        assertEquals(Intent.ACTION_SEND, intent.action)
        assertEquals("text/plain", intent.type)
        assertEquals(setOf(Intent.EXTRA_TEXT), intent.extras!!.keySet())
        assertEquals(VideoLink.url(id), intent.getStringExtra(Intent.EXTRA_TEXT))
        assertNull(intent.data)
        for (page in VideoWeb.Page.entries) assertNull(VideoWeb.selection(app, page.url))
        for (invalid in listOf(null, "https://accounts.google.com/signin", "https://evil.test/watch?v=$id",
            "https://www.youtube.com/watch?v=$id&v=12345678901", "file:///watch?v=$id",
            Uri.parse("https://www.youtube.com/feed/history").buildUpon()
                .appendQueryParameter("next", VideoLink.url(id)).build().toString())) {
            assertNull(VideoWeb.selection(app, invalid))
        }
    }

    @Suppress("DEPRECATION")
    @Test fun toolbarActionOpensTheFormAndWaitsForTheUser() {
        val tab = VideoWeb.browserIntent(app, VideoWeb.Page.SUBSCRIPTIONS.url, "example.browser", true)
        val button = requireNotNull(tab.getBundleExtra(CustomTabsIntent.EXTRA_ACTION_BUTTON_BUNDLE))
        val select = requireNotNull(button.getParcelable<PendingIntent>(CustomTabsIntent.KEY_PENDING_INTENT))
        val form = runner.addMonitor(VideoLibraryActivity::class.java.name, null, false)
        val store = VideoStore.get(app)
        val before = store.item(id)
        try {
            ActivityScenario.launch(VideoHubActivity::class.java).use { hub ->
                hub.onActivity { activity ->
                    val fill = Intent(Intent.ACTION_VIEW, Uri.parse("https://m.youtube.com/watch?v=$id&list=LL&si=private"))
                        .putExtra(Intent.EXTRA_TEXT, "discard me")
                        .putExtra("mode", "stream")
                    select.send(activity, 0, fill)
                }
                val library = requireNotNull(form.waitForActivityWithTimeout(5000))
                try {
                    runner.waitForIdleSync()
                    onView(withText(VideoLink.url(id))).check(matches(isDisplayed()))
                    onView(withText("Stream")).check(matches(isDisplayed()))
                    onView(withText("Download")).check(matches(isDisplayed()))
                    assertFalse(library.intent.hasExtra("mode"))
                    assertEquals(before, store.item(id))
                } finally {
                    runner.runOnMainSync { library.finish() }
                }
            }
        } finally {
            runner.removeMonitor(form)
        }
    }
}

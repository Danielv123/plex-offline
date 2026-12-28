package app.plexoffline

import android.app.Application

/**
 * Process start: everything the Rust core may call into is ready before any activity, job or
 * service starts it (application context for NativeBridge, notification channels), and
 * activity visibility is tracked for the background download policy (see Background).
 */
class PlexOfflineApp : Application() {
    override fun onCreate() {
        super.onCreate()
        NativeBridge.attach(this)
        Notifications.createChannels(this)
        Background.install(this)
        VideoEntryActivity.register(this)
    }
}

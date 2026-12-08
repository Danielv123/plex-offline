package app.plexoffline

import android.app.Application

/** Tracks activity visibility for the background download policy (see Background). */
class PlexOfflineApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Background.install(this)
    }
}

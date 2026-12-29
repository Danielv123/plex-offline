package app.plexoffline

import android.app.Application
import android.app.ActivityManager
import android.os.Build
import android.os.Process

/**
 * Process start: everything the Rust core may call into is ready before any activity, job or
 * service starts it (application context for NativeBridge, notification channels), and
 * activity visibility is tracked for the background download policy (see Background).
 */
class PlexOfflineApp : Application() {
    override fun onCreate() {
        super.onCreate()
        // Gecko's renderer and media services run in isolated child processes.
        // Only the main process may start the Rust library or schedule work.
        val process = if (Build.VERSION.SDK_INT >= 28) getProcessName() else
            getSystemService(ActivityManager::class.java).runningAppProcesses
                ?.firstOrNull { it.pid == Process.myPid() }?.processName
        if (process != null && process != packageName) return
        NativeBridge.attach(this)
        Notifications.createChannels(this)
        Background.install(this)
        VideoEntryActivity.register(this)
    }
}

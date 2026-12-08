package app.plexoffline

import android.Manifest
import android.app.Activity
import android.content.pm.PackageManager
import android.os.Build
import android.webkit.WebView
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Plugin

/**
 * Activity-bound part of the shell (registered from android/src/lib.rs): asks for the
 * notification permission and (re)starts background download work whenever the app is visible,
 * which is when Android allows starting it. The Media3 player activity can be launched from
 * here too (it needs an activity).
 */
@TauriPlugin
class PlexOfflinePlugin(private val activity: Activity) : Plugin(activity) {
    override fun load(webView: WebView) {
        WebShell.attach(webView)
        if (Build.VERSION.SDK_INT >= 33 &&
            ContextCompat.checkSelfPermission(activity, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            ActivityCompat.requestPermissions(activity, arrayOf(Manifest.permission.POST_NOTIFICATIONS), 4711)
        }
        DownloadWork.onAppVisible(activity.applicationContext)
    }

    override fun onResume(activity: AppCompatActivity) {
        DownloadWork.onAppVisible(activity.applicationContext)
        NativeBridge.kick()
    }
}

package app.plexoffline

import android.content.res.Configuration
import android.graphics.Color
import android.graphics.drawable.ColorDrawable
import android.os.Bundle
import android.view.View
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    // Truly edge-to-edge: transparent bars with light icons over the dark UI.
    enableEdgeToEdge(
      statusBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
      navigationBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
    )
    super.onCreate(savedInstanceState)
    window.setBackgroundDrawable(ColorDrawable(getColor(R.color.app_background)))
    val root = findViewById<View>(android.R.id.content)
    ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
      val bars = insets.getInsets(WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout())
      val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
      // The page draws behind the bars (it pads itself with the safe-area insets, see
      // WebShell); only the keyboard shrinks it, so focused inputs stay visible.
      v.setPadding(0, 0, 0, ime.bottom)
      WebShell.setInsets(bars, ime.bottom > 0, resources.displayMetrics.density)
      insets
    }
  }

  // configChanges (AndroidManifest) keeps this activity and its webview through rotation,
  // font size, dark mode, locale... changes; the page reflows by itself.
  override fun onConfigurationChanged(newConfig: Configuration) {
    super.onConfigurationChanged(newConfig)
    WebShell.setFontScale(newConfig.fontScale)
  }
}

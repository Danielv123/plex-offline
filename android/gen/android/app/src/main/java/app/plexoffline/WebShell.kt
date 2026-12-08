package app.plexoffline

import android.webkit.WebView
import androidx.core.graphics.Insets
import androidx.webkit.ScriptHandler
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import java.util.Locale
import kotlin.math.roundToInt

/**
 * Edge-to-edge support for the web UI. The activity draws behind the status/navigation bars;
 * Android WebView does not reliably report those as env(safe-area-inset-*), so the insets are
 * also published as CSS variables on <html>, in CSS px:
 *
 *   --sat (top), --sab (bottom), --sal (left), --sar (right)
 *
 * The UI uses max(env(safe-area-inset-top), var(--sat, 0px)) etc. --sab is 0 while the
 * keyboard is open (the page is resized above it instead). Set for the current document and,
 * via a document-start script, for every later load (reloads, navigations).
 */
object WebShell {
    @Volatile private var webView: WebView? = null
    private var handler: ScriptHandler? = null

    fun attach(wv: WebView) {
        webView = wv
        setFontScale(wv.resources.configuration.fontScale)
        apply()
    }

    /** Follow the system font size (WebView ignores it on its own). */
    fun setFontScale(scale: Float) {
        val wv = webView ?: return
        wv.post { wv.settings.textZoom = (scale * 100).roundToInt() }
    }

    fun setInsets(bars: Insets, imeVisible: Boolean, density: Float) {
        fun css(px: Int) = String.format(Locale.US, "%.1fpx", px / density)
        val vars = listOf(
            "--sat" to css(bars.top),
            "--sab" to css(if (imeVisible) 0 else bars.bottom),
            "--sal" to css(bars.left),
            "--sar" to css(bars.right),
        ).joinToString("") { (k, v) -> "s.setProperty('$k','$v');" }
        synchronized(this) {
            if (vars == setters) return
            setters = vars
        }
        apply()
    }

    @Volatile private var setters = ""

    /** For the page being loaded: wait for <html> (document-start scripts). */
    private fun startScript(v: String) =
        "(function(){function a(){var s=document.documentElement.style;$v}" +
            "if(document.documentElement)a();else document.addEventListener('DOMContentLoaded',a);})();"

    /** For the current page: 'ok' once applied to the app's own page, else 'wait'. */
    private fun nowScript(v: String) =
        "(function(){if(!document.documentElement||location.protocol!=='http:')return 'wait';" +
            "var s=document.documentElement.style;$v return 'ok';})()"

    private fun apply() {
        val wv = webView ?: return
        val v = setters
        if (v.isEmpty()) return
        wv.post {
            if (WebViewFeature.isFeatureSupported(WebViewFeature.DOCUMENT_START_SCRIPT)) {
                handler?.remove()
                handler = WebViewCompat.addDocumentStartJavaScript(wv, startScript(v), setOf("*"))
            }
            push(wv, v, 0)
        }
    }

    /** Older WebViews have no document-start scripts: retry until the page is there. */
    private fun push(wv: WebView, v: String, attempt: Int) {
        if (v != setters || attempt > 100) return
        wv.evaluateJavascript(nowScript(v)) { r ->
            if (r?.contains("ok") != true) wv.postDelayed({ push(wv, v, attempt + 1) }, 200)
        }
    }
}

package app.plexoffline

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.util.Log

/**
 * Reports the default network to the core: connected (has INTERNET) and metered (lacks
 * NOT_METERED; mobile data and metered Wi-Fi). Drives "Download on Wi-Fi only" and kicks
 * downloads/sync when a network appears.
 */
object NetworkMonitor {
    private const val TAG = "PlexOffline"
    private var registered = false
    private var last: Pair<Boolean, Boolean>? = null

    /** Latest capabilities of the default network, and whether it is blocked for us. */
    private var caps: NetworkCapabilities? = null
    private var blocked = false

    @Synchronized
    fun start(ctx: Context) {
        if (registered) return
        val cm = ctx.getSystemService(ConnectivityManager::class.java)
        caps = cm.getNetworkCapabilities(cm.activeNetwork)
        report()
        cm.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(network: Network, c: NetworkCapabilities) = update { caps = c }
            override fun onLost(network: Network) = update { caps = null; blocked = false }
            // Doze / App Standby / data saver: the network exists but this app can't use it.
            override fun onBlockedStatusChanged(network: Network, b: Boolean) = update { blocked = b }
        })
        registered = true
    }

    @Synchronized
    private fun update(f: () -> Unit) {
        f()
        report()
    }

    private fun report() {
        val c = caps
        val connected = !blocked && c?.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) == true
        val metered = c != null && !c.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
        val now = Pair(connected, metered)
        if (now == last) return
        last = now
        Log.i(TAG, "network: connected=$connected metered=$metered" + if (blocked) " (blocked for this app)" else "")
        try {
            NativeBridge.nativeOnNetwork(connected, metered)
        } catch (e: Throwable) {
            Log.w(TAG, "nativeOnNetwork: $e")
        }
    }
}

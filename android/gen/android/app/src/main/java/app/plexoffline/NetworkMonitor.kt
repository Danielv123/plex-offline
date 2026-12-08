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

    @Synchronized
    fun start(ctx: Context) {
        if (registered) return
        val cm = ctx.getSystemService(ConnectivityManager::class.java)
        report(cm.getNetworkCapabilities(cm.activeNetwork))
        cm.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) = report(caps)
            override fun onLost(network: Network) = report(null)
        })
        registered = true
    }

    @Synchronized
    private fun report(caps: NetworkCapabilities?) {
        val connected = caps?.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) == true
        val metered = caps != null && !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
        val now = Pair(connected, metered)
        if (now == last) return
        last = now
        Log.i(TAG, "network: connected=$connected metered=$metered")
        try {
            NativeBridge.nativeOnNetwork(connected, metered)
        } catch (e: Throwable) {
            Log.w(TAG, "nativeOnNetwork: $e")
        }
    }
}

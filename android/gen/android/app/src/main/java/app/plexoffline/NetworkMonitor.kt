package app.plexoffline

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.util.Log

/**
 * Reports the default network to the core: connected (has INTERNET, not blocked for us) and
 * metered. Drives "Download on Wi-Fi only" and kicks downloads/sync when a network appears.
 *
 * Metered: the default network lacks NOT_METERED (mobile data, metered Wi-Fi). A VPN is
 * metered by default on Android 10+ unless the VPN app says otherwise, so for a VPN the
 * physical networks decide: if an unmetered Wi-Fi/Ethernet network is up, the system routes
 * over it (it is preferred to mobile data) and the VPN counts as unmetered.
 *
 * All callbacks run on ConnectivityManager's thread and report synchronously under this
 * object's lock, so the core sees the changes in order.
 */
object NetworkMonitor {
    private const val TAG = "PlexOffline"
    private var registered = false
    private var last: Pair<Boolean, Boolean>? = null

    /** The current default network, its latest capabilities, and whether it's blocked for us. */
    private var defaultNet: Network? = null
    private var caps: NetworkCapabilities? = null
    private var blocked = false
    /** Non-VPN networks with internet access (what a VPN runs over). */
    private val physical = HashMap<Network, NetworkCapabilities>()

    @Synchronized
    fun start(ctx: Context) {
        if (registered) return
        val cm = ctx.getSystemService(ConnectivityManager::class.java)
        defaultNet = cm.activeNetwork
        caps = defaultNet?.let { cm.getNetworkCapabilities(it) }
        @Suppress("DEPRECATION")
        for (n in cm.allNetworks) {
            val c = cm.getNetworkCapabilities(n) ?: continue
            if (isPhysical(c)) physical[n] = c
        }
        report()
        cm.registerDefaultNetworkCallback(object : ConnectivityManager.NetworkCallback() {
            // A new default network: its capabilities follow right away (no report in between,
            // so switching Wi-Fi -> mobile doesn't flap through "disconnected").
            override fun onAvailable(network: Network) = update {
                if (network != defaultNet) {
                    defaultNet = network
                    blocked = false
                }
            }
            override fun onCapabilitiesChanged(network: Network, c: NetworkCapabilities) = update {
                defaultNet = network
                caps = c
            }
            // A late onLost / blocked change for a previous default network is ignored.
            override fun onLost(network: Network) = update {
                if (network == defaultNet) {
                    defaultNet = null
                    caps = null
                    blocked = false
                }
            }
            // Doze / App Standby / data saver: the network exists but this app can't use it.
            override fun onBlockedStatusChanged(network: Network, b: Boolean) = update {
                if (network == defaultNet) blocked = b
            }
        })
        val req = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        cm.registerNetworkCallback(req, object : ConnectivityManager.NetworkCallback() {
            override fun onCapabilitiesChanged(network: Network, c: NetworkCapabilities) = update { physical[network] = c }
            override fun onLost(network: Network) = update { physical.remove(network) }
        })
        registered = true
    }

    private fun isPhysical(c: NetworkCapabilities) =
        c.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
            !c.hasTransport(NetworkCapabilities.TRANSPORT_VPN)

    private fun unmeteredLocal(c: NetworkCapabilities) =
        c.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED) &&
            (c.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) || c.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET))

    private fun metered(c: NetworkCapabilities): Boolean {
        if (c.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)) return false
        if (!c.hasTransport(NetworkCapabilities.TRANSPORT_VPN)) return true
        return physical.values.none { unmeteredLocal(it) }
    }

    @Synchronized
    private fun update(f: () -> Unit) {
        f()
        report()
    }

    private fun report() {
        val c = caps
        val connected = !blocked && c?.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) == true
        val metered = c != null && metered(c)
        val now = Pair(connected, metered)
        if (now == last) return
        last = now
        val vpn = c?.hasTransport(NetworkCapabilities.TRANSPORT_VPN) == true
        Log.i(TAG, "network: connected=$connected metered=$metered" + (if (vpn) " (VPN)" else "") +
            if (blocked) " (blocked for this app)" else "")
        try {
            NativeBridge.nativeOnNetwork(connected, metered)
        } catch (e: Throwable) {
            Log.w(TAG, "nativeOnNetwork: $e")
        }
    }
}

package app.plexoffline

import android.util.Log
import okhttp3.Interceptor
import okhttp3.OkHttpClient
import java.util.concurrent.TimeUnit

/**
 * The HTTP client for streams and remote subtitles.
 *
 * Redirects are followed, but the Plex token (sent as a request header) only goes to the
 * host the request was made for: a hop to another host, or from https down to http, gets the
 * request without `X-Plex-Token`. Never log URLs or headers here (they may carry the token).
 */
object PlayerHttp {
    private const val TAG = "PlexOffline"
    const val TOKEN_HEADER = "X-Plex-Token"

    /** Drops [TOKEN_HEADER] from redirected requests that leave the original origin. */
    val stripTokenOnForeignRedirect = Interceptor { chain ->
        val req = chain.request()
        val orig = chain.call().request().url
        val hop = req.url
        val foreign = !hop.host.equals(orig.host, ignoreCase = true) || (orig.isHttps && !hop.isHttps)
        if (foreign && req.header(TOKEN_HEADER) != null) {
            Log.i(TAG, "player: redirect to another host; not sending the Plex token")
            chain.proceed(req.newBuilder().removeHeader(TOKEN_HEADER).build())
        } else {
            chain.proceed(req)
        }
    }

    val client: OkHttpClient by lazy {
        OkHttpClient.Builder()
            .connectTimeout(15, TimeUnit.SECONDS)
            .readTimeout(30, TimeUnit.SECONDS)
            .followRedirects(true)
            .followSslRedirects(true)
            // A network interceptor sees every redirect hop.
            .addNetworkInterceptor(stripTokenOnForeignRedirect)
            .build()
    }
}

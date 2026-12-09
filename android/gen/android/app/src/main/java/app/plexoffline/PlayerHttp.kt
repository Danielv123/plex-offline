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

    /**
     * The client for files that are still downloading (source "partial"): the core's range
     * server on 127.0.0.1 answers a request for bytes that haven't arrived yet with its
     * headers at once and then holds the body, without keep-alive bytes, until the download
     * fetched that region (it goes there first). So no read or call timeout: a slow download
     * means buffering, never a failed request. No token, no redirects.
     */
    val partialClient: OkHttpClient by lazy {
        OkHttpClient.Builder()
            .connectTimeout(10, TimeUnit.SECONDS)
            .readTimeout(0, TimeUnit.MILLISECONDS)
            .writeTimeout(10, TimeUnit.SECONDS)
            .callTimeout(0, TimeUnit.MILLISECONDS)
            .followRedirects(false)
            .followSslRedirects(false)
            .build()
    }
}

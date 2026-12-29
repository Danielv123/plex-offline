package app.plexoffline

import android.app.Activity
import android.app.Application
import android.app.PendingIntent
import android.os.Handler
import android.os.Looper
import androidx.activity.result.ActivityResult
import androidx.activity.result.contract.ActivityResultContracts.StartIntentSenderForResult
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.LiveData
import androidx.lifecycle.MutableLiveData
import androidx.lifecycle.SavedStateHandle
import com.google.android.gms.auth.api.identity.AuthorizationResult
import com.google.android.gms.auth.api.identity.Identity
import com.google.android.gms.common.ConnectionResult
import com.google.android.gms.common.api.ApiException
import com.google.android.gms.common.api.CommonStatusCodes
import java.io.Serializable

/** Holds the interactive Google request across rotation. Only the requested options
 * survive process recreation while the account picker is showing. */
internal class VideoConnection(app: Application, private val saved: SavedStateHandle) : AndroidViewModel(app) {
    data class Request(val devices: Boolean, val write: Boolean, val playlist: Boolean, val reporting: Boolean) : Serializable

    sealed interface Step
    object Idle : Step
    object Setup : Step
    class Requesting : Step
    class Consent(val pending: PendingIntent) : Step
    object Waiting : Step
    object Checking : Step
    class Connected(val request: Request) : Step
    class Failed(val request: Request, val issue: Issue, val code: Int? = null) : Step

    enum class Issue(val detail: String) {
        INCOMPLETE("Google returned without granting access. If you selected an account, check Google setup."),
        CLIENT("Check the Android OAuth client for this app in Google Cloud."),
        SERVICES("Check that Google Play services is installed and up to date."),
        NETWORK("Could not reach Google. Check your connection and try again."),
        PERMISSION("Google did not grant the requested permissions. Try again and allow access."),
        API_DISABLED("Enable YouTube Data API v3 in the project that owns this Android client."),
        QUOTA("The YouTube project has reached its quota. Try again later."),
        CHANNEL("Choose a Google account with a YouTube channel."),
        ACCOUNT("Select the YouTube account already connected to this device."),
        ACCESS("Check the YouTube API, OAuth client and test users in Google Cloud."),
        LIBRARY("Could not connect the video library. Try again.")
    }

    private val main = Handler(Looper.getMainLooper())
    private val current = MutableLiveData<Step>(if (saved.contains("picker")) Waiting else Idle)
    val step: LiveData<Step> = current
    val busy get() = when (current.value) {
        is Requesting, is Consent, Waiting, Checking -> true
        else -> false
    }

    fun setup() {
        if (!busy) current.value = Setup
    }

    fun start(request: Request) {
        if (busy) return
        val attempt = Requesting()
        current.value = attempt
        val task = try {
            Identity.getAuthorizationClient(getApplication<Application>())
                .authorize(VideoAccount.request(request.devices, request.write))
        } catch (_: Exception) {
            return fail(request, Issue.SERVICES)
        }
        main.postDelayed({
            if (current.value === attempt) fail(request, Issue.NETWORK, CommonStatusCodes.TIMEOUT)
        }, 30_000)
        task.addOnCompleteListener {
            if (current.value !== attempt) return@addOnCompleteListener
            main.removeCallbacksAndMessages(null)
            if (it.isCanceled) return@addOnCompleteListener fail(request, Issue.INCOMPLETE)
            if (!it.isSuccessful) return@addOnCompleteListener googleError(request, it.exception)
            val result = it.result
            if (result.hasResolution()) {
                val pending = result.pendingIntent ?: return@addOnCompleteListener fail(request, Issue.SERVICES)
                saved["picker"] = request
                current.value = Consent(pending)
            } else {
                accept(request, result)
            }
        }
    }

    fun launch(launchPicker: (PendingIntent) -> Unit) {
        val pending = (current.value as? Consent)?.pending ?: return
        current.value = Waiting
        try {
            launchPicker(pending)
        } catch (_: Exception) {
            saved.remove<Request>("picker")?.let { fail(it, Issue.SERVICES) }
        }
    }

    fun returned(result: ActivityResult) {
        val request = saved.remove<Request>("picker") ?: return
        val data = result.data ?: return fail(request, Issue.INCOMPLETE)
        if (data.hasExtra(StartIntentSenderForResult.EXTRA_SEND_INTENT_EXCEPTION)) {
            return fail(request, Issue.SERVICES)
        }
        // Google can return an ApiException in a canceled result. Decode it before
        // classifying cancellation, but never use a grant after cancellation.
        val grant = try {
            Identity.getAuthorizationClient(getApplication<Application>()).getAuthorizationResultFromIntent(data)
        } catch (e: Exception) {
            return googleError(request, e)
        }
        if (result.resultCode != Activity.RESULT_OK) return fail(request, Issue.INCOMPLETE)
        accept(request, grant)
    }

    private fun accept(request: Request, result: AuthorizationResult) {
        val token = try {
            VideoAccount.grant(result, request.devices, request.write)
        } catch (_: Exception) {
            return fail(request, Issue.PERMISSION)
        }
        current.value = Checking
        val ctx = getApplication<Application>()
        VideoAccount.network.execute {
            val outcome = runCatching {
                when {
                    request.reporting -> VideoAccount.call(ctx, "enable_report", token)
                    request.playlist -> VideoAccount.call(ctx, "enable_playlist", token)
                    else -> VideoAccount.call(ctx, "connect", token) { put("devices", request.devices) }
                }
                // The user can leave the hub before the next foreground refresh.
                if (request.devices || request.write) VideoSyncWorker.enable(ctx, true)
            }
            main.post {
                if (current.value !== Checking) return@post
                val error = outcome.exceptionOrNull()
                if (error != null) return@post fail(request, accountIssue((error as? VideoAccount.Problem)?.reason))
                VideoDiagnostics.apiSignIn = VideoDiagnostics.Status(Result.CONNECTED)
                current.value = Connected(request)
            }
        }
    }

    private fun googleError(request: Request, e: Exception?) {
        val code = (e as? ApiException)?.statusCode
        fail(request, googleIssue(code), code)
    }

    private fun fail(request: Request, issue: Issue, code: Int? = null) {
        VideoDiagnostics.apiSignIn = VideoDiagnostics.Status(issue, code)
        current.value = Failed(request, issue, code)
    }

    fun acknowledge() {
        if (!busy) current.value = Idle
    }

    override fun onCleared() {
        main.removeCallbacksAndMessages(null)
        current.value = Idle
    }

    enum class Result { CONNECTED, DISCONNECTED }

    companion object {
        fun googleIssue(code: Int?) = when (code) {
            CommonStatusCodes.DEVELOPER_ERROR -> Issue.CLIENT
            CommonStatusCodes.NETWORK_ERROR, CommonStatusCodes.TIMEOUT -> Issue.NETWORK
            CommonStatusCodes.CANCELED, 12501 -> Issue.INCOMPLETE
            ConnectionResult.SERVICE_DISABLED, ConnectionResult.SERVICE_MISSING,
            ConnectionResult.SERVICE_VERSION_UPDATE_REQUIRED -> Issue.SERVICES
            else -> Issue.ACCESS
        }

        fun accountIssue(reason: String?) = when (reason) {
            "Cannot reach Google", "Connection interrupted" -> Issue.NETWORK
            "Choose a YouTube channel" -> Issue.CHANNEL
            "Select the connected YouTube account", "Disconnect the previous account first" -> Issue.ACCOUNT
            "YouTube Data API disabled" -> Issue.API_DISABLED
            "YouTube quota exceeded" -> Issue.QUOTA
            "Check Google API access and quota", "Reconnect your YouTube account" -> Issue.ACCESS
            else -> Issue.LIBRARY
        }
    }
}

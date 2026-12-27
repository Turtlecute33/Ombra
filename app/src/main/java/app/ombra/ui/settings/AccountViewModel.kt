package app.ombra.ui.settings

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import app.ombra.data.CoreRequestException
import app.ombra.data.CoreSource
import app.ombra.data.TunnelControl
import app.ombra.data.refreshAccountUntilActive
import app.ombra.data.revealAccountNumber
import app.ombra.ipc.IpcError
import app.ombra.ipc.Request
import app.ombra.ui.LINK_NOT_OPENED
import app.ombra.ui.stopForLink
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch

/**
 * The Account page. The account number stays in this ViewModel only while it shows: [hideNumber]
 * runs when the screen stops, and the ViewModel goes when the page closes.
 */
class AccountViewModel(
    private val core: CoreSource,
    private val nowSeconds: () -> Long = { System.currentTimeMillis() / 1000 },
) : ViewModel() {
    val account: StateFlow<AccountSummary> = core.status
        .map { accountSummary(it?.account, nowSeconds()) }
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(STOP_TIMEOUT_MS), accountSummary(core.status.value?.account, nowSeconds()))

    /** The full account number while the user wants to see it. */
    var number by mutableStateOf<String?>(null)
        private set

    /** Code of the last failed request (see [app.ombra.ui.requestErrorText]). */
    var errorCode by mutableStateOf<String?>(null)
        private set

    /** Reveal, payment link, log out or delete is running. */
    var busy by mutableStateOf(false)
        private set

    var refreshing by mutableStateOf(false)
        private set

    /** The payment page was open in the browser; the account info is refreshed on return, until that refresh ends. */
    private var paymentOpen = false
    private var refreshJob: Job? = null

    /**
     * The user confirmed the screen lock in this visit (DESIGN §10): one prompt before the first
     * reveal, copy, payment link or deletion. The visit ends when the screen stops ([endVisit]).
     */
    var unlocked = false
        private set

    fun onUnlocked() {
        unlocked = true
    }

    /** An answer that comes after the visit ended is dropped: the next visit starts with a prompt. */
    fun reveal() = launchRequest { number = requireNumber().takeIf { unlocked } }

    fun hideNumber() {
        number = null
    }

    /** The screen stopped (the app went to the background, or the payment page opened). */
    fun endVisit() {
        hideNumber()
        unlocked = false
        refreshJob?.cancel()
        refreshing = false
    }

    /**
     * Gets the number for the payment link, then [open]s it. The number goes into the URL fragment:
     * the browser does not send it, but its history keeps it (the screen says so). [stop] is the tunnel
     * when the user agreed to stop it for the page (see [stopForLink]), else null.
     */
    fun addTime(stop: TunnelControl? = null, open: (String) -> Unit) = launchRequest {
        val account = requireNumber()
        // As in [reveal]: an answer after the visit ended opens nothing.
        if (!unlocked) return@launchRequest
        if (stop != null) {
            core.stopForLink(stop)
            // The tunnel is off now, so this one is not silent.
            if (!unlocked) throw CoreRequestException(LINK_NOT_OPENED)
        }
        paymentOpen = true
        open(account)
    }

    /** Call when the screen resumes: after the payment page, the account info may have changed. */
    fun onResumed() {
        if (!paymentOpen) return
        launchRefresh {
            core.refreshAccountUntilActive()
            paymentOpen = false
        }
    }

    /** Asks the Obscura API for the account info; only on user action or after the payment page. */
    fun refresh() {
        if (!refreshing) launchRefresh { core.request(Request.RefreshAccount) }
    }

    /** One refresh at a time: a new one replaces the old one. A cancelled one changes nothing any more. */
    private fun launchRefresh(block: suspend () -> Unit) {
        refreshJob?.cancel()
        refreshing = true
        refreshJob = viewModelScope.launch {
            try {
                block()
            } catch (e: CoreRequestException) {
                errorCode = e.code
            }
            refreshing = false
        }
    }

    /** The core disconnects first; onboarding follows with the next status. */
    fun logout() = launchRequest { core.request(Request.Logout) }

    /** Deletes the account on the server, then logs out. */
    fun deleteAccount() = launchRequest { core.request(Request.DeleteAccount) }

    fun errorShown() {
        errorCode = null
    }

    private suspend fun requireNumber(): String =
        number ?: core.revealAccountNumber() ?: throw CoreRequestException(IpcError.BAD_RESPONSE)

    private fun launchRequest(block: suspend () -> Unit) {
        if (busy) return
        busy = true
        errorCode = null
        viewModelScope.launch {
            try {
                block()
            } catch (e: CoreRequestException) {
                errorCode = e.code
            } finally {
                busy = false
            }
        }
    }

    private companion object {
        const val STOP_TIMEOUT_MS = 5_000L
    }
}

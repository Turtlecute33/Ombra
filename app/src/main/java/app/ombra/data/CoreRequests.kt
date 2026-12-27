package app.ombra.data

import app.ombra.core.model.ServiceStatus
import app.ombra.core.model.TrafficStats
import app.ombra.core.model.parseJsonString
import app.ombra.ipc.IpcError
import app.ombra.ipc.IpcJson
import app.ombra.ipc.Request
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.serialization.DeserializationStrategy
import kotlin.time.Duration.Companion.seconds

// Typed wrappers of CoreSource.request. Each throws CoreRequestException.

private const val ACCOUNT_TRIES = 5
private val ACCOUNT_RETRY = 3.seconds

suspend fun CoreSource.trafficStats(): TrafficStats = decode(TrafficStats.serializer(), request(Request.TrafficStats))

/** Free trial availability. Calls the Obscura API: only on user action. */
suspend fun CoreSource.serviceStatus(): ServiceStatus = decode(ServiceStatus.serializer(), request(Request.ServiceStatus))

/** Creates and logs in to a new account; returns its number. Calls the Obscura API. */
suspend fun CoreSource.createAccount(referral: Boolean): String =
    stringResult(request(Request.CreateAccount(referral))) ?: throw CoreRequestException(IpcError.BAD_RESPONSE)

/** The full account number, or null when logged out. Only on explicit user action. */
suspend fun CoreSource.revealAccountNumber(): String? = stringResult(request(Request.RevealAccountNumber))

/**
 * Asks the Obscura API for the account info until the account is active, at most [ACCOUNT_TRIES] times: a payment can
 * settle a moment after the user leaves the payment page. Only after that page. Throws the error of the last try.
 */
suspend fun CoreSource.refreshAccountUntilActive() {
    repeat(ACCOUNT_TRIES) { index ->
        try {
            request(Request.RefreshAccount)
        } catch (e: CoreRequestException) {
            if (index == ACCOUNT_TRIES - 1) throw e
            // The status still holds the old info, which says nothing about the payment.
            delay(ACCOUNT_RETRY)
            return@repeat
        }
        // The info comes with a status push, apart from the reply.
        val active = withTimeoutOrNull(ACCOUNT_RETRY) { status.first { it?.account?.accountInfo?.active == true } }
        if (active != null) return
    }
}

/**
 * Creates a debug bundle and returns the absolute path of the zip. Only after the consent screen:
 * the core probes the network and collects logs.
 */
suspend fun CoreSource.createDebugBundle(feedback: String?): String =
    stringResult(request(Request.CreateDebugBundle(feedback))) ?: throw CoreRequestException(IpcError.BAD_RESPONSE)

/** A result that is one JSON string or null. */
private fun stringResult(json: String): String? = try {
    parseJsonString(json)
} catch (e: IllegalArgumentException) {
    throw CoreRequestException(IpcError.BAD_RESPONSE)
}

internal fun <T> decode(deserializer: DeserializationStrategy<T>, json: String): T = try {
    IpcJson.decodeFromString(deserializer, json)
} catch (e: IllegalArgumentException) {
    // SerializationException is an IllegalArgumentException.
    throw CoreRequestException(IpcError.BAD_RESPONSE)
}

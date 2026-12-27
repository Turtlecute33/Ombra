package app.ombra.ui

import androidx.annotation.StringRes
import app.ombra.R
import app.ombra.core.model.ConnectErrorCode
import app.ombra.core.model.ManagerCmdErrorCode
import app.ombra.data.StartProblem
import app.ombra.ipc.IpcError
import app.ombra.ui.connect.ConnectUiState
import app.ombra.ui.connect.ErrorFix
import app.ombra.ui.connect.Protocol

/** Text for a failed request: a Rust ManagerCmdErrorCode or an [IpcError] code. */
@StringRes
fun requestErrorText(code: String): Int = when (code) {
    IpcError.TIMEOUT -> R.string.request_error_timeout
    IpcError.DISCONNECTED, IpcError.CORE_NOT_READY -> R.string.request_error_core
    IpcError.INVALID_ACCOUNT_NUMBER -> R.string.request_error_invalid_account
    IpcError.NOT_ALLOWED -> R.string.request_error_not_allowed
    LINK_NOT_OPENED -> R.string.link_not_opened
    else -> when (ManagerCmdErrorCode.fromWire(code)) {
        ManagerCmdErrorCode.ApiUnreachable -> R.string.request_error_unreachable
        ManagerCmdErrorCode.ApiRateLimitExceeded -> R.string.request_error_rate_limit
        ManagerCmdErrorCode.ApiSignupLimitExceeded -> R.string.request_error_signup_limit
        ManagerCmdErrorCode.ApiError -> R.string.request_error_api
        ManagerCmdErrorCode.ApiInvalidAccountId -> R.string.request_error_invalid_account
        ManagerCmdErrorCode.ApiNoLongerSupported -> R.string.request_error_too_old
        ManagerCmdErrorCode.ConfigSaveError -> R.string.request_error_save
        else -> R.string.request_error_other
    }
}

/** Text for a connect error; `noRelay` and `other` depend on the relay and the exit that the user chose. */
@StringRes
fun connectErrorText(error: ConnectErrorCode, state: ConnectUiState): Int = when (error) {
    ConnectErrorCode.AccountExpired -> R.string.error_account_expired
    ConnectErrorCode.ApiError -> R.string.error_api
    ConnectErrorCode.ApiRateLimitExceeded -> R.string.error_api_rate_limit
    ConnectErrorCode.ApiUnreachable -> R.string.error_api_unreachable
    ConnectErrorCode.InvalidAccountId -> R.string.error_invalid_account
    ConnectErrorCode.NoAllowedServer ->
        if (state.hostingFix) R.string.error_no_allowed_server_location else R.string.error_no_allowed_server
    ConnectErrorCode.NoInternet -> R.string.error_no_internet
    ConnectErrorCode.NoLongerSupported -> R.string.error_no_longer_supported
    ConnectErrorCode.NoRelay -> when {
        state.relayChosen -> R.string.error_no_relay_chosen
        state.hostingLimitsEntry -> R.string.error_no_relay_hosting
        state.protocol == Protocol.TcpTls -> R.string.error_no_relay_tcp
        else -> R.string.error_no_relay
    }
    ConnectErrorCode.NoSlotsLeft -> R.string.error_no_slots
    ConnectErrorCode.NotLoggedIn -> R.string.error_not_logged_in
    ConnectErrorCode.UdpHandshakeFailed -> R.string.error_udp_handshake
    ConnectErrorCode.Other -> when {
        state.exitGone -> R.string.error_exit_gone
        state.exitServerChosen -> R.string.error_exit_server_chosen
        else -> R.string.error_other
    }
    ConnectErrorCode.Unknown -> R.string.error_other
}

@StringRes
fun fixLabel(fix: ErrorFix): Int = when (fix) {
    ErrorFix.SwitchToStealth -> R.string.fix_switch_to_stealth
    ErrorFix.UseTcpTls -> R.string.fix_use_tcp_tls
    ErrorFix.UseFastestRelay -> R.string.fix_use_fastest_relay
    ErrorFix.UseFastestExit -> R.string.fix_use_fastest_exit
    ErrorFix.OpenAccount -> R.string.fix_open_account
    ErrorFix.UseAllowedLocation -> R.string.fix_use_allowed_location
    ErrorFix.OpenHosting -> R.string.fix_open_hosting
}

@StringRes
fun startProblemText(problem: StartProblem): Int = when (problem) {
    StartProblem.ConsentDenied -> R.string.start_consent_denied
    StartProblem.OtherAlwaysOnVpn -> R.string.start_other_always_on
}

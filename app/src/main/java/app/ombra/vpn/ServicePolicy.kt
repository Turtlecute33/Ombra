package app.ombra.vpn

import android.net.VpnService
import app.ombra.core.model.Status
import app.ombra.core.model.VpnStatus
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.map

/** The decisions of OmbraVpnService and the tile, free of Android state so that JVM tests cover them. */
object ServicePolicy {
    /** What one onStartCommand does. */
    sealed interface Start {
        /** Connect; [useStoredArgs] keeps Rust's last tunnel args instead of the settings' ones. */
        data class Connect(val useStoredArgs: Boolean) : Start

        data object Disconnect : Start

        /** A connect without VPN consent: only an activity can ask for it. */
        data object NeedConsent : Start

        /** A connect of the user without an account: only the app can log in. */
        data object NeedLogin : Start

        /** A restart with nothing to do. */
        data object Stop : Start

        data object Ignore : Start
    }

    /** What a tap on the Quick Settings tile does. */
    enum class TileAction { Connect, Disconnect, OpenApp }

    /** Every start except DISCONNECT (sent with startService) enters the foreground at once. */
    fun needsForeground(action: String?): Boolean = action != OmbraVpnService.ACTION_DISCONNECT

    /**
     * After startForeground failed with [error]: a refused repeat call does not end the foreground state of a running
     * tunnel. A SecurityException does, because the VPN consent is gone.
     */
    fun staysInForeground(error: RuntimeException, inForeground: Boolean): Boolean = inForeground && error !is SecurityException

    /**
     * [inForeground] is false when startForeground failed, which for a VPN app means the consent
     * is missing (VPN apps with consent may start it from the background). [loggedOut] is true only
     * when the core said so: a tunnel without an account connects to nothing and blocks all traffic,
     * and onboarding has no control that stops it. So a connect of the user (tile, shortcut) starts
     * none. A [wanted] tunnel waits for the login already (always-on before a login, P12): it stays.
     */
    fun start(action: String?, inForeground: Boolean, wanted: Boolean, loggedOut: Boolean = false): Start = when (action) {
        OmbraVpnService.ACTION_CONNECT ->
            if (loggedOut && !wanted) Start.NeedLogin else connectOrConsent(inForeground, useStoredArgs = false)
        // Always-on start by the system.
        VpnService.SERVICE_INTERFACE -> connectOrConsent(inForeground, useStoredArgs = true)
        // Also under always-on: the user asked for it. Lockdown then blocks traffic until a connect.
        OmbraVpnService.ACTION_DISCONNECT -> Start.Disconnect
        // Sticky restart after the process died; Rust starts inactive, so connect again if wanted.
        null -> if (wanted) connectOrConsent(inForeground, useStoredArgs = true) else Start.Stop
        else -> Start.Ignore
    }

    /**
     * A start that asks for a tunnel. When the core cannot start, the user gets an alert for it, so
     * that an always-on user knows that the VPN does not protect them (OMBRA-SEC-004).
     */
    fun wantsTunnel(start: Start): Boolean = start is Start.Connect || start == Start.NeedConsent

    /**
     * A new Rust init only after a Keystore failure that may pass (OMBRA-SEC-004): the config key is
     * read before Rust starts. Never after a missing library or a Rust error, and never a second
     * initialize of Rust.
     */
    fun retryInit(ready: Boolean, rustInitialized: Boolean, keystoreFailed: Boolean): Boolean =
        keystoreFailed && !ready && !rustInitialized

    /** One value for each login that happens while this process runs, not for an account that is there at its start. */
    fun logins(status: Flow<Status?>): Flow<Boolean> =
        status.filterNotNull().map { it.isLoggedIn }.distinctUntilChanged().drop(1).filter { it }

    /** The service goes once the tunnel is down and nobody wants it. A null status is not known yet. */
    fun shouldStop(status: Status?, wanted: Boolean): Boolean = !wanted && status?.vpnStatus is VpnStatus.Disconnected

    /**
     * Under always-on the system owns the tunnel, so the tile opens the app instead of disconnecting.
     * [loggedOut], when the core said so, opens the app too: the user has to log in first (see [start]).
     */
    fun tileAction(view: StatusView, loggedOut: Boolean = false): TileAction = when {
        !view.tunnelInUse -> if (loggedOut) TileAction.OpenApp else TileAction.Connect
        view.canDisconnect -> TileAction.Disconnect
        else -> TileAction.OpenApp
    }

    private fun connectOrConsent(inForeground: Boolean, useStoredArgs: Boolean): Start =
        if (inForeground) Start.Connect(useStoredArgs) else Start.NeedConsent
}

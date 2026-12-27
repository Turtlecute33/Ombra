package app.ombra.vpn

import android.net.VpnService
import app.ombra.core.model.Status
import app.ombra.core.model.VpnStatus
import app.ombra.vpn.ServicePolicy.Start
import app.ombra.vpn.ServicePolicy.TileAction
import app.ombra.vpn.StatusView.Phase
import kotlinx.coroutines.flow.count
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class ServicePolicyTest {
    private fun status(vpn: VpnStatus) = Status(version = "v1", vpnStatus = vpn)

    @Test
    fun everyStartButDisconnectEntersTheForeground() {
        assertTrue(ServicePolicy.needsForeground(OmbraVpnService.ACTION_CONNECT))
        assertTrue(ServicePolicy.needsForeground(VpnService.SERVICE_INTERFACE))
        assertTrue(ServicePolicy.needsForeground(null))
        assertFalse(ServicePolicy.needsForeground(OmbraVpnService.ACTION_DISCONNECT))
    }

    @Test
    fun connectUsesTheSettingsArgs() {
        assertEquals(Start.Connect(useStoredArgs = false), ServicePolicy.start(OmbraVpnService.ACTION_CONNECT, inForeground = true, wanted = false))
    }

    @Test
    fun alwaysOnStartKeepsTheStoredArgs() {
        assertEquals(Start.Connect(useStoredArgs = true), ServicePolicy.start(VpnService.SERVICE_INTERFACE, inForeground = true, wanted = false))
    }

    @Test
    fun stickyRestartReconnectsOnlyWhenWanted() {
        // PackageReplacedReceiver's restore start uses this branch too (OmbraVpnService.restoreIntent has no action).
        assertEquals(Start.Connect(useStoredArgs = true), ServicePolicy.start(null, inForeground = true, wanted = true))
        assertEquals(Start.Stop, ServicePolicy.start(null, inForeground = true, wanted = false))
    }

    @Test
    fun connectWithoutForegroundNeedsConsent() {
        assertEquals(Start.NeedConsent, ServicePolicy.start(OmbraVpnService.ACTION_CONNECT, inForeground = false, wanted = false))
        assertEquals(Start.NeedConsent, ServicePolicy.start(VpnService.SERVICE_INTERFACE, inForeground = false, wanted = true))
        assertEquals(Start.NeedConsent, ServicePolicy.start(null, inForeground = false, wanted = true))
    }

    @Test
    fun aConnectOfTheUserWithoutAnAccountStartsNoTunnel() {
        fun start(action: String?, wanted: Boolean) = ServicePolicy.start(action, inForeground = true, wanted, loggedOut = true)
        assertEquals(Start.NeedLogin, start(OmbraVpnService.ACTION_CONNECT, wanted = false))
        assertFalse(ServicePolicy.wantsTunnel(Start.NeedLogin))
        // Always-on before a login keeps the TUN that blocks all traffic, also after a tap on the shortcut.
        assertEquals(Start.Connect(useStoredArgs = true), start(VpnService.SERVICE_INTERFACE, wanted = false))
        assertEquals(Start.Connect(useStoredArgs = true), start(null, wanted = true))
        assertEquals(Start.Connect(useStoredArgs = false), start(OmbraVpnService.ACTION_CONNECT, wanted = true))
    }

    @Test
    fun onlyALoginWhileTheProcessRunsClearsTheAlert() = runTest {
        val loggedOut = status(VpnStatus.Disconnected)
        val loggedIn = loggedOut.copy(accountId = "x")
        // A process that starts with an account keeps the alert that asks for the VPN permission.
        assertEquals(0, ServicePolicy.logins(flowOf(null, loggedIn, loggedIn.copy(version = "v2"))).count())
        assertEquals(0, ServicePolicy.logins(flowOf(null, loggedOut)).count())
        assertEquals(2, ServicePolicy.logins(flowOf(null, loggedOut, loggedIn, loggedIn.copy(version = "v2"), loggedOut, loggedIn)).count())
    }

    @Test
    fun aRefusedRepeatCallKeepsTheForegroundButALostConsentDoesNot() {
        // ForegroundServiceStartNotAllowedException is an IllegalStateException.
        assertTrue(ServicePolicy.staysInForeground(IllegalStateException(), inForeground = true))
        assertFalse(ServicePolicy.staysInForeground(IllegalStateException(), inForeground = false))
        assertFalse(ServicePolicy.staysInForeground(SecurityException(), inForeground = true))
    }

    @Test
    fun disconnectNeedsNoForeground() {
        assertEquals(Start.Disconnect, ServicePolicy.start(OmbraVpnService.ACTION_DISCONNECT, inForeground = false, wanted = true))
    }

    @Test
    fun unknownActionsAreIgnored() {
        assertEquals(Start.Ignore, ServicePolicy.start("org.example.OTHER", inForeground = true, wanted = true))
    }

    @Test
    fun stopsOnlyWhenDisconnectedAndNotWanted() {
        assertTrue(ServicePolicy.shouldStop(status(VpnStatus.Disconnected), wanted = false))
        assertFalse(ServicePolicy.shouldStop(status(VpnStatus.Disconnected), wanted = true))
        assertFalse(ServicePolicy.shouldStop(status(VpnStatus.Connecting()), wanted = false))
        // Before the first status Rust's state is not known yet.
        assertFalse(ServicePolicy.shouldStop(null, wanted = false))
    }

    @Test
    fun initIsTriedAgainOnlyAfterAKeystoreFailure() {
        assertTrue(ServicePolicy.retryInit(ready = false, rustInitialized = false, keystoreFailed = true))
        // A missing library or a Rust error does not pass.
        assertFalse(ServicePolicy.retryInit(ready = false, rustInitialized = false, keystoreFailed = false))
        // Never a second Rust initialize.
        assertFalse(ServicePolicy.retryInit(ready = false, rustInitialized = true, keystoreFailed = true))
        assertFalse(ServicePolicy.retryInit(ready = true, rustInitialized = true, keystoreFailed = false))
    }

    @Test
    fun onlyAStartThatAsksForATunnelGetsTheCannotStartAlert() {
        assertTrue(ServicePolicy.wantsTunnel(Start.Connect(useStoredArgs = true)))
        assertTrue(ServicePolicy.wantsTunnel(Start.NeedConsent))
        assertFalse(ServicePolicy.wantsTunnel(Start.Disconnect))
        assertFalse(ServicePolicy.wantsTunnel(Start.Stop))
        assertFalse(ServicePolicy.wantsTunnel(Start.Ignore))
    }

    @Test
    fun tileConnectsDisconnectsOrOpensTheApp() {
        assertEquals(TileAction.Connect, ServicePolicy.tileAction(StatusView(Phase.NotProtected)))
        assertEquals(TileAction.Disconnect, ServicePolicy.tileAction(StatusView(Phase.Protected, canDisconnect = true)))
        assertEquals(TileAction.Disconnect, ServicePolicy.tileAction(StatusView(Phase.Failed, canDisconnect = true)))
        // Always-on: the system owns the tunnel.
        assertEquals(TileAction.OpenApp, ServicePolicy.tileAction(StatusView(Phase.Connecting, canDisconnect = false)))
        // Logged out: the app asks for the login. A tunnel that is up can still be stopped.
        assertEquals(TileAction.OpenApp, ServicePolicy.tileAction(StatusView(Phase.NotProtected), loggedOut = true))
        assertEquals(TileAction.Disconnect, ServicePolicy.tileAction(StatusView(Phase.Failed, canDisconnect = true), loggedOut = true))
    }
}

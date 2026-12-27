package app.ombra.ui

import app.ombra.core.model.ConnectErrorCode
import app.ombra.core.model.VpnStatus
import app.ombra.ui.connect.connected
import app.ombra.ui.connect.connecting
import app.ombra.ui.connect.status
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.currentTime
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertIs
import kotlin.test.assertTrue

@OptIn(ExperimentalCoroutinesApi::class)
class LinksTest {
    private val core = FakeCore()

    @Test
    fun aLinkAsksFirstOnlyWhileTheTunnelCannotConnect() {
        assertTrue(linkBlocked(status(connecting(ConnectErrorCode.AccountExpired))))
        assertTrue(linkBlocked(status(connecting(ConnectErrorCode.NoInternet, reconnecting = true))))
        // A normal connect or a handover takes a moment: the page loads after it.
        assertFalse(linkBlocked(status(connecting())))
        assertFalse(linkBlocked(status(connecting(reconnecting = true))))
        assertFalse(linkBlocked(status(VpnStatus.Disconnected)))
        assertFalse(linkBlocked(status(connected())))
        assertFalse(linkBlocked(null))
    }

    @Test
    fun theTunnelIsDownBeforeTheLinkOpens() = runTest {
        core.status.value = status(connecting(ConnectErrorCode.AccountExpired))
        val tunnel = FakeTunnel(core, backgroundScope)
        core.stopForLink(tunnel)
        assertEquals(1, tunnel.disconnects)
        assertIs<VpnStatus.Disconnected>(core.status.value?.vpnStatus)
    }

    @Test
    fun aTunnelThatDoesNotStopHoldsTheLinkForAFewSecondsOnly() = runTest {
        core.status.value = status(connecting(ConnectErrorCode.AccountExpired))
        core.stopForLink(FakeTunnel(core, backgroundScope, stopMs = null))
        assertEquals(5_000, currentTime)
    }

    @Test
    fun theLinkWaitsForTheEndOfTheTunnelNotOfItsError() = runTest {
        core.status.value = status(connecting(ConnectErrorCode.AccountExpired))
        backgroundScope.launch {
            delay(100)
            core.status.value = status(connecting())
        }
        core.stopForLink(FakeTunnel(core, backgroundScope, stopMs = 300))
        assertIs<VpnStatus.Disconnected>(core.status.value?.vpnStatus)
    }

    @Test
    fun aTunnelThatCameUpMeanwhileStays() = runTest {
        core.status.value = status(connected())
        val tunnel = FakeTunnel(core, backgroundScope)
        core.stopForLink(tunnel)
        assertEquals(0, tunnel.disconnects)
    }
}

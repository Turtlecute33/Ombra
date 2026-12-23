package app.ombra.ui.connect

import app.ombra.R
import app.ombra.core.model.ConnectErrorCode
import app.ombra.core.model.ExitSelector
import app.ombra.core.model.OneExit
import app.ombra.core.model.RelaySelector
import app.ombra.core.model.TransportKind
import app.ombra.core.model.TunnelArgs
import app.ombra.core.model.TunnelMode
import app.ombra.core.model.VpnStatus
import app.ombra.ipc.Settings
import app.ombra.ui.connectErrorText
import app.ombra.ui.components.Hop
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class ConnectStateTest {
    private fun state(
        vpn: VpnStatus?,
        settings: Settings = Settings(),
        pending: PendingAction? = null,
        error: ConnectErrorCode? = null,
        active: Boolean? = true,
    ) = connectUiState(vpn?.let { status(it, active) }, settings, listOf(stockholm), listOf(amsterdam), pending, error)

    @Test
    fun phaseFollowsTheCoreStatus() {
        assertEquals(ConnectPhase.Loading, state(null).phase)
        assertEquals(ConnectPhase.Disconnected, state(VpnStatus.Disconnected).phase)
        assertEquals(ConnectPhase.Connecting, state(connecting()).phase)
        assertEquals(ConnectPhase.Reconnecting, state(connecting(reconnecting = true)).phase)
        assertEquals(ConnectPhase.Connected, state(connected()).phase)
    }

    @Test
    fun pendingActionsShowAtOnce() {
        assertEquals(ConnectPhase.Connecting, state(VpnStatus.Disconnected, pending = PendingAction.Connect).phase)
        assertEquals(ConnectPhase.Disconnecting, state(connected(), pending = PendingAction.Disconnect).phase)
        assertEquals(ConnectPhase.Disconnecting, state(connecting(), pending = PendingAction.Disconnect).phase)
        // A finished disconnect wins over a stale pending action.
        assertEquals(ConnectPhase.Disconnected, state(VpnStatus.Disconnected, pending = PendingAction.Disconnect).phase)
    }

    @Test
    fun pendingActionIsDoneWhenTheCoreCatchesUp() {
        assertFalse(PendingAction.Connect.isDone(VpnStatus.Disconnected))
        assertTrue(PendingAction.Connect.isDone(connecting()))
        assertTrue(PendingAction.Connect.isDone(connected()))
        assertFalse(PendingAction.Disconnect.isDone(connected()))
        assertTrue(PendingAction.Disconnect.isDone(VpnStatus.Disconnected))
    }

    @Test
    fun connectedRouteShowsTheRealHops() {
        val s = state(connected(TransportKind.WireguardUdp))
        assertEquals(Hop("nl", "Amsterdam"), s.entry)
        assertEquals(Hop("se", "Stockholm", "Mullvad"), s.exit)
        assertEquals(Protocol.Speed, s.protocol)
    }

    @Test
    fun idleRouteShowsTheChoiceFromSettings() {
        val automatic = state(VpnStatus.Disconnected)
        assertTrue(automatic.entry.isAutomatic)
        assertTrue(automatic.exit.isAutomatic)
        assertEquals(Protocol.Stealth, automatic.protocol)

        val chosen = state(
            VpnStatus.Disconnected,
            Settings(
                exit = ExitSelector.City("se", "sto"),
                relay = RelaySelector.Country("de"),
                mode = TunnelMode.TcpTls,
            ),
        )
        assertEquals(Hop("se", "Stockholm"), chosen.exit)
        assertEquals(Hop("de"), chosen.entry)
        assertEquals(Protocol.TcpTls, chosen.protocol)
        assertTrue(chosen.relayChosen)
    }

    @Test
    fun serversAreFoundByIdAndUnknownOnesKeepTheirId() {
        val known = state(VpnStatus.Disconnected, Settings(exit = ExitSelector.Exit("se-sto-001")))
        assertEquals(Hop("se", "Stockholm", "se-sto-001"), known.exit)
        val unknown = state(VpnStatus.Disconnected, Settings(relay = RelaySelector.Relay("gone")))
        assertEquals(Hop(detail = "gone"), unknown.entry)
        assertFalse(unknown.entry.isAutomatic)
    }

    @Test
    fun connectingRouteUsesTheTunnelArgsOfTheAttempt() {
        val args = TunnelArgs(exit = ExitSelector.Country("ch"), mode = TunnelMode.WireguardUdp, udpMtu = 1280)
        val s = state(connecting(args = args), Settings(exit = ExitSelector.Any))
        assertEquals(Hop("ch"), s.exit)
        assertEquals(Protocol.Speed, s.protocol)
    }

    @Test
    fun accountAndErrorPassThrough() {
        assertTrue(state(VpnStatus.Disconnected, active = false).accountInactive)
        assertFalse(state(VpnStatus.Disconnected, active = null).accountInactive)
        assertEquals(ConnectErrorCode.NoRelay, state(connecting(ConnectErrorCode.NoRelay), error = ConnectErrorCode.NoRelay).error)
        assertNull(state(connecting(ConnectErrorCode.NoRelay)).error)
    }

    @Test
    fun fixesDependOnTheContext() {
        val idle = state(VpnStatus.Disconnected)
        assertEquals(ErrorFix.SwitchToStealth, fixFor(ConnectErrorCode.UdpHandshakeFailed, idle))
        assertEquals(ErrorFix.UseTcpTls, fixFor(ConnectErrorCode.NoRelay, idle))
        val pinned = state(VpnStatus.Disconnected, Settings(relay = RelaySelector.Relay("relay-nl-1")))
        assertEquals(ErrorFix.UseFastestRelay, fixFor(ConnectErrorCode.NoRelay, pinned))
        val tcp = state(VpnStatus.Disconnected, Settings(mode = TunnelMode.TcpTls))
        assertNull(fixFor(ConnectErrorCode.NoRelay, tcp))
        assertEquals(ErrorFix.OpenAccount, fixFor(ConnectErrorCode.AccountExpired, idle))
        assertNull(fixFor(ConnectErrorCode.Other, idle))
    }

    @Test
    fun chosenExitThatLeftTheListGetsItsOwnFix() {
        fun chosen(exit: ExitSelector) = state(VpnStatus.Disconnected, Settings(exit = exit))
        listOf(ExitSelector.Any, ExitSelector.Country("se"), ExitSelector.City("se", "sto"), ExitSelector.Exit("se-sto-001")).forEach {
            assertFalse(chosen(it).exitGone, "$it")
        }
        listOf(ExitSelector.Country("no"), ExitSelector.City("se", "got"), ExitSelector.Exit("se-sto-002")).forEach {
            assertTrue(chosen(it).exitGone, "$it")
            assertEquals(ErrorFix.UseFastestExit, fixFor(ConnectErrorCode.Other, chosen(it)))
        }
        assertEquals(R.string.error_exit_gone, connectErrorText(ConnectErrorCode.Other, chosen(ExitSelector.Exit("se-sto-002"))))
        // No list yet: nothing is known about the choice.
        val noList = connectUiState(status(VpnStatus.Disconnected), Settings(exit = ExitSelector.Exit("se-sto-002")), emptyList(), emptyList(), null, null)
        assertFalse(noList.exitGone)
    }

    @Test
    fun oneChosenServerGetsTheExitFixAlsoWhileItIsListed() {
        fun chosen(exit: ExitSelector) = state(connecting(args = TunnelArgs(exit = exit)))
        val server = chosen(ExitSelector.Exit("se-sto-001"))
        assertFalse(server.exitGone)
        assertEquals(ErrorFix.UseFastestExit, fixFor(ConnectErrorCode.Other, server))
        assertEquals(R.string.error_exit_server_chosen, connectErrorText(ConnectErrorCode.Other, server))
        // Rust tries the other servers of a country or a city by itself.
        listOf(ExitSelector.Any, ExitSelector.Country("se"), ExitSelector.City("se", "sto")).forEach {
            assertNull(fixFor(ConnectErrorCode.Other, chosen(it)), "$it")
            assertEquals(R.string.error_other, connectErrorText(ConnectErrorCode.Other, chosen(it)), "$it")
        }
    }

    @Test
    fun rotationGoesThroughAllServersOfTheCityAndStaysInIt() {
        fun exit(id: String, country: String, city: String) = OneExit(id = id, countryCode = country, cityCode = city, cityName = city)
        val exits = listOf(
            exit("se-sto-003", "se", "sto"),
            exit("se-got-001", "se", "got"),
            exit("se-sto-002", "se", "sto"),
            // The same city code in another country is another city.
            exit("xx-sto-001", "xx", "sto"),
            stockholm,
        )
        assertEquals("se-sto-002", nextExitInCity("se-sto-001", exits))
        assertEquals("se-sto-003", nextExitInCity("se-sto-002", exits))
        assertEquals("se-sto-001", nextExitInCity("se-sto-003", exits))
        assertNull(nextExitInCity("se-got-001", exits), "the only server of its city, with others in the country")
        assertNull(nextExitInCity("xx-sto-001", exits))
        assertNull(nextExitInCity("gone", exits))
        assertNull(nextExitInCity("se-sto-001", emptyList()))
    }

    @Test
    fun rotationStartsFromTheServerInUseOrTheChosenOne() {
        val second = stockholm.copy(id = "se-sto-002")
        fun state(vpn: VpnStatus, settings: Settings = Settings()) =
            connectUiState(status(vpn), settings, listOf(stockholm, second), listOf(amsterdam), null, null)
        assertEquals("se-sto-002", state(connected()).rotateExitTo)
        // The server in use counts, not the choice that the core does not use yet.
        assertEquals("se-sto-002", state(connected(), Settings(exit = ExitSelector.Exit("se-sto-002"))).rotateExitTo)
        assertEquals("se-sto-001", state(VpnStatus.Disconnected, Settings(exit = ExitSelector.Exit("se-sto-002"))).rotateExitTo)
        assertEquals("se-sto-001", state(connecting(args = TunnelArgs(exit = ExitSelector.Exit("se-sto-002")))).rotateExitTo)
        // A country or "Fastest" names no server while the tunnel is down.
        assertNull(state(VpnStatus.Disconnected, Settings(exit = ExitSelector.Country("se"))).rotateExitTo)
        assertNull(state(connecting()).rotateExitTo)
    }

    @Test
    fun detailsLinkOnlyToAWebPageOfTheExitOperator() {
        val vpn = connected()
        val details = connectionDetails(vpn.copy(exit = vpn.exit.copy(providerUrl = "https://mullvad.net/servers")))
        assertEquals("https://mullvad.net/servers", details.providerUrl)
        assertNull(connectionDetails(vpn.copy(exit = vpn.exit.copy(providerUrl = "javascript:alert(1)"))).providerUrl)
        assertNull(connectionDetails(vpn.copy(exit = vpn.exit.copy(providerUrl = "http://example.com"))).providerUrl)
        assertNull(connectionDetails(vpn).relayAddress, "no address in the fixture")
    }
}

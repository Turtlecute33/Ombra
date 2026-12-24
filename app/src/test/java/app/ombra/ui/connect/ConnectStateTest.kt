package app.ombra.ui.connect

import app.ombra.R
import app.ombra.core.model.ConnectErrorCode
import app.ombra.core.model.ExitSelector
import app.ombra.core.model.HostingRules
import app.ombra.core.model.OneExit
import app.ombra.core.model.RelaySelector
import app.ombra.core.model.TransportKind
import app.ombra.core.model.TunnelArgs
import app.ombra.core.model.TunnelMode
import app.ombra.core.model.VpnStatus
import app.ombra.ipc.Settings
import app.ombra.ui.connectErrorText
import app.ombra.ui.components.Hop
import app.ombra.ui.fixLabel
import app.ombra.ui.settings.HostingMark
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
    fun theHostingMarkComesFromTheTunnelElseFromTheSettings() {
        val chosen = Settings(hosting = HostingRules(excludedExit = setOf("A", "B")))
        val live = TunnelArgs(hosting = HostingRules(different = true))
        assertNull(state(VpnStatus.Disconnected).hosting)
        assertEquals(HostingMark(different = false, excluded = 2), state(VpnStatus.Disconnected, chosen).hosting)
        assertEquals(HostingMark(different = false, excluded = 2), state(null, chosen).hosting)
        assertEquals(HostingMark(different = true, excluded = 0), state(connecting(args = live), chosen).hosting)
        assertEquals(HostingMark(different = true, excluded = 0), state(connected().copy(tunnelArgs = live), chosen).hosting)
        assertNull(state(connected(), chosen).hosting, "the live tunnel does not have the new rules yet")
    }

    @Test
    fun withARuleTheLiveHopsShowTheHostingCompany() {
        val vpn = connected().let { it.copy(exit = it.exit.copy(hosting = "DataPacket"), relay = it.relay.copy(hosting = "M247")) }
        val free = state(vpn)
        assertEquals(Hop("nl", "Amsterdam"), free.entry)
        assertEquals(Hop("se", "Stockholm", "Mullvad"), free.exit)

        val rules = TunnelArgs(hosting = HostingRules(different = true))
        val ruled = state(vpn.copy(tunnelArgs = rules))
        assertEquals(Hop("nl", "Amsterdam", "M247"), ruled.entry)
        assertEquals(Hop("se", "Stockholm", "DataPacket"), ruled.exit)
        // Never the operator: with a rule, its name would read as a hosting company.
        val unknown = state(connected().copy(tunnelArgs = rules))
        assertEquals(Hop("nl", "Amsterdam"), unknown.entry)
        assertEquals(Hop("se", "Stockholm"), unknown.exit)
    }

    @Test
    fun aRotationSkipsTheServersThatTheRulesRefuse() {
        fun exit(number: Int, hosting: String?) = stockholm.copy(id = "se-sto-00$number", hosting = hosting)
        val exits = listOf(exit(1, "A"), exit(2, "B"), exit(3, null), exit(4, "C"))
        val relays = listOf(amsterdam.copy(hosting = "B"), amsterdam.copy(id = "relay-nl-2", hosting = "C"))
        fun next(vpn: VpnStatus, rules: HostingRules, exit: ExitSelector = ExitSelector.Any, relay: RelaySelector = RelaySelector.Any) =
            connectUiState(status(vpn), Settings(exit = exit, relay = relay, hosting = rules), exits, relays, null, null).rotateExitTo

        val live = connected().let { it.copy(relay = it.relay.copy(hosting = "B")) }
        assertEquals("se-sto-002", next(live, HostingRules()))
        assertEquals("se-sto-004", next(live, HostingRules(excludedExit = setOf("B"))), "B is excluded, and the company of 003 is not known")
        // The server in use is excluded now: the next allowed one comes.
        assertEquals("se-sto-002", next(live, HostingRules(excludedExit = setOf("A"))))
        assertNull(next(live, HostingRules(excludedExit = setOf("B", "C"))), "all others are excluded")
        // The relay in use is at B; C needs no other relay.
        assertEquals("se-sto-004", next(live, HostingRules(different = true)))
        assertNull(next(live, HostingRules(different = true, excludedExit = setOf("C"))))

        // While the tunnel is down, the relays of the choice count.
        val first = ExitSelector.Exit("se-sto-001")
        assertEquals("se-sto-002", next(VpnStatus.Disconnected, HostingRules(different = true), first))
        assertEquals("se-sto-004", next(VpnStatus.Disconnected, HostingRules(different = true), first, RelaySelector.Relay("relay-nl-1")))
        assertEquals("se-sto-002", next(VpnStatus.Disconnected, HostingRules(different = true), first, RelaySelector.Relay("relay-nl-2")))
    }

    @Test
    fun noAllowedServerOffersTheLocationElseTheRules() {
        fun state(settings: Settings, exits: List<OneExit>) = connectUiState(
            status(connecting(ConnectErrorCode.NoAllowedServer, args = settings.tunnelArgs())),
            settings,
            exits,
            listOf(amsterdam.copy(hosting = "A")),
            null,
            ConnectErrorCode.NoAllowedServer,
        )
        val clash = Settings(exit = ExitSelector.Exit("se-sto-001"), hosting = HostingRules(excludedExit = setOf("A")))
        val inA = stockholm.copy(hosting = "A")
        val movable = state(clash, listOf(inA, stockholm.copy(id = "se-sto-002", hosting = "B")))
        assertTrue(movable.hostingFix)
        assertEquals(ErrorFix.UseAllowedLocation, fixFor(ConnectErrorCode.NoAllowedServer, movable))
        assertEquals(R.string.error_no_allowed_server_location, connectErrorText(ConnectErrorCode.NoAllowedServer, movable))
        // The fix is on its way: the settings have the new location, the core still reports the old args.
        val onItsWay = connectUiState(
            status(connecting(ConnectErrorCode.NoAllowedServer, args = clash.tunnelArgs())),
            clash.copy(exit = ExitSelector.City("se", "sto")),
            listOf(inA, stockholm.copy(id = "se-sto-002", hosting = "B")),
            listOf(amsterdam.copy(hosting = "A")),
            null,
            ConnectErrorCode.NoAllowedServer,
        )
        assertTrue(onItsWay.hostingFix)

        // No location helps, no list is there, or the route is good as chosen: only the rules can change.
        val fits = Settings(hosting = HostingRules(excludedExit = setOf("B")))
        listOf(state(clash, listOf(inA)), state(clash, emptyList()), state(fits, listOf(inA))).forEach {
            assertFalse(it.hostingFix)
            assertEquals(ErrorFix.OpenHosting, fixFor(ConnectErrorCode.NoAllowedServer, it))
            assertEquals(R.string.error_no_allowed_server, connectErrorText(ConnectErrorCode.NoAllowedServer, it))
        }
        assertEquals(R.string.fix_use_allowed_location, fixLabel(ErrorFix.UseAllowedLocation))
        assertEquals(R.string.fix_open_hosting, fixLabel(ErrorFix.OpenHosting))
    }

    @Test
    fun noRelayNamesTheRulesThatLimitTheRelays() {
        fun chosen(rules: HostingRules, mode: TunnelMode = TunnelMode.Quic, relay: RelaySelector = RelaySelector.Any) =
            state(VpnStatus.Disconnected, Settings(mode = mode, relay = relay, hosting = rules))
        listOf(HostingRules(different = true), HostingRules(excludedEntry = setOf("A"))).forEach { rules ->
            val quic = chosen(rules)
            assertTrue(quic.hostingLimitsEntry)
            assertEquals(R.string.error_no_relay_hosting, connectErrorText(ConnectErrorCode.NoRelay, quic))
            assertEquals(ErrorFix.UseTcpTls, fixFor(ConnectErrorCode.NoRelay, quic), "UDP can be the problem, with a rule too")
            val tcp = chosen(rules, TunnelMode.TcpTls)
            assertEquals(R.string.error_no_relay_hosting, connectErrorText(ConnectErrorCode.NoRelay, tcp))
            assertEquals(ErrorFix.OpenHosting, fixFor(ConnectErrorCode.NoRelay, tcp))
            val relay = chosen(rules, relay = RelaySelector.Relay("relay-nl-1"))
            assertEquals(R.string.error_no_relay_chosen, connectErrorText(ConnectErrorCode.NoRelay, relay))
            assertEquals(ErrorFix.UseFastestRelay, fixFor(ConnectErrorCode.NoRelay, relay))
        }
        // A rule that refuses no relay of the lists: the cause of `noRelay` is the network, as without a rule.
        val allRelaysFit = connectUiState(
            status(VpnStatus.Disconnected),
            Settings(mode = TunnelMode.TcpTls, hosting = HostingRules(different = true)),
            listOf(stockholm.copy(hosting = "A"), stockholm.copy(id = "se-sto-002", hosting = "B")),
            listOf(amsterdam.copy(hosting = "A")),
            null,
            null,
        )
        assertFalse(allRelaysFit.hostingLimitsEntry)
        assertEquals(R.string.error_no_relay_tcp, connectErrorText(ConnectErrorCode.NoRelay, allRelaysFit))
        // A rule for the exit alone refuses no relay.
        val exitOnly = chosen(HostingRules(excludedExit = setOf("A")), TunnelMode.TcpTls)
        assertFalse(exitOnly.hostingLimitsEntry)
        assertEquals(R.string.error_no_relay_tcp, connectErrorText(ConnectErrorCode.NoRelay, exitOnly))
        assertNull(fixFor(ConnectErrorCode.NoRelay, exitOnly))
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

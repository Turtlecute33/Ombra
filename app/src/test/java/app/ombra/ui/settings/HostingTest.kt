package app.ombra.ui.settings

import app.ombra.core.model.ExitSelector
import app.ombra.core.model.HostingRules
import app.ombra.core.model.OneExit
import app.ombra.core.model.OneRelay
import app.ombra.core.model.RelaySelector
import app.ombra.ipc.Settings
import app.ombra.ui.nav.LocationSide
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class HostingTest {
    private fun exit(id: String, city: String, hosting: String?, country: String = "se") =
        OneExit(id = id, countryCode = country, cityCode = city, cityName = city, hosting = hosting)

    private fun relay(id: String, city: String, hosting: String?, country: String = "nl") =
        OneRelay(id = id, countryCode = country, cityCode = city, cityName = city, hosting = hosting)

    private val relays = listOf(relay("ra", "ams", "A"), relay("rb", "ams", "B"), relay("ra2", "rtm", "A"), relay("ru", "rtm", null))
    private val exits = listOf(exit("ea", "sto", "A"), exit("eb", "sto", "B"), exit("ea2", "got", "A"), exit("eu", "got", null))

    private fun settings(
        exit: ExitSelector = ExitSelector.Any,
        relay: RelaySelector = RelaySelector.Any,
        different: Boolean = false,
        excludedEntry: Set<String> = emptySet(),
        excludedExit: Set<String> = emptySet(),
    ) = Settings(exit = exit, relay = relay, hosting = HostingRules(different, excludedEntry, excludedExit))

    // ---- hasRoute, routeBlocked ---------------------------------------------------------------

    @Test
    fun aRouteNeedsAPairThatFitsTheChoiceAndTheRules() {
        assertTrue(settings().hasRoute(exits, relays))
        assertTrue(settings(ExitSelector.Exit("ea"), RelaySelector.Relay("ra")).hasRoute(exits, relays), "no rule")
        assertFalse(settings(ExitSelector.Exit("ea"), RelaySelector.Relay("ra"), different = true).hasRoute(exits, relays))
        assertTrue(settings(ExitSelector.Exit("ea"), RelaySelector.Relay("rb"), different = true).hasRoute(exits, relays))
        assertTrue(settings(ExitSelector.Exit("ea"), RelaySelector.City("nl", "ams"), different = true).hasRoute(exits, relays))
        assertFalse(settings(ExitSelector.Exit("ea"), RelaySelector.City("nl", "rtm"), different = true).hasRoute(exits, relays), "only A and unknown")
        assertFalse(settings(ExitSelector.City("se", "got"), excludedExit = setOf("A")).hasRoute(exits, relays), "an unknown company is refused")
        assertFalse(settings(excludedEntry = setOf("A", "B")).hasRoute(exits, relays))
    }

    @Test
    fun aChoiceThatIsNotInTheListCountsAsFastest() {
        assertTrue(settings(ExitSelector.Exit("gone"), RelaySelector.Relay("ra"), different = true).hasRoute(exits, relays))
        assertTrue(settings(ExitSelector.Exit("ea"), RelaySelector.Country("xx"), different = true).hasRoute(exits, relays))
        assertFalse(settings(ExitSelector.Exit("gone"), excludedExit = setOf("A", "B")).hasRoute(exits, relays))
    }

    @Test
    fun aRouteIsBlockedOnlyByARuleAndWithBothLists() {
        val blocked = settings(excludedExit = setOf("A", "B"))
        assertTrue(blocked.routeBlocked(exits, relays))
        assertFalse(blocked.routeBlocked(null, relays))
        assertFalse(blocked.routeBlocked(exits, null))
        assertFalse(blocked.routeBlocked(emptyList(), relays))
        assertFalse(blocked.routeBlocked(exits, emptyList()))
        assertFalse(settings(excludedExit = setOf("A")).routeBlocked(exits, relays))
        assertFalse(settings().routeBlocked(exits, relays))
    }

    // ---- withRoute ----------------------------------------------------------------------------

    @Test
    fun settingsWithARouteStayAsTheyAre() {
        listOf(settings(), settings(ExitSelector.Exit("eb"), RelaySelector.Relay("ra"), different = true)).forEach {
            assertEquals(it, it.withRoute(exits, relays))
        }
    }

    @Test
    fun anotherServerOfTheCityComesBeforeFastest() {
        val exit = settings(ExitSelector.Exit("ea"), excludedExit = setOf("A"))
        assertEquals(exit.copy(exit = ExitSelector.City("se", "sto")), exit.withRoute(exits, relays))
        // The other server of Gothenburg has no known company.
        val alone = settings(ExitSelector.Exit("ea2"), excludedExit = setOf("A"))
        assertEquals(alone.copy(exit = ExitSelector.Any), alone.withRoute(exits, relays))

        val entry = settings(relay = RelaySelector.Relay("ra"), excludedEntry = setOf("A"))
        assertEquals(entry.copy(relay = RelaySelector.City("nl", "ams")), entry.withRoute(exits, relays))
        val aloneEntry = settings(relay = RelaySelector.Relay("ra2"), excludedEntry = setOf("A"))
        assertEquals(aloneEntry.copy(relay = RelaySelector.Any), aloneEntry.withRoute(exits, relays))
    }

    @Test
    fun aCityOrACountryGoesToFastest() {
        val city = settings(ExitSelector.City("se", "got"), excludedExit = setOf("A"))
        assertEquals(city.copy(exit = ExitSelector.Any), city.withRoute(exits, relays))
        val country = settings(ExitSelector.Country("fi"), excludedExit = setOf("A"))
        val withFinland = exits + exit("fa", "hel", "A", country = "fi")
        assertEquals(country.copy(exit = ExitSelector.Any), country.withRoute(withFinland, relays))
    }

    @Test
    fun forTheSameStepTheExitChangesBeforeTheRelay() {
        val both = settings(ExitSelector.Exit("ea"), RelaySelector.Relay("ra"), different = true)
        assertEquals(both.copy(exit = ExitSelector.City("se", "sto")), both.withRoute(exits, relays))
    }

    @Test
    fun aCityStepOfTheRelayComesBeforeFastestForTheExit() {
        val choice = settings(ExitSelector.City("fi", "hel"), RelaySelector.Relay("ra"), different = true)
        val withHelsinki = exits + exit("fa", "hel", "A", country = "fi")
        assertEquals(choice.copy(relay = RelaySelector.City("nl", "ams")), choice.withRoute(withHelsinki, relays))
    }

    @Test
    fun bothSidesChangeWhenOneIsNotEnough() {
        val choice = settings(ExitSelector.Exit("ea"), RelaySelector.Relay("ra"), excludedEntry = setOf("A"), excludedExit = setOf("A"))
        assertEquals(
            choice.copy(exit = ExitSelector.City("se", "sto"), relay = RelaySelector.City("nl", "ams")),
            choice.withRoute(exits, relays),
        )
    }

    @Test
    fun theSideToKeepNeverChanges() {
        val both = settings(ExitSelector.Exit("ea"), RelaySelector.Relay("ra"), different = true)
        assertEquals(both.copy(relay = RelaySelector.City("nl", "ams")), both.withRoute(exits, relays, keep = LocationSide.Exit))
        assertEquals(both.copy(exit = ExitSelector.City("se", "sto")), both.withRoute(exits, relays, keep = LocationSide.Entry))
        val excluded = settings(ExitSelector.Exit("ea"), excludedExit = setOf("A"))
        assertNull(excluded.withRoute(exits, relays, keep = LocationSide.Exit), "no relay helps an excluded exit")
    }

    @Test
    fun noRouteAtAllGivesNull() {
        assertNull(settings(ExitSelector.Exit("ea"), excludedExit = setOf("A", "B")).withRoute(exits, relays))
        assertNull(settings(different = true).withRoute(emptyList(), relays))
        assertNull(settings(different = true).withRoute(exits, emptyList()))
    }

    // ---- usable -------------------------------------------------------------------------------

    @Test
    fun aPlaceIsUsableWhenSomeServerOfTheOtherSideFits() {
        val rules = HostingRules(different = true, excludedEntry = setOf("B"))
        val entries = setOf("A", "B", null)
        assertFalse(rules.usable(LocationSide.Exit, "A", entries), "the only allowed entry is at A too")
        assertTrue(rules.usable(LocationSide.Exit, "B", entries))
        assertFalse(rules.usable(LocationSide.Exit, null, entries))
        assertFalse(rules.usable(LocationSide.Entry, "B", entries))
        assertTrue(rules.usable(LocationSide.Entry, "A", entries))
        assertTrue(HostingRules().usable(LocationSide.Exit, null, entries))
    }

    @Test
    fun withoutTheOtherListOnlyTheRuleOfThisHopCounts() {
        val rules = HostingRules(excludedEntry = setOf("A"), excludedExit = setOf("B"))
        listOf(null, emptySet<String?>()).forEach { unknown ->
            assertFalse(rules.usable(LocationSide.Entry, "A", unknown))
            assertTrue(rules.usable(LocationSide.Entry, "B", unknown))
            assertFalse(rules.usable(LocationSide.Entry, null, unknown))
            assertFalse(rules.usable(LocationSide.Exit, "B", unknown))
            assertTrue(rules.usable(LocationSide.Exit, "A", unknown))
            assertTrue(HostingRules(different = true).usable(LocationSide.Exit, "A", unknown))
            assertFalse(HostingRules(different = true).usable(LocationSide.Exit, null, unknown))
            assertTrue(HostingRules().usable(LocationSide.Exit, null, unknown))
        }
    }

    // ---- hostingUiState -----------------------------------------------------------------------

    @Test
    fun thePageListsTheCompaniesOfEachHop() {
        val more = exits + exit("ez", "sto", "alpha") + exit("ea3", "sto", "A")
        val state = hostingUiState(settings(excludedExit = setOf("Gone Ltd")), more, relays)
        assertTrue(state.listsLoaded)
        assertFalse(state.blocked)
        assertEquals(listOf("A" to 2, "B" to 1), state.entry.map { it.company to it.servers })
        // Sorted without case; an excluded company without a server stays, so that it can be allowed again.
        assertEquals(listOf("A" to 3, "alpha" to 1, "B" to 1, "Gone Ltd" to 0), state.exit.map { it.company to it.servers })
        assertEquals(HostingRow("Gone Ltd", 0, used = false, change = HostingChange.Free), state.exit.last())
        assertTrue(state.entry.all { it.used })
        assertEquals(1, state.unknownEntry)
        assertEquals(1, state.unknownExit)
    }

    @Test
    fun aRowTellsWhatItsExclusionDoes() {
        val chosen = settings(ExitSelector.Exit("ea"), excludedExit = emptySet())
        val state = hostingUiState(chosen, exits, relays)
        val moved = chosen.copy(exit = ExitSelector.City("se", "sto"), hosting = HostingRules(excludedExit = setOf("A")))
        assertEquals(listOf(HostingChange.MovesLocation(moved), HostingChange.Free), state.exit.map { it.change })
        assertEquals(listOf<HostingChange>(HostingChange.Free, HostingChange.Free), state.entry.map { it.change })
        assertEquals(HostingChange.Free, state.different)

        // The last company of a hop cannot go.
        val last = hostingUiState(settings(excludedExit = setOf("A")), exits, relays)
        assertEquals(listOf(false to HostingChange.Free, true to HostingChange.Locked), last.exit.map { it.used to it.change })
        assertEquals(HostingChange.Free, last.different)
        assertEquals(listOf<HostingChange>(HostingChange.Free, HostingChange.Free), last.entry.map { it.change })
    }

    @Test
    fun theSwitchForDifferentCompaniesTellsWhatItDoes() {
        val same = settings(ExitSelector.Exit("ea"), RelaySelector.Relay("ra"))
        assertEquals(
            HostingChange.MovesLocation(same.copy(exit = ExitSelector.City("se", "sto"), hosting = HostingRules(different = true))),
            hostingUiState(same, exits, relays).different,
        )
        val onlyA = settings(excludedEntry = setOf("B"), excludedExit = setOf("B"))
        assertEquals(HostingChange.Locked, hostingUiState(onlyA, exits, relays).different)
        val on = hostingUiState(settings(different = true, excludedEntry = setOf("B")), exits, relays)
        assertEquals(HostingChange.Free, on.different, "it can always go off")
        assertEquals(HostingChange.Locked, on.exit.single { it.company == "B" }.change, "only A to A stays")
    }

    @Test
    fun withoutListsOnlyLooserRulesArePossible() {
        val rules = settings(excludedEntry = setOf("A"))
        val none = hostingUiState(rules, null, null)
        assertFalse(none.listsLoaded)
        assertFalse(none.blocked)
        assertEquals(HostingChange.Locked, none.different)
        assertEquals(listOf(HostingRow("A", 0, used = false, change = HostingChange.Free)), none.entry)
        assertEquals(emptyList(), none.exit)
        assertEquals(0, none.unknownEntry + none.unknownExit)

        val oneList = hostingUiState(rules, exits, emptyList())
        assertFalse(oneList.listsLoaded)
        assertTrue(oneList.exit.all { it.change == HostingChange.Locked })
    }

    @Test
    fun aRuleSetWithoutARouteShowsAsBlocked() {
        val state = hostingUiState(settings(excludedExit = setOf("A", "B")), exits, relays)
        assertTrue(state.blocked)
        assertEquals(listOf<HostingChange>(HostingChange.Free, HostingChange.Free), state.exit.map { it.change })
        assertTrue(state.entry.all { it.change == HostingChange.Locked })
        // A clash of the location choice alone is not "no route": another location has one.
        val clash = settings(ExitSelector.Exit("ea"), RelaySelector.Relay("ra"), different = true)
        assertTrue(clash.routeBlocked(exits, relays))
        assertFalse(hostingUiState(clash, exits, relays).blocked)
    }

    // ---- withHostingChange --------------------------------------------------------------------

    @Test
    fun looserRulesAlwaysApply() {
        val strict = settings(different = true, excludedExit = setOf("A", "B"))
        val looser: (HostingRules) -> HostingRules = { it.withExit("A", excluded = false) }
        listOf(exits to relays, null to null).forEach { (e, r) ->
            assertEquals(
                HostingRules(different = true, excludedExit = setOf("B")),
                strict.withHostingChange(looser, e, r, moveLocation = false).hosting,
            )
            assertEquals(HostingRules(), strict.withHostingChange({ HostingRules() }, e, r, moveLocation = false).hosting)
            assertEquals(strict, strict.withHostingChange({ it }, e, r, moveLocation = false))
        }
    }

    @Test
    fun stricterRulesNeedTheListsAndARoute() {
        val exclude: (HostingRules) -> HostingRules = { it.withExit("A", excluded = true) }
        val base = settings()
        assertEquals(base, base.withHostingChange(exclude, null, relays, moveLocation = true))
        assertEquals(base, base.withHostingChange(exclude, exits, null, moveLocation = true))
        assertEquals(base, base.withHostingChange(exclude, exits, emptyList(), moveLocation = true))
        assertEquals(base.copy(hosting = HostingRules(excludedExit = setOf("A"))), base.withHostingChange(exclude, exits, relays, moveLocation = false))

        val onlyA = settings(excludedExit = setOf("B"))
        assertEquals(onlyA, onlyA.withHostingChange(exclude, exits, relays, moveLocation = true), "no company would stay")
        // A swap of two exclusions is stricter for one company, and it leaves a route.
        assertEquals(
            HostingRules(excludedExit = setOf("A")),
            onlyA.withHostingChange({ it.withExit("B", false).withExit("A", true) }, exits, relays, moveLocation = false).hosting,
        )
    }

    @Test
    fun aMoveNeedsTheConsentAndChangesRulesAndLocationTogether() {
        val exclude: (HostingRules) -> HostingRules = { it.withExit("A", excluded = true) }
        val chosen = settings(ExitSelector.Exit("ea"), RelaySelector.Relay("ra"))
        assertEquals(chosen, chosen.withHostingChange(exclude, exits, relays, moveLocation = false))
        val moved = chosen.withHostingChange(exclude, exits, relays, moveLocation = true)
        assertEquals(chosen.copy(exit = ExitSelector.City("se", "sto"), hosting = HostingRules(excludedExit = setOf("A"))), moved)
        assertEquals(moved, moved.withHostingChange(exclude, exits, relays, moveLocation = true))
    }

    /** Each rule set, choice and single change of a small world. */
    @Test
    fun noChangeEverTakesTheLastRouteAway() {
        val subsets = listOf(emptySet(), setOf("A"), setOf("B"), setOf("A", "B"))
        val exitChoices = listOf(ExitSelector.Any, ExitSelector.City("se", "sto"), ExitSelector.City("se", "got"), ExitSelector.Exit("gone")) +
            exits.map { ExitSelector.Exit(it.id) }
        val relayChoices = listOf(RelaySelector.Any, RelaySelector.City("nl", "ams"), RelaySelector.City("nl", "rtm"), RelaySelector.Relay("gone")) +
            relays.map { RelaySelector.Relay(it.id) }
        val changes: List<(HostingRules) -> HostingRules> = listOf(true, false).flatMap { on ->
            listOf<(HostingRules) -> HostingRules>({ it.copy(different = on) }) +
                listOf("A", "B").flatMap { company ->
                    listOf<(HostingRules) -> HostingRules>({ it.withEntry(company, on) }, { it.withExit(company, on) })
                }
        }
        for (different in listOf(false, true)) for (entry in subsets) for (exit in subsets) for (e in exitChoices) for (r in relayChoices) {
            val start = settings(e, r, different, entry, exit)
            assertEquals(routeByPairs(start), start.hasRoute(exits, relays), "$start")

            val routed = start.withRoute(exits, relays)
            assertEquals(routeByPairs(start.copy(exit = ExitSelector.Any, relay = RelaySelector.Any)), routed != null, "$start")
            assertTrue(routed == null || routed.hasRoute(exits, relays), "$start")
            assertTrue(routed == null || routed.copy(exit = e, relay = r) == start, "only the location changes: $start")

            for (change in changes) for (move in listOf(false, true)) {
                val result = start.withHostingChange(change, exits, relays, move)
                val stricter = change(start.hosting).let { new ->
                    (new.different && !different) || !entry.containsAll(new.excludedEntry) || !exit.containsAll(new.excludedExit)
                }
                if (stricter) {
                    assertTrue(result == start || result.hasRoute(exits, relays), "$start -> $result")
                } else {
                    assertEquals(start.copy(hosting = change(start.hosting)), result, "looser rules always apply")
                    assertTrue(result.hasRoute(exits, relays) || !start.hasRoute(exits, relays), "$start -> $result")
                }
                if (!move) assertEquals(e to r, result.exit to result.relay, "$start")
                assertEquals(result, result.withHostingChange(change, exits, relays, move), "a second apply: $start")
            }
        }
    }

    /** The definition of a route: a loop over all pairs. */
    private fun routeByPairs(settings: Settings): Boolean {
        val chosenExits = exits.filter {
            when (val choice = settings.exit) {
                is ExitSelector.City -> it.cityCode == choice.cityCode
                is ExitSelector.Exit -> it.id == choice.id || choice.id == "gone"
                else -> true
            }
        }
        val chosenRelays = relays.filter {
            when (val choice = settings.relay) {
                is RelaySelector.City -> it.cityCode == choice.cityCode
                is RelaySelector.Relay -> it.id == choice.id || choice.id == "gone"
                else -> true
            }
        }
        return chosenRelays.any { relay -> chosenExits.any { settings.hosting.allows(relay.hosting, it.hosting) } }
    }

    // ---- mark ---------------------------------------------------------------------------------

    @Test
    fun theMarkCountsEachCompanyOnce() {
        assertNull(HostingRules().mark())
        assertEquals(HostingMark(different = true, excluded = 0), HostingRules(different = true).mark())
        assertEquals(
            HostingMark(different = false, excluded = 3),
            HostingRules(excludedEntry = setOf("A", "B"), excludedExit = setOf("B", "C")).mark(),
        )
    }
}

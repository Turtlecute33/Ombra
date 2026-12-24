package app.ombra.ui.locations

import app.ombra.core.model.CachedValue
import app.ombra.core.model.ExitList
import app.ombra.core.model.ExitSelector
import app.ombra.core.model.HostingRules
import app.ombra.core.model.OneExit
import app.ombra.core.model.OneRelay
import app.ombra.core.model.RelaySelector
import app.ombra.data.SettingsEditor
import app.ombra.ipc.IpcError
import app.ombra.ipc.Request
import app.ombra.ipc.Settings
import app.ombra.ui.FakeCore
import app.ombra.ui.connect.connected
import app.ombra.ui.connect.status
import app.ombra.ui.nav.LocationSide
import app.ombra.ui.settings.SideMove
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Before
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.seconds

@OptIn(ExperimentalCoroutinesApi::class)
class LocationsViewModelTest {
    private val dispatcher = StandardTestDispatcher()
    private val core = FakeCore()

    @Before
    fun setUp() = Dispatchers.setMain(dispatcher)

    @After
    fun tearDown() = Dispatchers.resetMain()

    private fun TestScope.viewModel(side: LocationSide = LocationSide.Exit): LocationsViewModel {
        val vm = LocationsViewModel(core, SettingsEditor(core, backgroundScope), side, nowSeconds = { 42 }, compute = dispatcher)
        backgroundScope.launch { vm.state.collect {} }
        return vm
    }

    @Test
    fun noListIsNotAnEmptyList() = runTest(dispatcher) {
        val vm = viewModel()
        runCurrent()
        assertEquals(ListStatus.Missing, vm.state.value.status)
        assertEquals(listOf<LocationRow>(FastestRow(selected = true)), vm.state.value.rows, "Fastest works without a list")

        core.exits.value = CachedValue("v1", 0, ExitList())
        runCurrent()
        assertEquals(ListStatus.Empty, vm.state.value.status)
    }

    @Test
    fun theSidesShowTheirOwnList() = runTest(dispatcher) {
        core.exits.value = CachedValue("v1", 0, ExitList(listOf(exit("se-sto-001"))))
        val vm = viewModel()
        runCurrent()
        assertEquals(ListStatus.Ready, vm.state.value.status)

        vm.selectSide(LocationSide.Entry)
        runCurrent()
        assertEquals(LocationSide.Entry, vm.state.value.side)
        assertEquals(ListStatus.Missing, vm.state.value.status, "a core without the relay list")
    }

    @Test
    fun aSearchWithoutResultsSaysSo() = runTest(dispatcher) {
        core.exits.value = CachedValue("v1", 0, ExitList(listOf(exit("se-sto-001"))))
        val vm = viewModel()
        vm.updateQuery("tokyo")
        runCurrent()
        assertEquals(ListStatus.NoMatch, vm.state.value.status)
        assertEquals("tokyo", vm.query)
    }

    @Test
    fun aChoiceIsStoredThenTheScreenCloses() = runTest(dispatcher) {
        core.exits.value = CachedValue("v1", 0, ExitList(listOf(exit("se-sto-001"))))
        val vm = viewModel()
        var done = false
        vm.choose(Choice.City("se", "sto")) { done = true }
        advanceUntilIdle()
        assertEquals(ExitSelector.City("se", "sto"), core.settings.value?.exit)
        assertTrue(core.requests.single() is Request.UpdateSettings)
        assertTrue(done)
        val city = vm.state.value.rows.filterIsInstance<CityRow>().single()
        assertTrue(city.selected)
    }

    @Test
    fun aFailedChoiceStaysOnTheScreenWithItsError() = runTest(dispatcher) {
        core.settings.value = null
        val vm = viewModel()
        var done = false
        vm.choose(Choice.Fastest) { done = true }
        // The editor waits up to 10 s for the first settings push, in its background scope, which
        // advanceUntilIdle does not run.
        advanceTimeBy(11.seconds)
        runCurrent()
        assertEquals(IpcError.DISCONNECTED, vm.errorCode)
        assertEquals(false, done)
        vm.errorShown()
        assertNull(vm.errorCode)
    }

    @Test
    fun pinsAreStampedWithTheTime() = runTest(dispatcher) {
        val vm = viewModel()
        vm.togglePin(Choice.City("se", "sto"))
        advanceUntilIdle()
        assertEquals(42L, core.settings.value?.pinnedExits?.single()?.pinnedAt)
    }

    @Test
    fun theConnectedServerIsMarked() = runTest(dispatcher) {
        core.exits.value = CachedValue("v1", 0, ExitList(listOf(exit("se-sto-001"))))
        core.status.value = status(connected())
        val vm = viewModel()
        runCurrent()
        assertTrue(vm.state.value.rows.filterIsInstance<CountryRow>().single().inUse)
    }

    @Test
    fun loadingTheListsIsOneRequestAtATime() = runTest(dispatcher) {
        val vm = viewModel()
        vm.refresh()
        vm.refresh()
        assertTrue(vm.refreshing)
        advanceUntilIdle()
        assertEquals(listOf<Request>(Request.RefreshLists), core.requests)
        assertEquals(false, vm.refreshing)
    }

    // ---- hosting rules --------------------------------------------------------------------------

    /** Stockholm has an exit at A and one at B, Oslo one at A. The relays: Amsterdam at A, Tokyo at C. */
    private fun hostingLists() {
        val oslo = OneExit(id = "no-osl-001", countryCode = "no", cityCode = "osl", cityName = "Oslo", hosting = "A")
        core.exits.value = CachedValue("v1", 0, ExitList(listOf(exit("se-sto-001", "A"), exit("se-sto-002", "B"), oslo)))
        core.relays.value = CachedValue(
            "v1",
            0,
            listOf(
                OneRelay("ra", "nl", "ams", "Amsterdam", hosting = "A"),
                OneRelay("rc", "jp", "tyo", "Tokyo", hosting = "C"),
            ),
        )
    }

    private fun LocationsViewModel.blockedCountries() =
        state.value.rows.filterIsInstance<CountryRow>().filter { it.blocked }.map { it.code }

    @Test
    fun aPlaceIsBlockedOnlyWhileARuleRefusesAllItsServers() = runTest(dispatcher) {
        hostingLists()
        val vm = viewModel()
        runCurrent()
        assertEquals(emptyList(), vm.blockedCountries())

        core.settings.value = Settings(hosting = HostingRules(excludedExit = setOf("A")))
        runCurrent()
        assertEquals(listOf("no"), vm.blockedCountries())

        // The other list counts too: with only Amsterdam, an exit at A has no relay at another company.
        core.settings.value = Settings(hosting = HostingRules(different = true))
        runCurrent()
        assertEquals(emptyList(), vm.blockedCountries())
        core.relays.value = core.relays.value?.let { it.copy(value = it.value.take(1)) }
        runCurrent()
        assertEquals(listOf("no"), vm.blockedCountries())

        vm.selectSide(LocationSide.Entry)
        runCurrent()
        assertEquals(emptyList(), vm.blockedCountries(), "the exit at B fits Amsterdam")
    }

    @Test
    fun aChoiceThatNeedsAnotherEntryRelayAsksFirst() = runTest(dispatcher) {
        hostingLists()
        val before = Settings(relay = RelaySelector.City("nl", "ams"), hosting = HostingRules(different = true))
        core.settings.value = before
        val vm = viewModel()
        var done = false
        vm.choose(Choice.Country("no")) { done = true }
        runCurrent()
        assertEquals(ChoiceQuestion(LocationSide.Exit, Choice.Country("no"), SideMove(LocationSide.Entry, city = null)), vm.question)
        assertTrue(core.requests.isEmpty())

        vm.dismiss()
        assertNull(vm.question)
        assertEquals(before, core.settings.value)

        vm.choose(Choice.Country("no")) { done = true }
        vm.confirm { done = true }
        runCurrent()
        assertNull(vm.question)
        assertEquals(before.copy(exit = ExitSelector.Country("no"), relay = RelaySelector.Any), core.settings.value)
        assertEquals(1, core.requests.size, "both sides change in one update")
        assertTrue(done)
    }

    @Test
    fun aYesAfterTheListsChangedCannotTakeTheLastRoute() = runTest(dispatcher) {
        hostingLists()
        val before = Settings(relay = RelaySelector.City("nl", "ams"), hosting = HostingRules(different = true))
        core.settings.value = before
        val vm = viewModel()
        var done = false
        vm.choose(Choice.Country("no")) { done = true }
        assertEquals(LocationSide.Exit, vm.question?.side)
        // Only the relay in Amsterdam at A is left, and Oslo is at A too.
        core.relays.value = core.relays.value?.let { it.copy(value = it.value.take(1)) }
        vm.confirm { done = true }
        runCurrent()
        assertNull(vm.question)
        assertEquals(before, core.settings.value)
        assertTrue(core.requests.isEmpty())
        assertFalse(done, "the screen stays: nothing was stored")
    }

    @Test
    fun aChoiceOfTheEntrySideCanMoveTheExitWithinItsCity() = runTest(dispatcher) {
        hostingLists()
        core.settings.value = Settings(exit = ExitSelector.Exit("se-sto-001"), hosting = HostingRules(different = true))
        val vm = viewModel(LocationSide.Entry)
        vm.choose(Choice.Server("ra")) {}
        runCurrent()
        assertEquals(SideMove(LocationSide.Exit, "Stockholm"), vm.question?.move)
        vm.confirm {}
        runCurrent()
        assertEquals(RelaySelector.Relay("ra"), core.settings.value?.relay)
        assertEquals(ExitSelector.City("se", "sto"), core.settings.value?.exit)
    }

    @Test
    fun aChoiceWithARouteIsStoredWithoutAQuestion() = runTest(dispatcher) {
        hostingLists()
        core.settings.value = Settings(relay = RelaySelector.City("nl", "ams"), hosting = HostingRules(different = true))
        val vm = viewModel()
        vm.choose(Choice.City("se", "sto")) {}
        runCurrent()
        assertNull(vm.question)
        assertEquals(ExitSelector.City("se", "sto"), core.settings.value?.exit)
        assertEquals(RelaySelector.City("nl", "ams"), core.settings.value?.relay)
    }

    @Test
    fun aBlockedChoiceDoesNothingButFastestAlwaysWorks() = runTest(dispatcher) {
        hostingLists()
        val rules = HostingRules(excludedExit = setOf("A", "B"))
        core.settings.value = Settings(exit = ExitSelector.Country("se"), hosting = rules)
        val vm = viewModel()
        var done = false
        vm.choose(Choice.Country("no")) { done = true }
        runCurrent()
        assertNull(vm.question)
        assertTrue(core.requests.isEmpty())
        assertEquals(false, done)

        vm.choose(Choice.Fastest) { done = true }
        runCurrent()
        assertEquals(Settings(hosting = rules), core.settings.value)
        assertTrue(done)
    }

    // The fixture's connected exit is se-sto-001 in Stockholm.
    private fun exit(id: String, hosting: String? = null) =
        OneExit(id = id, countryCode = "se", cityCode = "sto", cityName = "Stockholm", providerName = "Mullvad VPN", hosting = hosting)
}

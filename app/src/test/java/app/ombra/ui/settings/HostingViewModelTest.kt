package app.ombra.ui.settings

import app.ombra.core.model.CachedValue
import app.ombra.core.model.ExitList
import app.ombra.core.model.ExitSelector
import app.ombra.core.model.HostingRules
import app.ombra.core.model.OneExit
import app.ombra.core.model.OneRelay
import app.ombra.core.model.RelaySelector
import app.ombra.data.SettingsEditor
import app.ombra.ipc.IpcError
import app.ombra.ipc.Settings
import app.ombra.ui.FakeCore
import app.ombra.ui.nav.LocationSide
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Before
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.seconds

@OptIn(ExperimentalCoroutinesApi::class)
class HostingViewModelTest {
    private val dispatcher = StandardTestDispatcher()
    private val core = FakeCore()

    private val exits = listOf(exit("ea", "zrh", "Zürich", "A"), exit("eb", "zrh", "Zürich", "B"), exit("ea2", "waw", "Warsaw", "A"))
    private val relays = listOf(relay("ra", "ams", "Amsterdam", "A"), relay("rc", "tyo", "Tokyo", "C"), relay("ru", "sin", "Singapore", null))

    @Before
    fun setUp() = Dispatchers.setMain(dispatcher)

    @After
    fun tearDown() = Dispatchers.resetMain()

    private fun exit(id: String, city: String, name: String, hosting: String?) =
        OneExit(id = id, countryCode = "xx", cityCode = city, cityName = name, hosting = hosting)

    private fun relay(id: String, city: String, name: String, hosting: String?) =
        OneRelay(id = id, countryCode = "xx", cityCode = city, cityName = name, hosting = hosting)

    private fun TestScope.viewModel(settings: Settings? = Settings(), lists: Boolean = true): HostingViewModel {
        core.settings.value = settings
        if (lists) {
            core.exits.value = CachedValue("v1", 0, ExitList(exits))
            core.relays.value = CachedValue("v1", 0, relays)
        }
        val vm = HostingViewModel(core, SettingsEditor(core, backgroundScope), compute = dispatcher)
        backgroundScope.launch { vm.state.collect {} }
        runCurrent()
        return vm
    }

    private val HostingViewModel.page get() = assertNotNull(state.value)

    private fun HostingViewModel.exitRow(company: String) = page.exit.single { it.company == company }

    @Test
    fun aRuleThatKeepsTheLocationIsStoredAtOnce() = runTest(dispatcher) {
        val vm = viewModel()
        vm.change(vm.exitRow("A").change) { it.withExit("A", excluded = true) }
        runCurrent()
        assertNull(vm.question)
        assertEquals(HostingRules(excludedExit = setOf("A")), core.settings.value?.hosting)
        assertEquals(listOf("A" to false, "B" to true), vm.page.exit.map { it.company to it.used }, "the order stays")

        vm.change(vm.exitRow("A").change) { it.withExit("A", excluded = false) }
        runCurrent()
        assertEquals(HostingRules(), core.settings.value?.hosting)
    }

    @Test
    fun aRuleThatMovesTheLocationAsksFirst() = runTest(dispatcher) {
        val chosen = Settings(exit = ExitSelector.City("xx", "waw"))
        val vm = viewModel(chosen)
        vm.change(vm.exitRow("A").change) { it.withExit("A", excluded = true) }
        runCurrent()
        assertEquals(listOf(SideMove(LocationSide.Exit, city = null)), vm.question?.moves)
        assertTrue(core.requests.isEmpty())

        vm.dismiss()
        runCurrent()
        assertNull(vm.question)
        assertEquals(chosen, core.settings.value)

        vm.change(vm.exitRow("A").change) { it.withExit("A", excluded = true) }
        vm.confirm()
        runCurrent()
        assertNull(vm.question)
        assertEquals(Settings(hosting = HostingRules(excludedExit = setOf("A"))), core.settings.value)
        assertEquals(1, core.requests.size, "the rule and the location change in one update")
    }

    @Test
    fun aLockedRuleDoesNothing() = runTest(dispatcher) {
        val vm = viewModel(Settings(hosting = HostingRules(excludedExit = setOf("A"))))
        val last = vm.exitRow("B").change
        assertEquals(HostingChange.Locked, last)
        vm.change(last) { it.withExit("B", excluded = true) }
        runCurrent()
        assertNull(vm.question)
        assertTrue(core.requests.isEmpty())
    }

    @Test
    fun anOldAnswerOfThePageCannotTakeTheLastRoute() = runTest(dispatcher) {
        val vm = viewModel()
        val free = vm.exitRow("B").change
        assertEquals(HostingChange.Free, free)
        core.settings.value = Settings(hosting = HostingRules(excludedExit = setOf("A")))
        vm.change(free) { it.withExit("B", excluded = true) }
        runCurrent()
        assertEquals(HostingRules(excludedExit = setOf("A")), core.settings.value?.hosting)
    }

    @Test
    fun aYesAfterNewListsAsksAgainWhenTheLocationIsDifferent() = runTest(dispatcher) {
        val vm = viewModel(Settings(exit = ExitSelector.Exit("ea")))
        vm.change(vm.exitRow("A").change) { it.withExit("A", excluded = true) }
        assertEquals(listOf(SideMove(LocationSide.Exit, "Zürich")), vm.question?.moves)
        // The other server of the city leaves the list while the question is open.
        core.exits.value = CachedValue("v2", 0, ExitList(exits.filter { it.id != "eb" } + exit("eb2", "waw", "Warsaw", "B")))
        vm.confirm()
        runCurrent()
        assertEquals(listOf(SideMove(LocationSide.Exit, city = null)), vm.question?.moves)
        assertEquals(HostingRules(), core.settings.value?.hosting, "nothing is stored before the new answer")
        vm.confirm()
        runCurrent()
        assertNull(vm.question)
        assertEquals(Settings(hosting = HostingRules(excludedExit = setOf("A"))), core.settings.value)
    }

    @Test
    fun allProvidersEndsRulesWithoutARoute() = runTest(dispatcher) {
        val vm = viewModel(Settings(hosting = HostingRules(different = true, excludedExit = setOf("A", "B"))))
        assertTrue(vm.page.blocked)
        vm.allowAll()
        runCurrent()
        assertEquals(Settings(), core.settings.value)
        assertFalse(vm.page.blocked)
    }

    @Test
    fun withoutTheListsNoRuleCanGetStricter() = runTest(dispatcher) {
        val vm = viewModel(lists = false)
        assertFalse(vm.page.listsLoaded)
        assertEquals(HostingChange.Locked, vm.page.different)
    }

    @Test
    fun aFailedChangeShowsItsError() = runTest(dispatcher) {
        val vm = viewModel(settings = null)
        vm.change(HostingChange.Free) { it.copy(different = true) }
        advanceTimeBy(11.seconds)
        runCurrent()
        assertEquals(IpcError.DISCONNECTED, vm.errorCode)
        vm.errorShown()
        assertNull(vm.errorCode)
    }

    // ---- movesTo ------------------------------------------------------------------------------

    @Test
    fun theMovesNameTheSidesThatChangeAndTheNewCity() {
        val from = Settings(exit = ExitSelector.Exit("ea"), relay = RelaySelector.Relay("ra"))
        assertEquals(emptyList(), from.movesTo(from.copy(hosting = HostingRules(different = true)), exits, relays), "only the rules")
        assertEquals(
            listOf(SideMove(LocationSide.Exit, "Zürich")),
            from.movesTo(from.copy(exit = ExitSelector.City("xx", "zrh")), exits, relays),
        )
        assertEquals(
            listOf(SideMove(LocationSide.Exit, null), SideMove(LocationSide.Entry, "Amsterdam")),
            from.movesTo(from.copy(exit = ExitSelector.Any, relay = RelaySelector.City("xx", "ams")), exits, relays),
        )
        assertEquals(
            listOf(SideMove(LocationSide.Entry, "OSL")),
            from.movesTo(from.copy(relay = RelaySelector.City("no", "osl")), exits, relays),
            "a city that is not in the list",
        )
    }
}

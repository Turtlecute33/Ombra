package app.ombra.ui.settings

import app.ombra.core.AccountNumber
import app.ombra.core.model.ConnectErrorCode
import app.ombra.core.model.VpnStatus
import app.ombra.ipc.IpcError
import app.ombra.ipc.Request
import app.ombra.ui.FakeCore
import app.ombra.ui.FakeTunnel
import app.ombra.ui.LINK_NOT_OPENED
import app.ombra.ui.ObscuraLinks
import app.ombra.ui.connect.connecting
import app.ombra.ui.connect.status
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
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

@OptIn(ExperimentalCoroutinesApi::class)
class AccountViewModelTest {
    private val dispatcher = StandardTestDispatcher()
    private val core = FakeCore()
    private val number = AccountNumber.generate()

    @Before
    fun setUp() {
        Dispatchers.setMain(dispatcher)
        core.status.value = status(VpnStatus.Disconnected)
        core.answers[Request.RevealAccountNumber] = "\"$number\""
    }

    @After
    fun tearDown() = Dispatchers.resetMain()

    @Test
    fun theNumberShowsOnlyWhileRevealed() = runTest(dispatcher) {
        val vm = AccountViewModel(core)
        assertNull(vm.number)
        vm.onUnlocked()
        vm.reveal()
        advanceUntilIdle()
        assertEquals(number, vm.number)
        vm.hideNumber()
        assertNull(vm.number)
    }

    @Test
    fun aNumberThatComesAfterTheScreenStoppedIsDropped() = runTest(dispatcher) {
        val vm = AccountViewModel(core)
        vm.onUnlocked()
        vm.reveal()
        vm.endVisit()
        advanceUntilIdle()
        assertNull(vm.number)
    }

    @Test
    fun oneScreenLockCheckLastsUntilTheScreenStops() = runTest(dispatcher) {
        val vm = AccountViewModel(core)
        assertFalse(vm.unlocked)
        vm.onUnlocked()
        vm.reveal()
        advanceUntilIdle()
        vm.hideNumber()
        assertTrue(vm.unlocked, "Hide does not end the visit")

        vm.reveal()
        advanceUntilIdle()
        vm.endVisit()
        assertNull(vm.number)
        assertFalse(vm.unlocked)
    }

    @Test
    fun addTimeRevealsTheNumberOpensThePageAndRefreshesOnReturn() = runTest(dispatcher) {
        val vm = AccountViewModel(core)
        val opened = mutableListOf<String>()
        vm.onResumed()
        advanceUntilIdle()
        assertEquals(emptyList(), core.requests, "no refresh without the payment page")

        vm.onUnlocked()
        vm.addTime { opened += ObscuraLinks.payment(it) }
        advanceUntilIdle()
        assertEquals(listOf("https://obscura.com/pay#account_id=$number"), opened)
        assertEquals(listOf<Request>(Request.RevealAccountNumber), core.requests)
        assertNull(vm.number, "the number for the link does not show on the screen")

        vm.onResumed()
        vm.onResumed()
        advanceUntilIdle()
        assertEquals(listOf(Request.RevealAccountNumber, Request.RefreshAccount), core.requests)
    }

    @Test
    fun theTunnelStopsBeforeThePageOpensOnlyWhenTheUserAgreed() = runTest(dispatcher) {
        core.status.value = status(connecting(ConnectErrorCode.AccountExpired), active = false)
        val tunnel = FakeTunnel(core, backgroundScope)
        val vm = AccountViewModel(core)
        val openedWhile = mutableListOf<VpnStatus?>()
        vm.onUnlocked()
        // The tunnel began to block after the tap: no question was asked, so it stays.
        vm.addTime { openedWhile += core.status.value?.vpnStatus }
        advanceUntilIdle()
        assertEquals(0, tunnel.disconnects)

        openedWhile.clear()
        vm.addTime(stop = tunnel) { openedWhile += core.status.value?.vpnStatus }
        advanceUntilIdle()
        assertEquals(1, tunnel.disconnects)
        assertEquals(listOf<VpnStatus?>(VpnStatus.Disconnected), openedWhile)
    }

    @Test
    fun afterThePaymentPageTheAccountIsCheckedUntilItIsActive() = runTest(dispatcher) {
        core.status.value = status(VpnStatus.Disconnected, active = false)
        core.accountActive += listOf(false, false, true, true)
        val vm = AccountViewModel(core)
        vm.onUnlocked()
        vm.addTime {}
        advanceUntilIdle()
        vm.onResumed()
        runCurrent()
        assertTrue(vm.refreshing)
        advanceUntilIdle()
        assertEquals(3, core.requests.count { it == Request.RefreshAccount })
        assertFalse(vm.refreshing)

        // The button asks once.
        core.status.value = status(VpnStatus.Disconnected, active = false)
        core.accountActive.clear()
        vm.refresh()
        advanceUntilIdle()
        assertEquals(4, core.requests.count { it == Request.RefreshAccount })
    }

    @Test
    fun anAccountThatStaysInactiveIsCheckedFiveTimesAndTheLastErrorShows() = runTest(dispatcher) {
        core.status.value = status(VpnStatus.Disconnected, active = false)
        core.failures[Request.RefreshAccount] = "apiUnreachable"
        val vm = AccountViewModel(core)
        vm.onUnlocked()
        vm.addTime {}
        advanceUntilIdle()
        vm.onResumed()
        advanceUntilIdle()
        assertEquals(5, core.requests.count { it == Request.RefreshAccount })
        assertEquals("apiUnreachable", vm.errorCode)
    }

    @Test
    fun aFailedCheckAfterThePaymentPageIsRepeatedAlsoForAnActiveAccount() = runTest(dispatcher) {
        core.failures[Request.RefreshAccount] = "apiUnreachable"
        val vm = AccountViewModel(core)
        vm.onUnlocked()
        vm.addTime {}
        advanceUntilIdle()
        vm.onResumed()
        runCurrent()
        assertTrue(vm.refreshing, "the old info says active, but the payment is not in it")

        core.failures.clear()
        core.accountActive += true
        advanceUntilIdle()
        assertEquals(2, core.requests.count { it == Request.RefreshAccount })
        assertNull(vm.errorCode)
        assertFalse(vm.refreshing)
    }

    @Test
    fun theCheckEndsWithTheVisitAndStartsAgainOnTheNextReturn() = runTest(dispatcher) {
        core.status.value = status(VpnStatus.Disconnected, active = false)
        val vm = AccountViewModel(core)
        vm.onUnlocked()
        vm.addTime {}
        advanceUntilIdle()
        vm.onResumed()
        runCurrent()
        vm.endVisit()
        assertFalse(vm.refreshing)
        core.failures[Request.RefreshAccount] = IpcError.DISCONNECTED
        advanceUntilIdle()
        assertEquals(1, core.requests.count { it == Request.RefreshAccount })
        assertNull(vm.errorCode)

        core.failures.clear()
        core.accountActive += true
        vm.onResumed()
        advanceUntilIdle()
        assertEquals(2, core.requests.count { it == Request.RefreshAccount })
        vm.onResumed()
        advanceUntilIdle()
        assertEquals(2, core.requests.count { it == Request.RefreshAccount }, "the payment is seen")
    }

    @Test
    fun aVisitThatEndsWhileTheTunnelStopsOpensNoPageAndSaysSo() = runTest(dispatcher) {
        core.status.value = status(connecting(ConnectErrorCode.AccountExpired), active = false)
        val tunnel = FakeTunnel(core, backgroundScope)
        val vm = AccountViewModel(core)
        val opened = mutableListOf<String>()
        vm.onUnlocked()
        vm.addTime(stop = tunnel) { opened += it }
        runCurrent()
        vm.endVisit()
        advanceUntilIdle()
        assertEquals(1, tunnel.disconnects)
        assertEquals(emptyList(), opened)
        assertEquals(LINK_NOT_OPENED, vm.errorCode)
    }

    @Test
    fun aNumberAfterTheVisitEndedOpensNoPage() = runTest(dispatcher) {
        val vm = AccountViewModel(core)
        val opened = mutableListOf<String>()
        vm.onUnlocked()
        vm.addTime { opened += it }
        vm.endVisit()
        advanceUntilIdle()
        assertEquals(emptyList(), opened)
        assertNull(vm.errorCode, "nothing changed, so nothing to say")
    }

    @Test
    fun noNumberNoPage() = runTest(dispatcher) {
        core.failures[Request.RevealAccountNumber] = IpcError.DISCONNECTED
        val vm = AccountViewModel(core)
        val opened = mutableListOf<String>()
        vm.addTime { opened += it }
        advanceUntilIdle()
        assertEquals(emptyList(), opened)
        assertEquals(IpcError.DISCONNECTED, vm.errorCode)
        assertEquals(false, vm.busy)
    }

    @Test
    fun deleteAndLogOutGoToTheCore() = runTest(dispatcher) {
        val vm = AccountViewModel(core)
        vm.deleteAccount()
        advanceUntilIdle()
        vm.logout()
        advanceUntilIdle()
        assertEquals(listOf<Request>(Request.DeleteAccount, Request.Logout), core.requests)
    }
}

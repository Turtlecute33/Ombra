package app.ombra.ui.connect

import android.os.SystemClock
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import app.ombra.core.model.ExitSelector
import app.ombra.core.model.OneExit
import app.ombra.core.model.OneRelay
import app.ombra.core.model.RelaySelector
import app.ombra.core.model.TunnelMode
import app.ombra.core.model.VpnStatus
import app.ombra.data.CoreRequestException
import app.ombra.data.CoreSource
import app.ombra.data.SettingsEditor
import app.ombra.data.trafficStats
import app.ombra.ipc.Settings
import app.ombra.ui.settings.withRoute
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.flatMapLatest
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

@OptIn(ExperimentalCoroutinesApi::class)
class ConnectViewModel(
    private val core: CoreSource,
    private val editor: SettingsEditor,
    now: () -> Long = SystemClock::elapsedRealtime,
) : ViewModel() {
    private val pending = MutableStateFlow<PendingAction?>(null)
    private var pendingTimeout: Job? = null

    /** Collected all the time, with one gate: an error that lasts still shows when the user returns to Connect. */
    private val shownError = core.status
        .map { (it?.vpnStatus as? VpnStatus.Connecting)?.connectError }
        .gated(now)
        .stateIn(viewModelScope, SharingStarted.Eagerly, null)

    private val exits: List<OneExit> get() = core.exits.value?.value?.exits.orEmpty()
    private val relays: List<OneRelay> get() = core.relays.value?.value.orEmpty()

    private val lists = combine(core.exits, core.relays) { exits, relays ->
        exits?.value?.exits.orEmpty() to relays?.value.orEmpty()
    }

    val state: StateFlow<ConnectUiState> =
        combine(core.status, editor.settings, lists, pending, shownError) { status, settings, (exits, relays), pending, error ->
            connectUiState(status, settings, exits, relays, pending, error)
        }.stateIn(
            viewModelScope,
            SharingStarted.WhileSubscribed(STOP_TIMEOUT_MS),
            // The first frame shows what is known already.
            connectUiState(core.status.value, editor.settings.value, exits, relays, pending = null, error = shownError.value),
        )

    /** Polls the core at 1 Hz while connected and while someone collects (the screen is visible). */
    val stats: StateFlow<LiveStats?> = core.status
        .map { it?.vpnStatus is VpnStatus.Connected }
        .distinctUntilChanged()
        .flatMapLatest { connected -> if (connected) pollStats() else flowOf(null) }
        // The timeout keeps the rate samples over a rotation (PERF-HARDENING-8).
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(STOP_TIMEOUT_MS), null)

    /** Code of the last failed settings change (see [app.ombra.ui.requestErrorText]); the screen shows it once. */
    var errorCode by mutableStateOf<String?>(null)
        private set

    init {
        viewModelScope.launch {
            core.status.collect { status ->
                if (pending.value?.isDone(status?.vpnStatus) == true) clearPending()
            }
        }
    }

    /** Call when the user asks to connect, before the consent flow. */
    fun onConnectRequested() = setPending(PendingAction.Connect)

    fun onDisconnectRequested() = setPending(PendingAction.Disconnect)

    /** The start failed before it reached the VPN service (consent denied, another always-on VPN). */
    fun onStartFailed() = clearPending()

    fun apply(fix: ErrorFix) {
        val change: (Settings) -> Settings = when (fix) {
            ErrorFix.SwitchToStealth -> { s -> s.copy(mode = TunnelMode.Quic) }
            ErrorFix.UseTcpTls -> { s -> s.copy(mode = TunnelMode.TcpTls) }
            ErrorFix.UseFastestRelay -> { s -> s.copy(relay = RelaySelector.Any) }
            ErrorFix.UseFastestExit -> { s -> s.copy(exit = ExitSelector.Any) }
            // The lists of the moment when the change is applied.
            ErrorFix.UseAllowedLocation -> { s ->
                s.withRoute(exits, relays) ?: s
            }
            ErrorFix.OpenAccount, ErrorFix.OpenHosting -> return
        }
        store(change)
    }

    /**
     * Makes the next server of the same city the exit choice (see [nextExitInCity]). While connected, the core
     * then reconnects to it, and it stays the exit after a reconnect.
     */
    fun rotateExit() {
        val id = state.value.rotateExitTo ?: return
        store { it.copy(exit = ExitSelector.Exit(id)) }
    }

    fun errorShown() {
        errorCode = null
    }

    private fun store(change: (Settings) -> Settings) {
        viewModelScope.launch {
            errorCode = null
            try {
                editor.update(change)
            } catch (e: CoreRequestException) {
                errorCode = e.code
            }
        }
    }

    private fun setPending(action: PendingAction) {
        pending.value = action
        pendingTimeout?.cancel()
        // The service may never answer (killed, refused); do not show the optimistic phase forever.
        pendingTimeout = viewModelScope.launch {
            delay(PENDING_TIMEOUT_MS)
            pending.update { if (it == action) null else it }
        }
    }

    private fun clearPending() {
        pendingTimeout?.cancel()
        pending.value = null
    }

    private fun pollStats(): Flow<LiveStats?> = flow {
        val meter = TrafficMeter()
        while (true) {
            val sample = try {
                core.trafficStats()
            } catch (e: CoreRequestException) {
                null
            }
            if (sample != null) emit(meter.next(sample))
            delay(POLL_INTERVAL_MS)
        }
    }

    private companion object {
        const val POLL_INTERVAL_MS = 1_000L
        const val PENDING_TIMEOUT_MS = 20_000L
        const val STOP_TIMEOUT_MS = 5_000L
    }
}

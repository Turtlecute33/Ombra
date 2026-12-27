package app.ombra.vpn

import app.ombra.core.model.CachedValue
import app.ombra.core.model.ExitList
import app.ombra.core.model.OneRelay
import app.ombra.core.model.Status
import app.ombra.ipc.IpcJson
import app.ombra.ipc.Settings
import app.ombra.ipc.StateKind
import app.ombra.ipc.StatusSanitizer
import app.ombra.ipc.SystemState
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.distinctUntilChangedBy
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.map
import kotlinx.serialization.KSerializer
import kotlinx.serialization.builtins.ListSerializer

/**
 * The JSON that IStateListener receives, per [StateKind]. Status leaves the process sanitized;
 * versioned values go out only when their version changes; relays go without their TLS
 * certificates, which the UI has no use for and which make the binder payload large.
 */
class StateFeed(
    private val status: StateFlow<Status?>,
    private val exits: StateFlow<CachedValue<ExitList>?>,
    private val relays: StateFlow<CachedValue<List<OneRelay>>?>,
    private val settings: StateFlow<Settings>,
    private val system: StateFlow<SystemState>,
) {
    /**
     * One flow of JSON per kind: every change after the value that is current when the collection
     * starts. [snapshot] gives that value to a new listener, so it is not encoded twice (OMBRA-PERF-004).
     */
    fun changes(): Map<Int, Flow<String>> = mapOf(
        StateKind.STATUS to status.distinctUntilChangedBy { it?.version }.drop(1).filterNotNull().map(::statusJson),
        StateKind.EXITS to exits.distinctUntilChangedBy { it?.version }.drop(1).filterNotNull().map { exitsJson(it) },
        StateKind.RELAYS to relays.distinctUntilChangedBy { it?.version }.drop(1).filterNotNull().map { relaysJson(it) },
        StateKind.SETTINGS to settings.drop(1).map(::settingsJson),
        StateKind.SYSTEM to system.drop(1).map(::systemJson),
    )

    /**
     * The current value of every kind that has one, for a new listener. The settings go before the status, which
     * opens the first screen, and the lists go last: they take the longest to decode, and the route card must not wait for them.
     */
    fun snapshot(): List<Pair<Int, String>> = buildList {
        add(StateKind.SETTINGS to settingsJson(settings.value))
        add(StateKind.SYSTEM to systemJson(system.value))
        status.value?.let { add(StateKind.STATUS to statusJson(it)) }
        exits.value?.let { add(StateKind.EXITS to exitsJson(it)) }
        relays.value?.let { add(StateKind.RELAYS to relaysJson(it)) }
    }

    private fun statusJson(status: Status): String = StatusSanitizer.sanitizedJson(status)

    // The lists are large and seldom change; each new listener (each return to the app) gets the
    // same JSON again (PERF-HARDENING-3).
    private val exitsJson = Memo<CachedValue<ExitList>> { IpcJson.encodeToString(EXITS, it) }

    private val relaysJson = Memo<CachedValue<List<OneRelay>>> { relays ->
        IpcJson.encodeToString(RELAYS, relays.copy(value = relays.value.map { it.copy(tlsCert = "") }))
    }

    private fun settingsJson(settings: Settings): String = IpcJson.encodeToString(Settings.serializer(), settings)

    private fun systemJson(system: SystemState): String = IpcJson.encodeToString(SystemState.serializer(), system)

    /** The JSON of the last value; the flows give a new object for each change. */
    private class Memo<T : Any>(private val encode: (T) -> String) {
        @Volatile
        private var last: Pair<T, String>? = null

        operator fun invoke(value: T): String =
            last?.takeIf { it.first === value }?.second ?: encode(value).also { last = value to it }
    }

    private companion object {
        val EXITS: KSerializer<CachedValue<ExitList>> = CachedValue.serializer(ExitList.serializer())
        val RELAYS: KSerializer<CachedValue<List<OneRelay>>> = CachedValue.serializer(ListSerializer(OneRelay.serializer()))
    }
}

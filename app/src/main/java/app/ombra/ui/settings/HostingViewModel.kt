package app.ombra.ui.settings

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import app.ombra.core.model.HostingRules
import app.ombra.core.model.OneExit
import app.ombra.core.model.OneRelay
import app.ombra.data.CoreRequestException
import app.ombra.data.CoreSource
import app.ombra.data.SettingsEditor
import app.ombra.ipc.Settings
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch

/** A stricter rule that needs a new location choice: [moves] tells which. The user must confirm it. */
class HostingQuestion(val change: (HostingRules) -> HostingRules, val moves: List<SideMove>)

/** The page of the hosting rules. A change never takes the last route away (see [withHostingChange]). */
class HostingViewModel(
    private val core: CoreSource,
    private val editor: SettingsEditor,
    /** Builds the rows, off the main thread. */
    compute: CoroutineDispatcher = Dispatchers.Default,
) : ViewModel() {
    /** Null until the first rows are ready. */
    val state: StateFlow<HostingUiState?> = combine(editor.settings, core.exits, core.relays) { settings, exits, relays ->
        hostingUiState(settings ?: Settings(), exits?.value?.exits, relays?.value)
    }.flowOn(compute)
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(STOP_TIMEOUT_MS), null)

    /** Here and not in the screen, so that it survives a rotation. */
    var question by mutableStateOf<HostingQuestion?>(null)
        private set

    /** Code of the last failed request (see [app.ombra.ui.requestErrorText]); the screen shows it once. */
    var errorCode by mutableStateOf<String?>(null)
        private set

    private val exits: List<OneExit>? get() = core.exits.value?.value?.exits
    private val relays: List<OneRelay>? get() = core.relays.value?.value

    /** Stores [change], or asks first when its [effect] (from the [state]) moves the location. */
    fun change(effect: HostingChange, change: (HostingRules) -> HostingRules) {
        when (effect) {
            HostingChange.Free -> store { it.withHostingChange(change, exits, relays, moveLocation = false) }
            is HostingChange.MovesLocation -> {
                val settings = editor.settings.value ?: return
                question = HostingQuestion(change, settings.movesTo(effect.to, exits.orEmpty(), relays.orEmpty()))
            }
            HostingChange.Locked -> Unit
        }
    }

    /** Yes to the [question]: the rule and the location change together. */
    fun confirm() {
        val asked = question ?: return
        val settings = editor.settings.value ?: return
        val next = settings.withHostingChange(asked.change, exits, relays, moveLocation = true)
        val moves = settings.movesTo(next, exits.orEmpty(), relays.orEmpty())
        // New lists can change the answer while the question is open: then ask again.
        question = if (moves.isNotEmpty() && moves != asked.moves) HostingQuestion(asked.change, moves) else null
        if (question == null) store { it.withHostingChange(asked.change, exits, relays, moveLocation = true) }
    }

    fun dismiss() {
        question = null
    }

    fun allowAll() = store { it.copy(hosting = HostingRules()) }

    fun errorShown() {
        errorCode = null
    }

    private fun store(transform: (Settings) -> Settings) {
        viewModelScope.launch {
            errorCode = null
            try {
                editor.update(transform)
            } catch (e: CoreRequestException) {
                errorCode = e.code
            }
        }
    }

    private companion object {
        const val STOP_TIMEOUT_MS = 5_000L
    }
}

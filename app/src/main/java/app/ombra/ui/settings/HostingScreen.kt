package app.ombra.ui.settings

import androidx.compose.foundation.layout.padding
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import app.ombra.R
import app.ombra.data.CoreSource
import app.ombra.data.SettingsEditor
import app.ombra.ui.components.ConfirmDialog
import app.ombra.ui.components.Notice
import app.ombra.ui.components.NoticeTone
import app.ombra.ui.components.RequestErrorMessage
import app.ombra.ui.components.RowGroup
import app.ombra.ui.components.SectionHeader
import app.ombra.ui.components.SwitchRow
import app.ombra.ui.nav.LocationSide
import app.ombra.ui.theme.Spacing

/** The hosting rules: different companies for the two hops, and the companies that each hop may use. */
@Composable
fun HostingScreen(core: CoreSource, editor: SettingsEditor, onBack: () -> Unit) {
    val vm = viewModel { HostingViewModel(core, editor) }
    val state by vm.state.collectAsStateWithLifecycle()
    RequestErrorMessage(vm.errorCode, vm::errorShown)

    SettingsPage(stringResource(R.string.hosting_title), onBack) {
        // Null for a moment only: the rows come from the server lists, off the main thread.
        state?.let { HostingContent(it, vm) }
    }

    vm.question?.let { question ->
        ConfirmDialog(
            title = stringResource(R.string.hosting_move_title),
            text = question.moves.map { move ->
                val reason = if (move.side == LocationSide.Exit) R.string.hosting_move_exit else R.string.hosting_move_entry
                "${stringResource(reason)} ${moveText(move)}"
            }.joinToString("\n\n"),
            confirmLabel = stringResource(R.string.hosting_move_confirm),
            onConfirm = vm::confirm,
            onDismiss = vm::dismiss,
        )
    }
}

@Composable
private fun HostingContent(state: HostingUiState, vm: HostingViewModel) {
    val noticeModifier = Modifier.padding(horizontal = Spacing.screen, vertical = Spacing.s)
    if (state.blocked) {
        Notice(
            text = stringResource(R.string.hosting_blocked),
            tone = NoticeTone.Error,
            actionLabel = stringResource(R.string.hosting_allow_all),
            onAction = vm::allowAll,
            modifier = noticeModifier,
        )
    }
    if (!state.listsLoaded) {
        Notice(text = stringResource(R.string.hosting_lists_missing), tone = NoticeTone.Info, modifier = noticeModifier)
    }
    GroupNote(stringResource(R.string.hosting_note))
    RowGroup(Modifier.padding(top = Spacing.m)) {
        val locked = state.different == HostingChange.Locked
        SwitchRow(
            title = stringResource(R.string.hosting_different),
            supporting = stringResource(
                if (locked && state.lockedIsLastRoute) R.string.hosting_different_locked else R.string.hosting_different_detail,
            ),
            checked = state.rules.different,
            enabled = !locked,
            onCheckedChange = { on -> vm.change(state.different) { it.copy(different = on) } },
        )
    }
    HopRules(LocationSide.Entry, state) { row, used -> vm.change(row.change) { it.withEntry(row.company, excluded = !used) } }
    HopRules(LocationSide.Exit, state) { row, used -> vm.change(row.change) { it.withExit(row.company, excluded = !used) } }
    GroupNote(stringResource(R.string.hosting_source_note), Modifier.padding(top = Spacing.l))
}

/** One switch for each company of a hop: on means that the hop may use it. */
@Composable
private fun HopRules(side: LocationSide, state: HostingUiState, onChange: (HostingRow, Boolean) -> Unit) {
    val exit = side == LocationSide.Exit
    val rows = if (exit) state.exit else state.entry
    val unknown = if (exit) state.unknownExit else state.unknownEntry
    if (rows.isEmpty() && unknown == 0) return
    SectionHeader(stringResource(if (exit) R.string.route_exit else R.string.route_entry))
    if (rows.isNotEmpty()) {
        RowGroup {
            rows.forEach { row ->
                key(row.company) {
                    val locked = row.change == HostingChange.Locked
                    SwitchRow(
                        title = row.company,
                        supporting = when {
                            locked && state.lockedIsLastRoute -> stringResource(R.string.hosting_needed)
                            // Without the list the number is not known.
                            !state.listsLoaded && row.servers == 0 -> null
                            else -> pluralStringResource(
                                if (exit) R.plurals.locations_servers else R.plurals.hosting_relays,
                                row.servers,
                                row.servers,
                            )
                        },
                        checked = row.used,
                        enabled = !locked,
                        onCheckedChange = { used -> onChange(row, used) },
                    )
                }
            }
        }
    }
    if (unknown > 0) {
        GroupNote(pluralStringResource(if (exit) R.plurals.hosting_unknown_exit else R.plurals.hosting_unknown_entry, unknown, unknown))
    }
}

/** A locked rule would take the last route away. Without the lists, or with no route left, that is not the reason. */
private val HostingUiState.lockedIsLastRoute: Boolean get() = listsLoaded && !blocked

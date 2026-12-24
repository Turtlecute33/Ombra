package app.ombra.ui.settings

import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import app.ombra.R
import app.ombra.core.model.ExitSelector
import app.ombra.core.model.OneExit
import app.ombra.core.model.OneRelay
import app.ombra.core.model.RelaySelector
import app.ombra.core.model.matches
import app.ombra.ipc.Settings
import app.ombra.ui.nav.LocationSide

/** A new location choice of [side], from [withRoute]: another server of [city], or Fastest when it is null. */
@Immutable
data class SideMove(val side: LocationSide, val city: String?)

/** The sides whose location choice is different in [to], the exit first. The lists give the city names. */
fun Settings.movesTo(to: Settings, exits: List<OneExit>, relays: List<OneRelay>): List<SideMove> = listOfNotNull(
    to.exit.takeIf { it != exit }?.let { new ->
        SideMove(LocationSide.Exit, (new as? ExitSelector.City)?.let { exits.firstOrNull(it::matches)?.cityName ?: it.cityCode.uppercase() })
    },
    to.relay.takeIf { it != relay }?.let { new ->
        SideMove(LocationSide.Entry, (new as? RelaySelector.City)?.let { relays.firstOrNull(it::matches)?.cityName ?: it.cityCode.uppercase() })
    },
)

/** The hosting rules in one line, for the Settings tab; null is no rule. */
@Composable
fun hostingSummary(mark: HostingMark?): String {
    if (mark == null) return stringResource(R.string.hosting_summary_none)
    return listOfNotNull(
        if (mark.different) stringResource(R.string.hosting_different) else null,
        if (mark.excluded > 0) pluralStringResource(R.plurals.hosting_summary_excluded, mark.excluded, mark.excluded) else null,
    ).joinToString()
}

/** The result of [move] as a sentence, for a question. */
@Composable
fun moveText(move: SideMove): String {
    val exit = move.side == LocationSide.Exit
    return if (move.city == null) {
        stringResource(if (exit) R.string.hosting_use_fastest_exit else R.string.hosting_use_fastest_entry)
    } else {
        stringResource(if (exit) R.string.hosting_use_city_exit else R.string.hosting_use_city_entry, move.city)
    }
}

package app.ombra.ui.settings

import androidx.compose.runtime.Immutable
import app.ombra.core.model.ExitSelector
import app.ombra.core.model.HostingRules
import app.ombra.core.model.OneExit
import app.ombra.core.model.OneRelay
import app.ombra.core.model.RelaySelector
import app.ombra.core.model.hopAllowed
import app.ombra.core.model.matches
import app.ombra.ipc.Settings
import app.ombra.ui.nav.LocationSide

// The one place that keeps the hosting rules and the location choice free of clashes. Rust enforces
// the rules in all cases; this code prevents settings that Rust can only refuse. A route is an entry
// relay and an exit that fit the location choice and the rules.

/**
 * True when a route is possible. A choice that matches no server of its list counts as Fastest: a
 * server that left the list has its own message and must not look like a clash of the rules.
 */
fun Settings.hasRoute(exits: List<OneExit>, relays: List<OneRelay>): Boolean {
    val exitCompanies = exit.companies(exits)
    return relay.companies(relays).any { entry -> exitCompanies.any { hosting.allows(entry, it) } }
}

/** True when the rules leave no route. Without both lists nothing is known, so the answer is false. */
fun Settings.routeBlocked(exits: List<OneExit>?, relays: List<OneRelay>?): Boolean =
    hosting.isActive && !exits.isNullOrEmpty() && !relays.isNullOrEmpty() && !hasRoute(exits, relays)

/**
 * These settings with the smallest change of the location choice that gives a route, or null when no
 * change helps. The rules stay as they are, and so does the side [keep]. The steps of a side are: as
 * chosen (0), the city of a chosen server (1), Fastest (2). The smallest sum of both sides comes first;
 * for the same sum, the exit changes before the relay.
 */
fun Settings.withRoute(exits: List<OneExit>, relays: List<OneRelay>, keep: LocationSide? = null): Settings? {
    val exitCity = (exit as? ExitSelector.Exit)?.let { chosen -> exits.firstOrNull(chosen::matches) }
        ?.let { ExitSelector.City(it.countryCode, it.cityCode) }
    val relayCity = (relay as? RelaySelector.Relay)?.let { chosen -> relays.firstOrNull(chosen::matches) }
        ?.let { RelaySelector.City(it.countryCode, it.cityCode) }
    val exitSteps = if (keep == LocationSide.Exit) listOf(exit) else listOf(exit, exitCity, ExitSelector.Any)
    val relaySteps = if (keep == LocationSide.Entry) listOf(relay) else listOf(relay, relayCity, RelaySelector.Any)
    for (sum in 0..exitSteps.lastIndex + relaySteps.lastIndex) {
        for (step in sum downTo 0) {
            val exitStep = exitSteps.getOrNull(step) ?: continue
            val relayStep = relaySteps.getOrNull(sum - step) ?: continue
            val candidate = copy(exit = exitStep, relay = relayStep)
            if (candidate.hasRoute(exits, relays)) return candidate
        }
    }
    return null
}

/**
 * True when a server of [company] on [side] can be part of a route with some server of the other side.
 * [otherCompanies] holds the companies of all servers of the other list (null in the set is an unknown
 * company). When it is null or empty, that list is not loaded: only the rule of this hop counts then,
 * and with [HostingRules.different] the company must be known.
 */
fun HostingRules.usable(side: LocationSide, company: String?, otherCompanies: Set<String?>?): Boolean = when {
    otherCompanies.isNullOrEmpty() ->
        hopAllowed(company, if (side == LocationSide.Exit) excludedExit else excludedEntry) && (!different || !company.isNullOrBlank())
    side == LocationSide.Exit -> otherCompanies.any { allows(entry = it, exit = company) }
    else -> otherCompanies.any { allows(entry = company, exit = it) }
}

/** What happens when the user makes a rule stricter. */
@Immutable
sealed interface HostingChange {
    /** The rule can change, and the location choice stays. */
    data object Free : HostingChange

    /** A route stays only with a different location choice: [to] has the new rule and that choice. */
    data class MovesLocation(val to: Settings) : HostingChange

    /** No route stays, or the lists are not loaded. */
    data object Locked : HostingChange
}

/**
 * One company of a hop. [used] is false when the user excluded it. [change] is for the exclusion of a
 * used company; an excluded one can always be allowed again.
 */
@Immutable
data class HostingRow(val company: String, val servers: Int, val used: Boolean, val change: HostingChange)

/** What the page of the hosting rules shows. */
@Immutable
data class HostingUiState(
    val rules: HostingRules,
    val listsLoaded: Boolean,
    /** For [HostingRules.different] to go on; Free when it is on. */
    val different: HostingChange,
    val entry: List<HostingRow>,
    val exit: List<HostingRow>,
    /** Servers without a known company. */
    val unknownEntry: Int,
    val unknownExit: Int,
    /** The rules leave no route now, with any location choice. */
    val blocked: Boolean,
)

/** The page of the hosting rules: the companies of each hop, and what each stricter rule would do. */
fun hostingUiState(settings: Settings, exits: List<OneExit>?, relays: List<OneRelay>?): HostingUiState {
    val rules = settings.hosting
    val entryCompanies = relays.orEmpty().map { it.hosting.known() }
    val exitCompanies = exits.orEmpty().map { it.hosting.known() }
    fun changeTo(stricter: HostingRules) = settings.changeTo(stricter, exits, relays)
    return HostingUiState(
        rules = rules,
        listsLoaded = !exits.isNullOrEmpty() && !relays.isNullOrEmpty(),
        different = if (rules.different) HostingChange.Free else changeTo(rules.copy(different = true)),
        entry = hostingRows(entryCompanies, rules.excludedEntry) { changeTo(rules.withEntry(it, excluded = true)) },
        exit = hostingRows(exitCompanies, rules.excludedExit) { changeTo(rules.withExit(it, excluded = true)) },
        unknownEntry = entryCompanies.count { it == null },
        unknownExit = exitCompanies.count { it == null },
        blocked = settings.copy(exit = ExitSelector.Any, relay = RelaySelector.Any).routeBlocked(exits, relays),
    )
}

/**
 * These settings with [change] of the rules, for use inside a SettingsEditor transform. Looser or equal
 * rules always apply. Stricter rules apply only with both lists loaded and a route left. When the route
 * needs a different location choice, the rules and that choice change together if [moveLocation];
 * else nothing changes. So a change never takes the last route away.
 */
fun Settings.withHostingChange(
    change: (HostingRules) -> HostingRules,
    exits: List<OneExit>?,
    relays: List<OneRelay>?,
    moveLocation: Boolean,
): Settings {
    val rules = change(hosting).normalized()
    if (rules.isWithin(hosting)) return copy(hosting = rules)
    return when (val result = changeTo(rules, exits, relays)) {
        HostingChange.Free -> copy(hosting = rules)
        is HostingChange.MovesLocation -> if (moveLocation) result.to else this
        HostingChange.Locked -> this
    }
}

/** The hosting rules in short, for texts. [excluded] counts each company once, also when both hops exclude it. */
@Immutable
data class HostingMark(val different: Boolean, val excluded: Int)

/** The short form of these rules; null when no rule is active. */
fun HostingRules.mark(): HostingMark? =
    if (isActive) HostingMark(different, (excludedEntry + excludedExit).size) else null

/** The companies of the exits of this choice, all exits when it matches none; null is an unknown company. */
internal fun ExitSelector.companies(exits: List<OneExit>): Set<String?> =
    exits.filter(::matches).ifEmpty { exits }.mapTo(HashSet()) { it.hosting.known() }

/** The companies of the relays of this choice, all relays when it matches none; null is an unknown company. */
internal fun RelaySelector.companies(relays: List<OneRelay>): Set<String?> =
    relays.filter(::matches).ifEmpty { relays }.mapTo(HashSet()) { it.hosting.known() }

private fun String?.known(): String? = this?.ifBlank { null }

private fun Settings.changeTo(stricter: HostingRules, exits: List<OneExit>?, relays: List<OneRelay>?): HostingChange {
    if (exits.isNullOrEmpty() || relays.isNullOrEmpty()) return HostingChange.Locked
    val next = copy(hosting = stricter)
    return when (val route = next.withRoute(exits, relays)) {
        null -> HostingChange.Locked
        next -> HostingChange.Free
        else -> HostingChange.MovesLocation(route)
    }
}

private fun HostingRules.isWithin(old: HostingRules): Boolean =
    (!different || old.different) && old.excludedEntry.containsAll(excludedEntry) && old.excludedExit.containsAll(excludedExit)

private fun hostingRows(companies: List<String?>, excluded: Set<String>, change: (String) -> HostingChange): List<HostingRow> {
    val servers = companies.filterNotNull().groupingBy { it }.eachCount()
    return (servers.keys + excluded).sortedWith(String.CASE_INSENSITIVE_ORDER).map { company ->
        val used = company !in excluded
        HostingRow(company, servers[company] ?: 0, used, if (used) change(company) else HostingChange.Free)
    }
}

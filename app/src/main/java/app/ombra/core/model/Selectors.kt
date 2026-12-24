package app.ombra.core.model

import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable

// Variant tags are camelCase; the fields inside are snake_case (serde does not rename them).

/** Which exit to use (rustlib `ExitSelector`). Copy codes verbatim from the exit list. */
@Serializable(with = ExitSelectorSerializer::class)
sealed interface ExitSelector {
    /** Fastest: any exit, ranked near the chosen relay. */
    @Serializable
    @SerialName("any")
    data object Any : ExitSelector

    @Serializable
    @SerialName("exit")
    data class Exit(val id: String) : ExitSelector

    @Serializable
    @SerialName("country")
    data class Country(@SerialName("country_code") val countryCode: String) : ExitSelector

    @Serializable
    @SerialName("city")
    data class City(
        @SerialName("country_code") val countryCode: String,
        @SerialName("city_code") val cityCode: String,
    ) : ExitSelector
}

/** True when this choice covers [exit]. Codes are compared as they are, as in Rust. */
fun ExitSelector.matches(exit: OneExit): Boolean = when (this) {
    ExitSelector.Any -> true
    is ExitSelector.Country -> exit.countryCode == countryCode
    is ExitSelector.City -> exit.countryCode == countryCode && exit.cityCode == cityCode
    is ExitSelector.Exit -> exit.id == id
}

internal object ExitSelectorSerializer : ExternallyTaggedSerializer<ExitSelector>(
    "app.ombra.ExitSelector",
    ExitSelector.Any::class to ExitSelector.Any.serializer(),
    ExitSelector.Exit::class to ExitSelector.Exit.serializer(),
    ExitSelector.Country::class to ExitSelector.Country.serializer(),
    ExitSelector.City::class to ExitSelector.City.serializer(),
)

/** Which entry relay to use (fork patch P1). An empty match fails the connect with `noRelay`. */
@Serializable(with = RelaySelectorSerializer::class)
sealed interface RelaySelector {
    /** Race all relays and take the fastest (upstream behaviour). */
    @Serializable
    @SerialName("any")
    data object Any : RelaySelector

    @Serializable
    @SerialName("relay")
    data class Relay(val id: String) : RelaySelector

    @Serializable
    @SerialName("country")
    data class Country(@SerialName("country_code") val countryCode: String) : RelaySelector

    @Serializable
    @SerialName("city")
    data class City(
        @SerialName("country_code") val countryCode: String,
        @SerialName("city_code") val cityCode: String,
    ) : RelaySelector
}

/** True when this choice covers [relay]. Codes are compared as they are, as in Rust. */
fun RelaySelector.matches(relay: OneRelay): Boolean = when (this) {
    RelaySelector.Any -> true
    is RelaySelector.Country -> relay.countryCode == countryCode
    is RelaySelector.City -> relay.countryCode == countryCode && relay.cityCode == cityCode
    is RelaySelector.Relay -> relay.id == id
}

internal object RelaySelectorSerializer : ExternallyTaggedSerializer<RelaySelector>(
    "app.ombra.RelaySelector",
    RelaySelector.Any::class to RelaySelector.Any.serializer(),
    RelaySelector.Relay::class to RelaySelector.Relay.serializer(),
    RelaySelector.Country::class to RelaySelector.Country.serializer(),
    RelaySelector.City::class to RelaySelector.City.serializer(),
)

/** Transport of the tunnel (fork patch P1). */
@Serializable
enum class TunnelMode {
    /** WireGuard inside QUIC datagrams to the relay (upstream default). */
    @SerialName("quic")
    Quic,

    /** WireGuard over TLS/TCP for networks that block UDP; same effect as the `tcpTlsTunnel` flag. */
    @SerialName("tcpTls")
    TcpTls,

    /** Plain WireGuard over UDP to the relay (fork patch P5). */
    @SerialName("wireguardUdp")
    WireguardUdp,
}

/**
 * Rules for the hosting companies of the two hops (fork patch P53). Rust enforces them and fails the
 * connect with `noAllowedServer`; [allows] is the same predicate, so that the app can prevent a clash.
 */
@Serializable
data class HostingRules(
    /** The entry relay and the exit must be at two different companies. */
    val different: Boolean = false,
    /** Companies that the entry relay must not use. */
    val excludedEntry: Set<String> = emptySet(),
    /** Companies that the exit must not use. */
    val excludedExit: Set<String> = emptySet(),
) {
    /** False when these rules allow every server. */
    val isActive: Boolean get() = different || excludedEntry.isNotEmpty() || excludedExit.isNotEmpty()

    /**
     * True when a route from a relay at [entry] to an exit at [exit] obeys the rules. Null or blank is
     * an unknown company: it is refused only on a hop that a rule touches.
     */
    fun allows(entry: String?, exit: String?): Boolean =
        hopAllowed(entry, excludedEntry) && hopAllowed(exit, excludedExit) &&
            (!different || (!entry.isNullOrBlank() && !exit.isNullOrBlank() && entry != exit))

    /** Cleans and sorts the names. The order is part of the JSON, so the same rules always give the same JSON. */
    fun normalized(): HostingRules = copy(excludedEntry = clean(excludedEntry), excludedExit = clean(excludedExit))

    /** These rules with [company] excluded or allowed for the entry relay. A second apply changes nothing. */
    fun withEntry(company: String, excluded: Boolean): HostingRules =
        copy(excludedEntry = excludedEntry.with(company, excluded)).normalized()

    /** These rules with [company] excluded or allowed for the exit. A second apply changes nothing. */
    fun withExit(company: String, excluded: Boolean): HostingRules =
        copy(excludedExit = excludedExit.with(company, excluded)).normalized()

    companion object {
        const val MAX_COMPANIES = 64
        const val MAX_NAME_LENGTH = 64

        private fun Set<String>.with(company: String, excluded: Boolean): Set<String> =
            if (excluded) this + company.trim() else this - company.trim()

        private fun clean(names: Set<String>): Set<String> = names
            .map { it.trim().take(MAX_NAME_LENGTH).trimEnd() }
            .filter(String::isNotEmpty)
            .distinct()
            .sorted()
            .take(MAX_COMPANIES)
            .toSet()
    }
}

/** The rule of one hop: with an exclusion, the company must be known and not excluded. */
internal fun hopAllowed(company: String?, excluded: Set<String>): Boolean =
    excluded.isEmpty() || (!company.isNullOrBlank() && company !in excluded)

/** Target of `setTunnelArgs`; every field after `exit` is a fork addition with a serde default. */
@Serializable
data class TunnelArgs(
    val exit: ExitSelector = ExitSelector.Any,
    val relay: RelaySelector = RelaySelector.Any,
    val mode: TunnelMode = TunnelMode.Quic,
    /** Only for [TunnelMode.WireguardUdp]; Rust clamps it to [UDP_MTU_MIN]..[UDP_MTU_MAX]. */
    val udpMtu: Int? = null,
    val hosting: HostingRules = HostingRules(),
) {
    companion object {
        const val UDP_MTU_MIN = 1280
        const val UDP_MTU_MAX = 1420

        fun of(
            exit: ExitSelector,
            relay: RelaySelector,
            mode: TunnelMode,
            udpMtu: Int,
            hosting: HostingRules = HostingRules(),
        ): TunnelArgs = TunnelArgs(
            exit = exit,
            relay = relay,
            mode = mode,
            udpMtu = if (mode == TunnelMode.WireguardUdp) udpMtu.coerceIn(UDP_MTU_MIN, UDP_MTU_MAX) else null,
            hosting = hosting.normalized(),
        )
    }
}

/** A favourite exit location (`setPinnedExits`). [pinnedAt] is in Unix seconds. */
@Serializable
data class PinnedLocation(
    @SerialName("country_code") val countryCode: String,
    @SerialName("city_code") val cityCode: String,
    @SerialName("pinned_at") val pinnedAt: Long,
)

/** Mullvad DNS content blocking. Rust requires all 6 fields. Works only on Mullvad exits. */
@Serializable
data class DnsContentBlock(
    val ad: Boolean = false,
    val tracker: Boolean = false,
    val malware: Boolean = false,
    val adult: Boolean = false,
    val gambling: Boolean = false,
    val socialMedia: Boolean = false,
)

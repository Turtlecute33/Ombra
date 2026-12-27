package app.ombra.vpn

import app.ombra.ipc.SystemState

/**
 * What the LinkProperties of the physical network tell us. NetworkMonitor reads it only when they
 * change, because the interface lookups cost syscalls.
 */
data class LinkFacts(
    val interfaceName: String?,
    /** -1 when unknown. */
    val interfaceIndex: Int,
    /** CLAT-aware MTU (see [clatAwareMtu]), 0 when unknown. */
    val mtu: Int,
    /** Set only in strict mode (a host name). */
    val privateDnsServer: String?,
)

/** The arguments of RustFfi.setNetworkInterface. */
data class RustNetwork(val name: String, val index: Int, val networkHandle: Long, val mtuHint: Int)

/** Prefix of the IPv4 interface that clatd stacks on an IPv6-only network (464XLAT). */
const val CLAT_INTERFACE_PREFIX = "v4-"

/**
 * The MTU that IPv4 packets can use. Rust sends IPv4 only, and on an IPv6-only network they go
 * through the CLAT interface, whose MTU is smaller than the base one. 0 means unknown.
 */
fun clatAwareMtu(interfaceMtu: Int, clatMtu: Int): Int = listOf(interfaceMtu, clatMtu).filter { it > 0 }.minOrNull() ?: 0

/** Null when Rust cannot use the network yet: Rust needs a name and an index >= 1. */
fun rustNetwork(networkHandle: Long, link: LinkFacts?): RustNetwork? {
    val name = link?.interfaceName ?: return null
    if (link.interfaceIndex < 1) return null
    return RustNetwork(name, link.interfaceIndex, networkHandle, link.mtu)
}

/**
 * The facts after a failed interface lookup: an interface keeps its index while it exists, so [reported], which Rust
 * has now, still counts for the same interface. Without it the network would read as lost and end a live tunnel.
 */
fun LinkFacts.afterFailedLookup(reported: RustNetwork?): LinkFacts =
    if (reported != null && reported.name == interfaceName) copy(interfaceIndex = reported.index, mtu = reported.mtuHint) else this

/** [link] null means "no network". */
fun SystemState.withNetwork(link: LinkFacts?): SystemState = copy(privateDnsServer = link?.privateDnsServer)

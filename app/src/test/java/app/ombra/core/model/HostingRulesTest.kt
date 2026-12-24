package app.ombra.core.model

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class HostingRulesTest {
    @Test
    fun noRuleAllowsEveryServer() {
        val none = HostingRules()
        assertFalse(none.isActive)
        listOf("A", "B", "", null).forEach { entry ->
            listOf("A", "B", "", null).forEach { exit -> assertTrue(none.allows(entry, exit), "$entry $exit") }
        }
    }

    @Test
    fun differentNeedsTwoKnownCompanies() {
        val rules = HostingRules(different = true)
        assertTrue(rules.isActive)
        assertTrue(rules.allows("A", "B"))
        assertFalse(rules.allows("A", "A"))
        assertFalse(rules.allows(null, "B"))
        assertFalse(rules.allows("A", null))
        assertFalse(rules.allows(null, null))
        // Two blank names are not two companies.
        assertFalse(rules.allows("", " "))
        assertFalse(rules.allows("A", " "))
    }

    @Test
    fun anExclusionTouchesOnlyItsHop() {
        val entry = HostingRules(excludedEntry = setOf("A"))
        assertTrue(entry.isActive)
        assertFalse(entry.allows("A", "B"))
        assertTrue(entry.allows("B", "A"))
        assertTrue(entry.allows("B", null), "no rule for the exit")
        assertFalse(entry.allows(null, "B"), "an unknown company could be the excluded one")
        assertFalse(entry.allows("", "B"))

        val exit = HostingRules(excludedExit = setOf("A"))
        assertTrue(exit.isActive)
        assertFalse(exit.allows("B", "A"))
        assertTrue(exit.allows("A", "B"))
        assertTrue(exit.allows(null, "B"))
        assertFalse(exit.allows("B", null))
    }

    @Test
    fun allRulesCountTogether() {
        val rules = HostingRules(different = true, excludedEntry = setOf("A"), excludedExit = setOf("B"))
        assertTrue(rules.allows("B", "A"))
        assertTrue(rules.allows("C", "A"))
        assertFalse(rules.allows("C", "C"))
        assertFalse(rules.allows("A", "C"))
        assertFalse(rules.allows("C", "B"))
    }

    @Test
    fun normalizedTrimsSortsAndDropsBlankNames() {
        val rules = HostingRules(excludedEntry = linkedSetOf(" M247", "DataPacket", "M247", "", "  "), excludedExit = linkedSetOf("b", "B", "a"))
        val clean = rules.normalized()
        assertEquals(listOf("DataPacket", "M247"), clean.excludedEntry.toList())
        assertEquals(listOf("B", "a", "b"), clean.excludedExit.toList())
        assertEquals(clean, clean.normalized())
        assertFalse(HostingRules(excludedExit = setOf(" ")).normalized().isActive)
    }

    @Test
    fun normalizedLimitsTheNumberAndTheLengthOfNames() {
        val names = (100..199).map { "company $it" }.toSet()
        val clean = HostingRules(excludedEntry = names, excludedExit = setOf("x".repeat(65))).normalized()
        assertEquals(names.sorted().take(64), clean.excludedEntry.toList())
        assertEquals(setOf("x".repeat(64)), clean.excludedExit)
    }

    @Test
    fun aSecondApplyOfAnExclusionChangesNothing() {
        val entry = HostingRules().withEntry("M247", excluded = true)
        assertEquals(HostingRules(excludedEntry = setOf("M247")), entry)
        assertEquals(entry, entry.withEntry("M247", excluded = true))
        val exit = entry.withExit("DataPacket", excluded = true)
        assertEquals(HostingRules(excludedEntry = setOf("M247"), excludedExit = setOf("DataPacket")), exit)
        assertEquals(exit, exit.withExit("DataPacket", excluded = true))

        val allowed = exit.withEntry("M247", excluded = false)
        assertEquals(HostingRules(excludedExit = setOf("DataPacket")), allowed)
        assertEquals(allowed, allowed.withEntry("M247", excluded = false))
        assertEquals(HostingRules(), allowed.withExit("DataPacket", excluded = false))
    }

    @Test
    fun theOrderOfTheChangesDoesNotShowInTheJson() {
        val ab = HostingRules().withExit("A", true).withExit("B", true)
        val ba = HostingRules().withExit("B", true).withExit("A", true)
        fun json(rules: HostingRules) = CoreJson.encodeToString(HostingRules.serializer(), rules)
        assertEquals("""{"different":false,"excludedEntry":[],"excludedExit":["A","B"]}""", json(ab))
        assertEquals(json(ab), json(ba))
    }

    @Test
    fun selectorsMatchLikeRust() {
        val exit = OneExit("e1", "se", "sto", "Stockholm")
        val relay = OneRelay("r1", "se", "sto", "Stockholm")
        assertTrue(listOf(ExitSelector.Any, ExitSelector.Country("se"), ExitSelector.City("se", "sto"), ExitSelector.Exit("e1")).all { it.matches(exit) })
        assertTrue(listOf(RelaySelector.Any, RelaySelector.Country("se"), RelaySelector.City("se", "sto"), RelaySelector.Relay("r1")).all { it.matches(relay) })
        assertTrue(listOf(ExitSelector.Country("SE"), ExitSelector.City("no", "sto"), ExitSelector.City("se", "got"), ExitSelector.Exit("E1")).none { it.matches(exit) })
        assertTrue(listOf(RelaySelector.Country("SE"), RelaySelector.City("no", "sto"), RelaySelector.City("se", "got"), RelaySelector.Relay("R1")).none { it.matches(relay) })
    }
}

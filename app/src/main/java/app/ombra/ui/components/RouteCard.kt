package app.ombra.ui.components

import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import app.ombra.R
import app.ombra.ui.settings.HostingMark
import app.ombra.ui.theme.OmbraTheme
import app.ombra.ui.theme.Spacing

/**
 * One hop of the route. All null means automatic (the core picks the fastest). [detail] is the
 * exit operator, the hosting provider (while a hosting rule applies) or a chosen server id.
 */
@Immutable
data class Hop(val countryCode: String? = null, val city: String? = null, val detail: String? = null) {
    val isAutomatic: Boolean get() = countryCode == null && city == null && detail == null

    companion object {
        val Automatic = Hop()
    }
}

/**
 * The path of the traffic: this device, entry relay, exit, internet. Entry and exit open the
 * location picker. The rail turns green while protected. [onRotateExit] changes the exit to another
 * server of the same city; null when there is no other server. [hosting] adds a row with the hosting
 * rules that opens their page; null adds nothing.
 */
@Composable
fun RouteCard(
    entry: Hop,
    exit: Hop,
    protected: Boolean,
    onEntryClick: () -> Unit,
    onExitClick: () -> Unit,
    onRotateExit: (() -> Unit)?,
    modifier: Modifier = Modifier,
    hosting: HostingMark? = null,
    onHostingClick: () -> Unit = {},
) {
    val rail by animateColorAsState(
        if (protected) OmbraTheme.status.success else MaterialTheme.colorScheme.outlineVariant,
        MaterialTheme.motionScheme.defaultEffectsSpec(),
    )
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = MaterialTheme.shapes.large,
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(vertical = Spacing.xs)) {
            EndStop(Icons.Device, stringResource(R.string.route_this_device), rail, top = false)
            HopStop(
                label = stringResource(R.string.route_entry),
                hint = stringResource(R.string.route_entry_hint),
                hop = entry,
                rail = rail,
                clickLabel = stringResource(R.string.route_choose_entry),
                onClick = onEntryClick,
            )
            HopStop(
                label = stringResource(R.string.route_exit),
                hint = stringResource(R.string.route_exit_hint),
                hop = exit,
                rail = rail,
                clickLabel = stringResource(R.string.route_choose_exit),
                onClick = onExitClick,
                onRotate = onRotateExit,
            )
            EndStop(Icons.Globe, stringResource(R.string.route_internet), rail, top = true)
            if (hosting != null) HostingStop(hosting, onHostingClick)
        }
    }
}

private val NodeSize = 40.dp
private val RailColumn = 72.dp

@Composable
private fun EndStop(icon: ImageVector, label: String, rail: Color, top: Boolean) {
    Row(
        modifier = Modifier.fillMaxWidth().heightIn(min = 40.dp).height(IntrinsicSize.Min),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(Modifier.width(RailColumn).fillMaxHeight(), contentAlignment = Alignment.Center) {
            Rail(rail, top = top, bottom = !top)
            // The card colour behind the icon stops the rail at its edge.
            Box(
                Modifier.size(28.dp).background(MaterialTheme.colorScheme.surfaceContainer, CircleShape),
                contentAlignment = Alignment.Center,
            ) {
                Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(20.dp))
            }
        }
        Text(label, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
private fun HopStop(
    label: String,
    hint: String,
    hop: Hop,
    rail: Color,
    clickLabel: String,
    onClick: () -> Unit,
    onRotate: (() -> Unit)? = null,
) {
    val title = hopTitle(hop)
    val subtitle = hopSubtitle(hop)
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 64.dp)
            .height(IntrinsicSize.Min)
            .clickable(onClickLabel = clickLabel, role = Role.Button, onClick = onClick),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(Modifier.width(RailColumn).fillMaxHeight(), contentAlignment = Alignment.Center) {
            Rail(rail, top = true, bottom = true)
            HopNode(hop)
        }
        Column(Modifier.weight(1f).padding(vertical = Spacing.s), verticalArrangement = Arrangement.spacedBy(1.dp)) {
            Text(
                "$label · $hint",
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(title, style = MaterialTheme.typography.titleMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
            if (subtitle != null) {
                Text(
                    subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        if (onRotate != null) RotateButton(onRotate)
        Icon(
            Icons.ChevronRight,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(horizontal = Spacing.l),
        )
    }
}

/** The hosting rules in one line, below the route. */
@Composable
private fun HostingStop(mark: HostingMark, onClick: () -> Unit) {
    HorizontalDivider(Modifier.padding(top = Spacing.xs), color = MaterialTheme.colorScheme.outlineVariant)
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .clickable(onClickLabel = stringResource(R.string.route_open_hosting), role = Role.Button, onClick = onClick),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(Modifier.width(RailColumn), contentAlignment = Alignment.Center) {
            Icon(Icons.Host, contentDescription = null, tint = MaterialTheme.colorScheme.primary, modifier = Modifier.size(20.dp))
        }
        Text(
            hostingMarkText(mark),
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
        )
        Icon(
            Icons.ChevronRight,
            contentDescription = null,
            tint = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(horizontal = Spacing.l),
        )
    }
}

/** One full turn of the icon for each tap, so the tap shows before the core answers. */
@Composable
private fun RotateButton(onClick: () -> Unit) {
    val haptics = LocalHapticFeedback.current
    var taps by remember { mutableIntStateOf(0) }
    val turn by animateFloatAsState(taps * 360f, MaterialTheme.motionScheme.defaultSpatialSpec(), label = "rotate")
    IconButton(
        onClick = {
            taps++
            haptics.performHapticFeedback(HapticFeedbackType.Confirm)
            onClick()
        },
    ) {
        Icon(
            Icons.Refresh,
            contentDescription = stringResource(R.string.route_rotate_exit),
            tint = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.rotate(turn),
        )
    }
}

@Composable
private fun HopNode(hop: Hop) {
    val flag = hop.countryCode?.let(::flagEmoji).orEmpty()
    Box(
        modifier = Modifier
            .size(NodeSize)
            .background(MaterialTheme.colorScheme.surfaceContainerHighest, CircleShape)
            .clearAndSetSemantics {},
        contentAlignment = Alignment.Center,
    ) {
        if (flag.isNotEmpty()) {
            Text(flag, fontSize = 20.sp)
        } else {
            Icon(
                if (hop.isAutomatic) Icons.Speed else Icons.Relay,
                contentDescription = null,
                tint = MaterialTheme.colorScheme.primary,
                modifier = Modifier.size(20.dp),
            )
        }
    }
}

/** The vertical line through a stop; it stops at the first and the last stop. */
@Composable
private fun Rail(color: Color, top: Boolean, bottom: Boolean) {
    Canvas(Modifier.fillMaxHeight().width(2.dp)) {
        val middle = size.height / 2
        val from = if (top) 0f else middle
        val to = if (bottom) size.height else middle
        drawRect(color, topLeft = Offset(0f, from), size = Size(size.width, to - from))
    }
}

@Composable
private fun hopTitle(hop: Hop): String = when {
    hop.isAutomatic -> stringResource(R.string.route_fastest)
    hop.city != null -> hop.city
    hop.countryCode != null -> countryName(hop.countryCode)
    else -> hop.detail.orEmpty()
}

@Composable
private fun hopSubtitle(hop: Hop): String? = when {
    hop.isAutomatic -> stringResource(R.string.route_fastest_hint)
    hop.city != null -> listOfNotNull(hop.countryCode?.let { countryName(it) }, hop.detail).joinToString(" · ")
    hop.countryCode != null -> stringResource(R.string.route_any_city)
    else -> null
}

@Composable
private fun hostingMarkText(mark: HostingMark): String = when {
    mark.excluded == 0 -> stringResource(R.string.route_hosting_different)
    mark.different -> pluralStringResource(R.plurals.route_hosting_different_excluded, mark.excluded, mark.excluded)
    else -> pluralStringResource(R.plurals.route_hosting_excluded, mark.excluded, mark.excluded)
}

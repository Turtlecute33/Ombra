package app.ombra.ui

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.provider.Settings
import android.widget.Toast
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import androidx.core.net.toUri
import app.ombra.R
import app.ombra.core.model.Status
import app.ombra.core.model.VpnStatus
import app.ombra.data.CoreSource
import app.ombra.data.TunnelControl
import app.ombra.ui.components.ConfirmDialog
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withTimeoutOrNull
import kotlin.time.Duration.Companion.seconds

/** Obscura web pages that Ombra opens in the browser. Kotlin never loads them itself. */
object ObscuraLinks {
    const val TERMS = "https://obscura.com/legal/"

    /** The upstream client, whose Rust core Ombra uses (GPL-3.0). */
    const val UPSTREAM_SOURCE = "https://github.com/Sovereign-Engineering/obscuravpn-client"

    /** Add time or manage payments. The number is in the fragment, which the browser does not send. */
    fun payment(accountNumber: String): String = "https://obscura.com/pay#account_id=$accountNumber"
}

object OmbraLinks {
    /** The source code of Ombra (GPL-3.0). */
    const val SOURCE = "https://github.com/Turtlecute33/Ombra"

    /** Settings › Support. The browser opens them; the app itself does not connect to these hosts. */
    const val DONATE =
        "https://btcpay.priorato.org/api/v1/invoices?storeId=31ntjiLSTmSSuTC6FrR81z6AAku46bLF2FKAL3MFHtV5&orderId=Donation&checkoutDesc=Donation&currency=USD"
    const val X = "https://x.com/turtlecute33"
    const val NOSTR = "https://primal.net/turtlecute"
}

/**
 * True while the tunnel cannot connect and holds all traffic, for example because the account has no time: no web page
 * loads then, so a payment link asks first (see [StopForLinkDialog]). A connect without an error is short, and the page
 * loads when the tunnel is up. A browser that split tunnelling keeps outside the tunnel gets the question too.
 */
fun linkBlocked(status: Status?): Boolean = (status?.vpnStatus as? VpnStatus.Connecting)?.connectError != null

/** Code of a request that stopped the tunnel for a page that then did not open (see [requestErrorText]). */
const val LINK_NOT_OPENED = "linkNotOpened"

/**
 * Stops a tunnel that blocks a link and waits until it is down, at most [STOP_WAIT]. Only after the user confirmed it:
 * apps then use the network without the VPN. A tunnel that came up meanwhile blocks nothing and stays.
 */
suspend fun CoreSource.stopForLink(tunnel: TunnelControl) {
    if (!linkBlocked(status.value)) return
    tunnel.disconnect()
    withTimeoutOrNull(STOP_WAIT) { status.first { it?.vpnStatus !is VpnStatus.Connecting } }
}

private val STOP_WAIT = 5.seconds

/** Asks before a link stops the tunnel. With [lockdown] ("Block connections without VPN"), Android blocks the page also after that. */
@Composable
fun StopForLinkDialog(lockdown: Boolean, onConfirm: () -> Unit, onDismiss: () -> Unit) = ConfirmDialog(
    title = stringResource(R.string.link_blocked_title),
    text = stringResource(if (lockdown) R.string.link_blocked_lockdown else R.string.link_blocked_text),
    confirmLabel = stringResource(R.string.link_blocked_action),
    onConfirm = onConfirm,
    onDismiss = onDismiss,
)

/** Opens [url] in the browser; says so when no app can open it. */
fun openLink(context: Context, url: String) = openExternal(context, Intent(Intent.ACTION_VIEW, url.toUri()))

/**
 * Opens the payment page, whose link holds the account number, only in the default browser (or the one
 * app that can open it). Without a default, Android would show a chooser where any app that claims web
 * links could get the number (T13).
 */
fun openPaymentLink(context: Context, accountNumber: String) {
    val intent = Intent(Intent.ACTION_VIEW, ObscuraLinks.payment(accountNumber).toUri())
        .addCategory(Intent.CATEGORY_BROWSABLE)
        .addFlags(Intent.FLAG_ACTIVITY_REQUIRE_DEFAULT)
    try {
        context.startActivity(intent)
    } catch (e: ActivityNotFoundException) {
        Toast.makeText(context, R.string.no_default_browser, Toast.LENGTH_LONG).show()
    }
}

/** Starts a system screen or another app; says so when the device has none for [intent]. */
fun openExternal(context: Context, intent: Intent) {
    try {
        context.startActivity(intent)
    } catch (e: ActivityNotFoundException) {
        Toast.makeText(context, R.string.no_app_for_link, Toast.LENGTH_SHORT).show()
    }
}

/** The system page of this app, where the user sets battery use to "Unrestricted". */
fun appDetailsIntent(context: Context): Intent =
    Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, "package:${context.packageName}".toUri())

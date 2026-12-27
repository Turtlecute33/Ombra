package app.ombra.vpn

import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.VpnService
import android.util.Log
import app.ombra.core.ffi.Callbacks
import app.ombra.core.ffi.ErrorCodeException
import app.ombra.core.ffi.RustFfi
import app.ombra.core.model.CoreCommands
import app.ombra.core.model.TunnelArgs
import app.ombra.core.model.VpnStatus
import app.ombra.ipc.SplitMode
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.merge
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import kotlin.time.Duration.Companion.seconds

/**
 * The VPN (foreground, type systemExempted, :vpn process). Started to connect by the UI, the tile,
 * a shortcut or the system (always-on); it stops itself once the tunnel is down and not wanted.
 * While it exists it builds the TUN for Rust, reports the physical network and wakes Rust after
 * sleep. Lifecycle methods and the state collectors run on the main thread.
 */
class OmbraVpnService : VpnService(), Callbacks.NetworkConfigHandler {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private lateinit var networkMonitor: NetworkMonitor
    private lateinit var wakeMonitor: WakeMonitor
    private lateinit var packageMonitor: PackageMonitor
    private lateinit var tun: TunConfigurator
    private var inForeground = false
    private var observing = false
    private var lastStartId = 0

    /** Held by the starts that wait for Rust: each start runs in its order, so a quick Disconnect never runs first. */
    private val startOrder = Mutex()

    override fun onCreate() {
        super.onCreate()
        // Only the Kotlin part: the Keystore and loadLibrary() run off the main thread after
        // enterForeground(), so that a cold boot does not pass the time limit of startForeground().
        CoreHost.initShell(applicationContext)
        VpnNotifications.createChannels(this)
        networkMonitor = NetworkMonitor(this)
        wakeMonitor = WakeMonitor(this, { QuickTileService.requestUpdate(this) }) {
            if (CoreHost.isReady) RustFfi.wake()
            // Always-on can change in Settings without a start of this service.
            CoreHost.refreshSystemState()
        }
        packageMonitor = PackageMonitor(this, { CoreHost.settingsStore.current }) {
            CoreHost.scope.launch { CoreHost.controller.refreshTun() }
        }
        tun = TunConfigurator(this, { CoreHost.settingsStore.current }, { networkMonitor.underlyingNetworks })
        Callbacks.setNetworkConfigHandler(this)
        CoreHost.attachVpnService(this)
        if (CoreHost.isReady) networkMonitor.start()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        lastStartId = startId
        val action = intent?.action
        // Also when already in the foreground: Android expects the call after each startForegroundService(), and with
        // battery use "Restricted" it ignores a call from the background without an exception.
        if (ServicePolicy.needsForeground(action)) inForeground = enterForeground()
        // Only a connect of the user asks whether there is an account (see ServicePolicy.start).
        val needsStatus = action == ACTION_CONNECT
        if (CoreHost.isReady && !startOrder.isLocked && !(needsStatus && CoreHost.status.value == null)) {
            networkMonitor.start()
            return handleStart(action, startId)
        }
        scope.launch {
            startOrder.withLock {
                if (CoreHost.ensureRustReadySuspend()) {
                    networkMonitor.start()
                    // Rust answers at once. When it does not, the start goes on as if there is an account.
                    if (needsStatus) withTimeoutOrNull(FIRST_STATUS_WAIT) { CoreHost.status.filterNotNull().first() }
                    handleStart(action, startId)
                } else {
                    // A Keystore failure at an earlier start may have passed (OMBRA-SEC-004): each start tries again.
                    Log.e(TAG, "Rust core unavailable: ${CoreHost.initError}")
                    if (ServicePolicy.wantsTunnel(ServicePolicy.start(action, inForeground, CoreHost.vpnWanted))) {
                        VpnNotifications.showCannotStart(this@OmbraVpnService)
                    }
                    stopSelf(startId)
                }
            }
        }
        return START_STICKY
    }

    private fun handleStart(action: String?, startId: Int): Int {
        // A system start can mean that always-on or lockdown changed.
        CoreHost.refreshSystemState()
        when (val start = ServicePolicy.start(action, inForeground, CoreHost.vpnWanted, CoreHost.isLoggedOut)) {
            is ServicePolicy.Start.Connect -> connect(if (start.useStoredArgs) null else CoreHost.settingsStore.current.tunnelArgs())
            ServicePolicy.Start.Disconnect -> disconnect()
            ServicePolicy.Start.NeedConsent -> {
                needConsent(startId)
                return START_NOT_STICKY
            }
            ServicePolicy.Start.NeedLogin -> {
                VpnNotifications.showLoginNeeded(this)
                stopSelf(startId)
                return START_NOT_STICKY
            }
            ServicePolicy.Start.Stop -> {
                stopSelf(startId)
                return START_NOT_STICKY
            }
            ServicePolicy.Start.Ignore -> Log.w(TAG, "start ignored: $action")
        }
        // An earlier stop is refused while this start is pending, so check again now.
        if (observing) stopIfIdle() else observe()
        return START_STICKY
    }

    /** Runs on a binder thread. Another VPN took over or the user revoked consent: the TUN is gone. */
    override fun onRevoke() {
        scope.launch {
            disconnect()
            leaveForeground()
            stopSelf()
        }
    }

    override fun onDestroy() {
        Callbacks.clearNetworkConfigHandler(this)
        CoreHost.detachVpnService(this)
        networkMonitor.stop()
        wakeMonitor.setEnabled(false)
        packageMonitor.setEnabled(false)
        scope.cancel()
        if (CoreHost.isReady) {
            CoreHost.vpnWanted = false
            // No VpnService can own the TUN after this point.
            if (CoreHost.status.value?.vpnStatus !is VpnStatus.Disconnected) launchCore { CoreBridge.call(CoreCommands.disconnect()) }
        }
        super.onDestroy()
    }

    override fun setNetworkConfig(json: String): Int = tun.apply(json)

    /**
     * systemExempted needs the VPN consent, so this fails without it. Never VpnService.prepare()
     * here: with consent on record it makes Ombra the active VPN and tears down another VPN app.
     */
    private fun enterForeground(): Boolean = try {
        // Every start that enters the foreground is about a wanted tunnel.
        val view = StatusView.of(
            CoreHost.status.value,
            wanted = true,
            hideDetails = CoreHost.settingsStore.current.hideNotificationDetails,
            alwaysOn = CoreHost.systemState.value.alwaysOn == true,
        )
        startForeground(VpnNotifications.STATUS_ID, VpnNotifications.status(this, view), ServiceInfo.FOREGROUND_SERVICE_TYPE_SYSTEM_EXEMPTED)
        VpnNotifications.clearAlert(this)
        true
    } catch (e: RuntimeException) {
        // SecurityException without consent, ForegroundServiceStartNotAllowedException from the background.
        Log.e(TAG, "cannot enter the foreground: ${e.javaClass.name}")
        ServicePolicy.staysInForeground(e, inForeground)
    }

    private fun leaveForeground() {
        // After this no update may post the notification again: it would stay without a service.
        inForeground = false
        stopForeground(STOP_FOREGROUND_REMOVE)
    }

    private fun observe() {
        observing = true
        scope.launch { merge(CoreHost.status, CoreHost.vpnWantedFlow).collect { stopIfIdle() } }
        scope.launch { CoreHost.statusView.collect(::showStatus) }
        scope.launch {
            CoreHost.vpnWantedFlow.collect { wakeMonitor.setEnabled(it) }
        }
        // Only a split list can need a TUN rebuild; a change of the list is seen at once.
        scope.launch {
            combine(CoreHost.vpnWantedFlow, CoreHost.settingsStore.settings) { wanted, settings ->
                wanted && settings.splitMode != SplitMode.Off && settings.splitApps.isNotEmpty()
            }.distinctUntilChanged().collect { packageMonitor.setEnabled(it) }
        }
    }

    /** Reads the current values, not the ones that triggered it: a connect sets "wanted" first. */
    private fun stopIfIdle() {
        if (!ServicePolicy.shouldStop(CoreHost.status.value, CoreHost.vpnWanted)) return
        // False while a newer start is pending; that start checks again.
        if (stopSelfResult(lastStartId)) leaveForeground()
    }

    private fun showStatus(view: StatusView) {
        if (inForeground) VpnNotifications.update(this, VpnNotifications.status(this, view))
    }

    /** [args] null keeps the stored tunnel args (always-on, restart). */
    private fun connect(args: TunnelArgs?) {
        CoreHost.vpnWanted = true
        launchCore {
            // After a cold start the settings reach Rust first: else Rust connects with its default
            // settings and connects again when they come. A Disconnect during this wait wins.
            CoreHost.controller.awaitInitialSettings()
            if (!CoreHost.vpnWanted) return@launchCore
            CoreHost.controller.connect(args)
        }
    }

    private fun disconnect() {
        CoreHost.vpnWanted = false
        launchCore { CoreBridge.call(CoreCommands.disconnect()) }
    }

    private fun needConsent(startId: Int) {
        CoreHost.vpnWanted = false
        VpnNotifications.showPermissionNeeded(this)
        stopSelf(startId)
    }

    /**
     * Core commands must finish even if the service goes away meanwhile. Undispatched, so each
     * command reaches Rust on this thread in start order (a quick disconnect and connect must not
     * swap); the wait for its result then moves off this thread.
     */
    private fun launchCore(block: suspend () -> Unit) {
        CoreHost.scope.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                withContext(NonCancellable) { block() }
            } catch (e: ErrorCodeException) {
                Log.w(TAG, "core command failed: ${e.errorCode}")
            }
        }
    }

    companion object {
        private const val TAG = "OmbraVpnService"
        private val FIRST_STATUS_WAIT = 2.seconds
        const val ACTION_CONNECT = "app.ombra.action.CONNECT"
        const val ACTION_DISCONNECT = "app.ombra.action.DISCONNECT"

        /** Start with startForegroundService, and only after VpnService.prepare() returned null. */
        fun connectIntent(context: Context): Intent = Intent(context, OmbraVpnService::class.java).setAction(ACTION_CONNECT)

        /** Start with startService. */
        fun disconnectIntent(context: Context): Intent = Intent(context, OmbraVpnService::class.java).setAction(ACTION_DISCONNECT)

        /**
         * No action, like a sticky restart: connects with the stored args when wanted, else stops.
         * Start with startForegroundService.
         */
        fun restoreIntent(context: Context): Intent = Intent(context, OmbraVpnService::class.java)
    }
}

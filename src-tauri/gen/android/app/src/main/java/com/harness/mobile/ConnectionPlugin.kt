package com.harness.mobile

import android.Manifest
import android.app.Activity
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import androidx.core.app.NotificationCompat
import android.net.ConnectivityManager
import android.net.Network
import android.os.Handler
import android.os.Looper
import android.widget.FrameLayout
import androidx.activity.addCallback
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.speech.RecognizerIntent
import android.view.WindowManager
import androidx.activity.result.ActivityResult
import androidx.annotation.Keep
import androidx.appcompat.app.AppCompatActivity
import app.tauri.annotation.ActivityCallback
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import com.google.zxing.BarcodeFormat
import com.journeyapps.barcodescanner.BarcodeView
import com.journeyapps.barcodescanner.DefaultDecoderFactory
import org.json.JSONObject
import java.io.IOException
import java.util.concurrent.Executors
import javax.net.ssl.SSLException

// Android blocks networking for cached activities. The active connection is
// owned by the plugin worker. This service lasts only while the UI is away.
class DesktopConnectionService : Service() {
    companion object {
        // Lifecycle and service callbacks are serialized on the main thread.
        var requested = false
        private var started: DesktopConnectionService? = null

        private var online = false
        internal val noticeTitle get() = if (online) "已连接到桌面端" else "请重新连接桌面端"

        fun update(connected: Boolean) {
            if (online == connected) return
            online = connected
            started?.let { service ->
                service.getSystemService(NotificationManager::class.java).notify(521, service.notice())
            }
        }

        fun release() {
            requested = false
            started?.stopSelf()
            started = null
        }
    }

    override fun onDestroy() {
        if (started === this) started = null
        super.onDestroy()
    }

    override fun onBind(intent: Intent?) = null

    private fun notice(): android.app.Notification {
        val channel = "desktop_connection"
        if (Build.VERSION.SDK_INT >= 26) {
            getSystemService(NotificationManager::class.java).createNotificationChannel(
                NotificationChannel(channel, "桌面连接", NotificationManager.IMPORTANCE_LOW).apply { setShowBadge(false) })
        }
        return NotificationCompat.Builder(this, channel)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(noticeTitle)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .setSilent(true).setOngoing(true).build()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startForeground(521, notice())
        // A quick return may have happened before the service even started.
        if (requested) started = this else stopSelf(startId)
        return START_NOT_STICKY
    }
}

private const val LOCAL = "android.permission.ACCESS_LOCAL_NETWORK"

@Keep
@TauriPlugin(permissions = [
    Permission(strings = [Manifest.permission.CAMERA], alias = "camera"),
    Permission(strings = [Manifest.permission.POST_NOTIFICATIONS], alias = "alerts"),
    Permission(strings = [LOCAL], alias = "local")
])
class ConnectionPlugin(initialScreen: Activity) : Plugin(initialScreen) {
    @Volatile private var screen = initialScreen
    private val alerts = TaskAlerts(initialScreen.applicationContext)
    private var recognizing = false

    @Command
    fun voiceInput(invoke: Invoke) {
        screen.runOnUiThread {
            if (recognizing || !foreground) {
                invoke.reject("语音输入暂不可用，请使用键盘输入")
                return@runOnUiThread
            }
            // The system speech activity owns the microphone and returns only the transcript.
            val intent = Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH)
                .putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL, RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
                .putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 1)
                .putExtra(RecognizerIntent.EXTRA_PROMPT, "请说出要输入的内容")
            recognizing = true
            try {
                startActivityForResult(invoke, intent, "voiceResult")
            } catch (_: Exception) {
                recognizing = false
                invoke.reject("系统语音输入不可用，请使用键盘输入")
            }
        }
    }

    @ActivityCallback
    fun voiceResult(invoke: Invoke, result: ActivityResult) {
        recognizing = false
        val text = when (result.resultCode) {
            Activity.RESULT_CANCELED -> ""
            Activity.RESULT_OK -> runCatching {
                result.data?.getStringArrayListExtra(RecognizerIntent.EXTRA_RESULTS)
                    ?.firstOrNull()?.trim()?.takeIf { it.isNotEmpty() }
            }.getOrNull()
            else -> null
        }
        if (text == null) invoke.reject("未识别到文字，请重试或使用键盘输入")
        else invoke.resolve(JSObject().apply { put("text", text) })
    }

    @Command
    fun openReturnFile(invoke: Invoke) {
        val args = invoke.getArgs()
        worker.execute {
            try {
                val key = args.getString("key")
                require(key.matches(Regex("[0-9a-f]{64}")))
                val dir = java.io.File(screen.cacheDir, "returns/$key").apply { mkdirs() }
                val name = args.getString("name").replace(Regex("[^一-龥a-zA-Z0-9._ -]"), "_").takeLast(76)
                val file = java.io.File(dir, "Harness-$name")
                val offset = args.getLong("offset")
                val total = args.getLong("total")
                val bytes = android.util.Base64.decode(args.getString("chunk"), android.util.Base64.NO_WRAP)
                require(offset >= 0 && offset <= total - bytes.size && (offset == 0L || file.length() == offset))
                java.io.FileOutputStream(file, offset != 0L).use { it.write(bytes) }
                if (file.length() < total) {
                    invoke.resolve(JSObject())
                    return@execute
                }
                val uri = androidx.core.content.FileProvider.getUriForFile(screen, screen.packageName + ".updates", file)
                val mime = when (val ext = file.extension.lowercase()) {
                    "md", "log", "json", "csv", "txt" -> "text/plain"
                    else -> android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext) ?: "*/*"
                }
                screen.runOnUiThread {
                    try {
                        val intent = android.content.Intent(android.content.Intent.ACTION_VIEW)
                            .setDataAndType(uri, mime).addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION)
                        screen.startActivity(intent)
                        invoke.resolve(JSObject())
                    } catch (_: Exception) { invoke.reject("没有可用的阅读应用") }
                }
            } catch (_: Exception) { invoke.reject("文件写入失败") }
        }
    }

    @Command
    fun openDeviceLogin(invoke: Invoke) {
        screen.runOnUiThread {
            try {
                screen.startActivity(android.content.Intent(android.content.Intent.ACTION_VIEW,
                    android.net.Uri.parse("https://auth.openai.com/codex/device")))
                invoke.resolve(JSObject())
            } catch (_: Exception) { invoke.reject("无法打开系统浏览器") }
        }
    }

    @Command
    fun checkUpdate(invoke: Invoke) {
        screen.runOnUiThread {
            (screen as MainActivity).updates.checkForUpdate(manual = true) { status ->
                invoke.resolve(JSObject().apply { put("message", status) })
            }
        }
    }

    @Command
    fun notifications(invoke: Invoke) {
        screen.runOnUiThread {
            val args = invoke.getArgs()
            when (args.getString("action")) {
                "enable" -> {
                    alerts.channel()
                    if (Build.VERSION.SDK_INT >= 33 && !alerts.granted()) {
                        requestPermissionForAlias("alerts", invoke, "alertsReady")
                        return@runOnUiThread
                    }
                    alerts.enable(alerts.allowed())
                }
                "disable" -> alerts.enable(false)
                "read" -> alerts.read(AlertTarget.fromJson(args))
            }
            invoke.resolve(alerts.status(args.getString("action") == "take"))
        }
    }

    @PermissionCallback
    fun alertsReady(invoke: Invoke) {
        alerts.enable(alerts.allowed())
        invoke.resolve(alerts.status())
    }

    private val connectionPrefs = screen.getSharedPreferences("connection", 0)
    private val vault = Vault(screen)
    private val candidate = Vault(screen, candidate = true)
    @Volatile private var remote: RemotePair? = null
    private val remoteLimit = RemoteLimit()
    @Volatile private var progress = "pending"
    @Volatile private var worker = Executors.newSingleThreadExecutor()
    private var cancelScan: (() -> Unit)? = null
    private var scanned: JSONObject? = null
    private var busy = false
    private val handler = Handler(Looper.getMainLooper())
    private val connectivity = screen.getSystemService(ConnectivityManager::class.java)
    private var watching = false
    private var network: Network? = null
    private var hello: String? = null
    private var protocol = 1
    private var heartbeatPending = false
    private val serviceIntent = Intent(initialScreen, DesktopConnectionService::class.java)
    private var keepingConnection = false
    private val handoff = RelayHandoff()
    private fun discardLan() {
        val old = lan
        lan = null
        old?.close()
    }
    private fun stopKeepingConnection() {
        HeartbeatAlerts.active = false
        if (keepingConnection) DesktopConnectionService.release()
        keepingConnection = false
    }
    private var revoked = false
    @Volatile private var pairing = false
    @Volatile private var lan: DesktopLink? = null
    private var lanSince = 0L

    // Keep all JNI calls on the same worker, including during Activity STOPPED.
    // A heartbeat only reads authenticated metadata for an existing grant.
    private val heartbeat = Runnable {
        if (!foreground && !worker.isShutdown && !heartbeatPending && !busy && hello != null &&
            !connectionPrefs.getBoolean("disconnected", false) && vault.exists() && !candidate.exists()) {
            heartbeatPending = true
            connect(null, null, false)
        }
    }

    private fun scheduleHeartbeat(delay: Long) {
        handler.removeCallbacks(heartbeat)
        if (!foreground && !worker.isShutdown) handler.postDelayed(heartbeat, delay)
    }

    private val networks = object : ConnectivityManager.NetworkCallback() {
        private fun retireRoute() {
            if (pairing) return
            remote?.networkChanged()
            current?.cancel()
            worker.execute { discardLan() }
        }

        override fun onLost(lost: Network) {
            handler.post {
                if (!watching || network != lost) return@post
                network = null
                DesktopConnectionService.update(false)
                retireRoute()
            }
        }

        override fun onAvailable(next: Network) {
            handler.post {
                if (!watching || network == next) return@post
                if (network != null) retireRoute()
                network = next
                if (foreground) (screen as? MainActivity)?.networkChanged()
                else scheduleHeartbeat(0)
            }
        }
    }
    @Volatile private var foreground = true
    @Volatile private var current: DesktopLink? = null
    @Volatile private var access: String? = null
    @Volatile private var code: String? = null
    @Volatile private var generation = 0

    private fun result(state: String) = JSObject().apply {
        put("state", state)
        put("paired", vault.exists() || candidate.exists())
    }

    private fun finish(invoke: Invoke?, response: JSObject) {
        screen.runOnUiThread {
            runCatching {
                if (response.optString("state") in listOf("unpaired", "revoked", "forbidden", "paired"))
                    alerts.reset()
                response.optJSONObject("meta")?.let { meta ->
                    HeartbeatAlerts.deliver(foreground, alerts::shouldSync) { alerts.sync(meta) }
                }
            }
            val state = response.optString("state")
            DesktopConnectionService.update(state in listOf("online", "tasks", "paired"))
            if (invoke == null) {
                heartbeatPending = false
                if (state == "revoked") revoked = true
            } else {
                busy = false
                pairing = false
                if (state == "paired" || state == "online") revoked = false
            }
            if (state !in listOf("revoked", "unpaired", "disconnected", "forbidden", "incompatible", "route_missing")) {
                scheduleHeartbeat(heartbeatDelay(state, response.optInt("retry_after"), lan != null))
            } else {
                handler.removeCallbacks(heartbeat)
                stopKeepingConnection()
            }
            code = null
            progress = "pending"
            invoke?.resolve(response)
        }
    }

    @Command
    fun control(invoke: Invoke) {
        screen.runOnUiThread {
            val action = invoke.getArgs().getString("action")
            if (action == "status") {
                invoke.resolve(result(progress).apply { if (foreground) put("code", code) })
            } else if (busy || !foreground) {
                invoke.resolve(result("busy"))
            } else {
                busy = true
                if (action == "disconnect") {
                    connectionPrefs.edit().putBoolean("disconnected", true).apply()
                    alerts.cancelJob()
                    generation++
                    access = null
                    current?.cancel()
                    remote?.closeGracefully("disconnected")
                    worker.execute {
                        discardLan()
                        remote?.close()
                        remote = null
                        finish(invoke, result("disconnected"))
                    }
                    return@runOnUiThread
                }
                if (action == "retry" || action == "scan") {
                    connectionPrefs.edit().remove("disconnected").apply()
                } else if (connectionPrefs.getBoolean("disconnected", false)) {
                    finish(invoke, result("disconnected"))
                    return@runOnUiThread
                }
                if (candidate.exists() && action == "scan") {
                    cancelScan = (screen as MainActivity).showChoice(
                        "还有待核实的授权。请先在桌面核实。放弃后将删除待核实的候选记录，保留原手机记录。",
                        "放弃并重新扫码", { cancelScan = null; finish(invoke, result("verify_later")) }
                    ) {
                        cancelScan = null
                        if (!foreground) finish(invoke, result("interrupted"))
                        else try {
                            candidate.clear()
                            check(!candidate.exists())
                            scan(invoke)
                        } catch (_: Exception) { finish(invoke, result("storage")) }
                    }
                } else if (action == "scan") {
                    scan(invoke)
                } else if (candidate.exists() && action == "unlink") {
                    finish(invoke, result("verify_later"))
                } else if (!vault.exists() && !candidate.exists()) {
                    finish(invoke, result(if (revoked) "revoked" else "unpaired"))
                } else connect(invoke, null, action == "retry")
            }
        }
    }

    private fun scan(invoke: Invoke) {
        if (screen.checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
            cameraReady(invoke)
        } else requestPermissionForAlias("camera", invoke, "cameraReady")
    }

    @PermissionCallback
    fun cameraReady(invoke: Invoke) {
        if (!foreground || screen.checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            finish(invoke, result("camera"))
            return
        }
        val view = BarcodeView(screen)
        view.decoderFactory = DefaultDecoderFactory(listOf(BarcodeFormat.QR_CODE))
        val activity = screen as MainActivity
        val root = activity.findViewById<FrameLayout>(android.R.id.content)
        val secure = WindowManager.LayoutParams.FLAG_SECURE
        val wasSecure = activity.window.attributes.flags and secure != 0
        activity.window.addFlags(secure)
        view.isClickable = true
        root.addView(view, FrameLayout.LayoutParams(-1, -1))
        fun closeCamera() {
            view.pause()
            root.removeView(view)
            if (!wasSecure) activity.window.clearFlags(secure)
            cancelScan = null
        }
        val back = activity.onBackPressedDispatcher.addCallback(activity) {
            remove()
            closeCamera()
            finish(invoke, result("cancelled"))
        }
        cancelScan = { back.handleOnBackPressed() }
        view.decodeSingle { barcode ->
            if (view.parent == null) return@decodeSingle
            back.remove()
            closeCamera()
            try {
                val text = barcode.text
                require(text.length <= 1024)
                val ticket = JSONObject(text)
                require(ticket.getString("token").matches(Regex("[a-f0-9]{32}")))
                val ttl = ticket.getLong("expires") - System.currentTimeMillis() / 1000
                if (ticket.getInt("v") == 2) {
                    require(text.toByteArray().size <= 1024)
                    if (ttl !in 1L..120L) { finish(invoke, result("expired")); return@decodeSingle }
                    val url = ticket.getString("relay_url")
                    val host = requireNotNull(java.net.URI(url).host)
                    RelayLink(url, host)
                    val instance = ticket.getString("instance_id")
                    require(instance.matches(Regex("[a-f0-9]{32}")))
                    cancelScan = activity.showChoice(
                        "确认远程配对\n中继 $host\n桌面 ${instance.take(8)}", "继续",
                        { cancelScan = null; finish(invoke, result("cancelled")) }
                    ) {
                        cancelScan = null
                        if (foreground) connect(invoke, ticket, true, text)
                        else finish(invoke, result("interrupted"))
                    }
                } else if (candidate.exists()) finish(invoke, result("verify_later"))
                else if (ttl !in 1L..150L) finish(invoke, result("expired"))
                else connect(invoke, ticket, true)
            } catch (_: Exception) {
                finish(invoke, result("invalid"))
            }
        }
        view.resume()
    }

    @PermissionCallback
    fun localReady(invoke: Invoke) {
        val ticket = scanned
        scanned = null
        if (!foreground || screen.checkSelfPermission(LOCAL) != PackageManager.PERMISSION_GRANTED ||
            (ticket == null && invoke.getArgs().getString("action") == "scan")) {
            finish(invoke, result("local"))
        } else connect(invoke, ticket, false)
    }

    private fun connect(invoke: Invoke?, ticket: JSONObject?, prompt: Boolean, raw: String? = null) {
        val start = generation
        val args = invoke?.getArgs()
        if (args != null) {
            protocol = args.getInt("protocol")
            hello = args.getJSONObject("hello").toString()
        }
        val action = args?.getString("action") ?: "refresh"
        val setup = ticket != null || candidate.exists() || action == "unlink"
        if (invoke != null) pairing = setup
        val active = { start == generation && (!setup || foreground) }
        worker.execute {
            try {
                if (!active() || (invoke == null && (setup || candidate.exists() || connectionPrefs.getBoolean("disconnected", false))))
                    throw LinkError("interrupted")
                val recovering = ticket == null && candidate.exists()
                if (setup) { discardLan(); access = null }
                val stored = ticket ?: try { if (recovering) candidate.read() else vault.read() }
                    catch (_: Exception) { throw LinkError("storage") }
                val cached = remote
                if (cached != null && (ticket != null || recovering || stored.getInt("v") != 2 || !cached.available)) {
                    cached.close()
                    remote = null
                }
                if (stored.getInt("v") == 2) {
                    access = null
                    remoteLimit.check()
                    discardLan()
                    val query = if (action == "tasks") {
                        if (recovering) throw LinkError("verify_later")
                        val args = requireNotNull(invoke).getArgs().getJSONObject("query")
                        checkRemoteBody(args.optString("operation"), args.optString("payload"))
                        args
                    } else null
                    val retryableRead = retryableRead(action, query?.optString("operation"))
                    fun executeRemote(): ByteArray? {
                        val session = remote ?: RemotePair()
                        val meta = if (remote == null) {
                            val url = stored.getString("relay_url")
                            val relay = RelayLink(url, requireNotNull(java.net.URI(url).host))
                            val route = (if (ticket == null) stored.getJSONObject("grant") else stored).getString("route_ticket")
                            val op = when { raw != null -> 0; recovering -> 1; action == "unlink" -> 3; else -> 2 }
                            remote = session
                            progress = "relay_connect"
                            val (client, request) = relay.connection(route, session.receiveBy)
                            var promotedRoute: String? = null
                            val upgrade = if (op == 2 || op == 3) handoff.upgrade(request, route) else request
                            try {
                                session.run(client, upgrade, op, (raw ?: stored.toString()).toByteArray(), active,
                                    { state, value -> if (active()) { code = value; progress = state } },
                                    { candidate.save(JSONObject(String(it, Charsets.UTF_8))) },
                                    {
                                        val saved = candidate.read()
                                        vault.save(saved)
                                        candidate.clear()
                                        promotedRoute = saved.getJSONObject("grant").getString("route_ticket")
                                    }, keep = true)
                            } finally {
                                // During pairing the channel is promoted to the new device ticket.
                                session.channel?.let { channel ->
                                    val grant = if (raw == null) route else promotedRoute
                                    if (grant != null) handoff.remember(request, grant, channel)
                                }
                            }
                        } else if (query == null) {
                            session.call(if (action == "unlink") 9 else 8, byteArrayOf(), current = active)
                        } else null
                        return if (query == null) meta else
                            session.call(7, query.toString().toByteArray(), query.optString("operation"), active)
                    }
                    val reused = remote != null
                    val data = try {
                        try {
                            executeRemote()
                        } catch (e: LinkError) {
                            if (reused && retryableRead && active() &&
                                e.state in listOf("interrupted", "relay_error")) {
                                remote?.close(force = true)
                                remote = null
                                executeRemote()
                            } else throw e
                        }
                    } catch (e: LinkError) {
                        remoteLimit.record(e)
                        if (active() && e.state == "revoked" && !candidate.exists()) vault.clear()
                        if (candidate.exists() && e.state in listOf("interrupted", "relay_error", "route_missing"))
                            throw LinkError("verify_later")
                        throw e
                    }
                    if (!active()) throw LinkError("interrupted")
                    if (data == null) {
                        vault.clear()
                        finish(invoke, result("unpaired"))
                    } else if (query != null) {
                        finish(invoke, result("tasks").apply { put("page", JSONObject(String(data, Charsets.UTF_8))) })
                    } else finish(invoke, result("online").apply { put("meta", JSONObject(String(data, Charsets.UTF_8))) })
                    return@execute
                }
                // Rotate before the desktop's 135s connection deadline, retaining
                // the bearer. A new pairing always constructs a new pinned client.
                val now = android.os.SystemClock.elapsedRealtime()
                if (now - lanSince >= 100_000L) discardLan()
                val reused = lan != null
                fun localLink(): DesktopLink {
                    val link = lan ?: DesktopLink(stored, protocol, requireNotNull(hello)).also {
                        if (!setup) { lan = it; lanSince = android.os.SystemClock.elapsedRealtime() }
                    }
                    current = link
                    return link
                }
                val link = localLink()
                if (!active()) throw LinkError("offline")
                if (link.local && Build.VERSION.SDK_INT >= 37 &&
                    screen.checkSelfPermission(LOCAL) != PackageManager.PERMISSION_GRANTED) {
                    if (!prompt) throw LinkError("local")
                    screen.runOnUiThread {
                        if (!foreground || start != generation) finish(invoke, result("offline"))
                        else {
                            scanned = ticket
                            requestPermissionForAlias("local", requireNotNull(invoke), "localReady")
                        }
                    }
                    return@execute
                }
                if (ticket != null) {
                    val token = ticket.getString("token")
                    val nonce = nonce()
                    code = checkCode(token, nonce)
                    val reply = try { link.pair(token, nonce) } catch (e: LinkError) {
                        if (e.state == "unauthorized" || e.state == "forbidden") throw LinkError("denied")
                        throw e
                    }
                    code = null
                    val credential = reply.getString("credential")
                    val device = reply.getString("device_id")
                    require(credential.matches(Regex("[a-f0-9]{64}")) && device.matches(Regex("[a-f0-9]{32}")))
                    val record = JSONObject()
                    for (key in listOf("ip", "host", "port", "fingerprint", "instance_id", "v")) {
                        record.put(key, ticket.get(key))
                    }
                    record.put("credential", credential).put("device_id", device)
                    try { vault.save(record) } catch (_: Exception) { throw LinkError("storage") }
                    access = null
                    finish(invoke, result("paired"))
                } else {
                    val query = if (action == "tasks") requireNotNull(invoke).getArgs().getJSONObject("query") else null
                    val response = lanRequest(reused, retryableRead(action, query?.optString("operation")),
                        active, ::discardLan) {
                        authenticated(if (setup) link else localLink(), stored, action == "unlink", active, query)
                    }
                    finish(invoke, response)
                }
            } catch (e: LinkError) {
                finish(invoke, result(e.state).apply { put("retry_after", e.retryAfter) })
            } catch (_: SSLException) {
                finish(invoke, result("certificate"))
            } catch (_: IOException) {
                finish(invoke, result(if (ticket == null) "offline" else "interrupted"))
            } catch (_: Exception) {
                finish(invoke, result("invalid"))
            } finally {
                if (setup) current?.close()
                current = null
                if (remote?.available != true) {
                    remote?.close()
                    remote = null
                }
            }
        }
    }

    private fun authenticated(link: DesktopLink, record: JSONObject, unlink: Boolean, active: () -> Boolean, query: JSONObject?): JSObject {
        val meta = authenticatedRequest(
            cached = access,
            current = active,
            cache = { access = it },
            exchange = { link.exchange(record) },
            meta = { token -> if (query == null) link.meta(token) else link.tasks(token, query) },
            unlink = if (unlink) link::unlink else null,
            clearPairing = vault::clear
        ) ?: return result("unpaired")
        if (query != null) return result("tasks").apply { put("page", meta) }
        return result("online").apply { put("meta", meta) }
    }

    override fun onPause(activity: AppCompatActivity) {
        // Start while the paired activity is still visible. A denied start
        // leaves the ordinary resume path intact.
        if (!keepingConnection && !pairing && hello != null
            && !connectionPrefs.getBoolean("disconnected", false) && vault.exists() && !candidate.exists()) {
            DesktopConnectionService.requested = true
            keepingConnection = runCatching {
                if (Build.VERSION.SDK_INT >= 26) activity.startForegroundService(serviceIntent)
                else activity.startService(serviceIntent)
            }.getOrNull() != null
            if (!keepingConnection) DesktopConnectionService.requested = false
        }
    }

    override fun onStop(activity: AppCompatActivity) {
        foreground = false
        HeartbeatAlerts.active = !pairing && hello != null && !worker.isShutdown
        if (!connectionPrefs.getBoolean("disconnected", false) && vault.exists() && !candidate.exists()) alerts.schedule()
        code = null
        scanned = null
        cancelScan?.invoke()
        if (pairing) {
            generation++
            remote?.closeGracefully()
            current?.cancel()
        }
        scheduleHeartbeat(0)
    }

    override fun onResume(activity: AppCompatActivity) {
        // Tauri keeps the plugin across Activity recreation, including during boot.
        screen = activity
        stopKeepingConnection()
        if (worker.isShutdown) worker = Executors.newSingleThreadExecutor()
        foreground = true
        handler.removeCallbacks(heartbeat)
        if (!watching) {
            network = connectivity.activeNetwork
            connectivity.registerDefaultNetworkCallback(networks)
            watching = true
        }
        alerts.cancelJob()
    }

    override fun onDestroy(activity: AppCompatActivity) {
        if (activity.isChangingConfigurations) return
        stopKeepingConnection()
        handler.removeCallbacks(heartbeat)
        if (watching) connectivity.unregisterNetworkCallback(networks)
        watching = false
        generation++
        remote?.cancel()
        current?.cancel()
        access = null
        if (!worker.isShutdown) {
            worker.execute {
                discardLan()
                remote?.close(force = true)
                remote = null
            }
            worker.shutdown()
        }
    }
}

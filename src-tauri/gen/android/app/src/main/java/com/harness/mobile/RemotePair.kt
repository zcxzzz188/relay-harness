package com.harness.mobile

import androidx.annotation.Keep
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString
import okio.ByteString.Companion.toByteString
import java.nio.ByteBuffer
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

// The desktop may spend 10 seconds refreshing model capabilities before
// returning the catalog. Leave time for the relay round trip as well.
internal fun remoteReplySeconds(operation: Int, task: String?): Long = when {
    operation == 7 && task == "catalog" -> 20L
    operation == 7 && task == "workspace" -> 15L
    else -> 12L
}

// The previous channel is scoped to one signed route and WSS endpoint.
internal class RelayHandoff {
    private var endpoint: okhttp3.HttpUrl? = null
    private var ticket: String? = null
    private var previous: String? = null

    fun remember(request: Request, route: String, channel: String) {
        endpoint = request.url
        ticket = route
        previous = channel
    }

    fun upgrade(request: Request, route: String): Request {
        if (request.url != endpoint || route != ticket) return request
        return request.newBuilder().header("Relay-Previous-Channel", requireNotNull(previous)).build()
    }
}

// Callbacks enqueue ciphertext only. The plugin's single worker owns the JNI
// session and both storage barriers, even when a socket callback races onStop.
@Keep
internal class RemotePair @JvmOverloads constructor(
    private val stepOverride: ((Int, ByteArray) -> ByteArray)? = null,
    private val openOverride: ((OkHttpClient, Request, WebSocketListener) -> WebSocket)? = null,
    private val gracefulWaitMs: Long = 1500L,
) : WebSocketListener() {
    val receiveBy = System.nanoTime() + TimeUnit.SECONDS.toNanos(15)
    private external fun step(operation: Int, bytes: ByteArray): ByteArray
    private fun runStep(operation: Int, bytes: ByteArray): ByteArray =
        stepOverride?.invoke(operation, bytes) ?: step(operation, bytes)
    private val frames = ArrayBlockingQueue<ByteArray>(48)
    @Volatile private var socket: WebSocket? = null
    @Volatile private var stopped: String? = null
    @Volatile private var closing = false
    @Volatile private var graceful = false
    private val closeSent = AtomicBoolean(false)
    private val closedLatch = CountDownLatch(1)
    private val released = AtomicBoolean(false)
    @Volatile private var stage = "relay_connect"

    @Volatile private var switchingNetwork = false
    var channel: String? = null
        private set

    fun networkChanged() {
        switchingNetwork = true
        closeGracefully()
    }

    private var client: OkHttpClient? = null
    val available get() = stopped == null && !closing && socket != null

    // Called on the plugin worker that owns the thread-local Rust session.
    fun close(force: Boolean = false) {
        val shouldForce = force && !graceful
        if (shouldForce) {
            cancel()
        } else {
            closeGracefully()
            if (!switchingNetwork && !released.get() && socket != null && gracefulWaitMs > 0) {
                try {
                    closedLatch.await(gracefulWaitMs, TimeUnit.MILLISECONDS)
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                }
            }
        }
        if (released.compareAndSet(false, true)) {
            client?.dispatcher?.executorService?.shutdown()
            client = null
            runStep(6, byteArrayOf())
        }
    }

    fun closeGracefully(state: String = "interrupted") {
        graceful = true
        if (stopped == null) stopped = state
        closing = true
        val ws = socket
        if (ws != null && closeSent.compareAndSet(false, true)) {
            if (!ws.close(1000, "closed")) {
                closedLatch.countDown()
                ws.cancel()
            }
        } else if (ws == null) {
            closedLatch.countDown()
        }
        frames.clear()
        frames.offer(byteArrayOf())
    }

    fun cancel(state: String = "interrupted") {
        stopped = state
        closing = true
        closedLatch.countDown()
        socket?.cancel()
        frames.clear()
        frames.offer(byteArrayOf())
    }

    override fun onOpen(webSocket: WebSocket, response: Response) {
        if (response.header("Sec-WebSocket-Extensions") != null) cancel("relay_error")
        else stage = "desktop_contact"
    }
    override fun onMessage(webSocket: WebSocket, bytes: ByteString) {
        if (bytes.size !in 22..16406 || !frames.offer(bytes.toByteArray())) cancel("relay_error")
    }
    override fun onMessage(webSocket: WebSocket, text: String) = cancel("relay_error")
    override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
        // Preserve ordered data already received, including the unlink receipt.
        closing = true
        if (!frames.offer(byteArrayOf())) cancel()
    }
    override fun onClosed(webSocket: WebSocket, code: Int, reason: String) {
        closing = true
        closedLatch.countDown()
        frames.offer(byteArrayOf())
    }
    override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
        closedLatch.countDown()
        if (stopped == null) cancel(when (response?.code) {
            401, 403 -> "route_missing"
            503 -> "desktop_offline"
            429 -> "limited"
            else -> "relay_error"
        })
    }

    fun run(client: OkHttpClient, request: Request, operation: Int, record: ByteArray,
            current: () -> Boolean, status: (String, String?) -> Unit,
            persist: (ByteArray) -> Unit, promote: () -> Unit, keep: Boolean = false): ByteArray? {
        this.client = client
        var retained = false
        var failed = false
        try {
            val data = exchange(operation, record, current, status, persist, promote) {
                openOverride?.invoke(client, request, this) ?: RelayLink.open(client, request, this)
            }
            retained = keep && data != null
            return data
        } catch (e: Throwable) {
            failed = true
            throw e
        } finally {
            if (!retained) {
                val backgroundClose = graceful || !current()
                close(force = failed && !backgroundClose)
            }
        }
    }

    fun call(operation: Int, query: ByteArray, task: String? = null, current: () -> Boolean): ByteArray? {
        require(operation in 7..9 && available)
        try {
            return exchange(operation, query, current, { _, _ -> }, { error("unexpected save") },
                { error("unexpected grant") }, task) { error("closed") }
        } catch (e: Exception) {
            if (e !is LinkError || e.state !in listOf("missing", "oversize", "forbidden")) {
                val backgroundClose = graceful || !current()
                close(force = !backgroundClose)
            }
            throw e
        } finally {
            if (operation == 9) close(force = false)
        }
    }

    private fun exchange(operation: Int, record: ByteArray, current: () -> Boolean,
                         status: (String, String?) -> Unit, persist: (ByteArray) -> Unit,
                         promote: () -> Unit, task: String? = null, open: () -> WebSocket): ByteArray? {
        fun live() {
            if (!current()) throw LinkError("interrupted")
            stopped?.let { throw LinkError(it) }
        }
        var deadline = if (operation < 7) receiveBy else
            System.nanoTime() + TimeUnit.SECONDS.toNanos(remoteReplySeconds(operation, task))
        var waiting = operation == 1
        var displayed = ""
        try {
            live()
            status(stage, null)
            var reply = runStep(operation, record)
            while (true) {
                live()
                val packet = ByteBuffer.wrap(reply)
                val event = packet.get().toInt() and 255
                val wire = ByteArray(packet.int).also { packet.get(it) }
                val payload = ByteArray(packet.remaining()).also { packet.get(it) }
                if (event == 255) throw LinkError(String(payload, Charsets.UTF_8))
                if (socket == null) {
                    if (deadline - System.nanoTime() <= 0) throw LinkError("relay_connect_timeout")
                    val opened = open()
                    socket = opened
                    if (closing) {
                        if (graceful) {
                            if (closeSent.compareAndSet(false, true) && !opened.close(1000, "closed")) {
                                opened.cancel()
                            }
                        } else {
                            opened.cancel()
                        }
                        live()
                    }
                }
                var at = 0
                while (at < wire.size) {
                    live()
                    val size = 22 + ByteBuffer.wrap(wire, at + 18, 4).int
                    require(size in 22..16406 && size <= wire.size - at)
                    if (socket?.send(wire.toByteString(at, size)) != true) throw LinkError("interrupted")
                    at += size
                }
                when (event) {
                    1 -> stage = "desktop_verify"
                    2 -> {
                        val (code, seconds) = String(payload, Charsets.UTF_8).split(':')
                        deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(seconds.toLong())
                        stage = "remote_check"
                        displayed = stage
                        status(stage, code)
                    }
                    3, 4 -> {
                        status("activation", null)
                        live()
                        try {
                            if (event == 3) persist(payload) else promote()
                        } catch (_: Exception) { throw LinkError("storage") }
                        waiting = true
                        live()
                        deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(8)
                        stage = "activation"
                        reply = runStep(5, byteArrayOf())
                        continue
                    }
                    5, 7 -> return payload
                    8 -> throw remoteError(String(payload, Charsets.UTF_8))
                    6 -> return null
                }
                while (true) {
                    live()
                    val visible = stage
                    if (visible != displayed) { displayed = visible; status(visible, null) }
                    val left = deadline - System.nanoTime()
                    // Hide the expired code. A timely approval can still have
                    // a GRANT in flight during the registration retry window.
                    if (left <= 0 && stage == "remote_check") {
                        stage = "approval_pending"
                        deadline += TimeUnit.SECONDS.toNanos(8)
                        continue
                    }
                    if (left <= 0) throw LinkError(when {
                        operation >= 7 -> "interrupted"
                        waiting -> "verify_later"
                        stage == "approval_pending" -> "expired"
                        else -> stage + "_timeout"
                    })
                    val data = frames.poll(minOf(left, 100_000_000L), TimeUnit.NANOSECONDS) ?: continue
                    live()
                    if (data.isEmpty()) throw LinkError(if (waiting) "verify_later" else "interrupted")
                    reply = runStep(4, data)
                    // Keep the authenticated WSS READY channel in memory only.
                    if (channel == null && data.size == 24 && data[0].toInt() == 2 && data[1].toInt() == 3 &&
                        ByteBuffer.wrap(data, 18, 4).int == 2 && data[22] == 123.toByte() && data[23] == 125.toByte()) {
                        channel = data.toByteString(2, 16).hex()
                    }
                    break
                }
            }
        } finally {
            status("pending", null)
        }
    }
}

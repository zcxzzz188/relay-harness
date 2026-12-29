package com.harness.mobile

import okhttp3.Dns
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString
import okio.ByteString.Companion.toByteString
import java.net.InetAddress
import java.net.Proxy
import java.net.ProxySelector
import java.net.URI
import java.net.UnknownHostException
import java.nio.ByteBuffer
import java.security.SecureRandom
import java.util.concurrent.CountDownLatch
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import java.util.concurrent.atomic.AtomicReference
import javax.net.ssl.SSLException

// Shared validated WSS endpoint for probes and the private TLS bridge.
internal class RelayLink(url: String, private val trustedHost: String) {
    init {
        require(trustedHost.length <= 253 && trustedHost.matches(
            Regex("""(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{1,63}""")))
        require(trustedHost.substringAfterLast('.') !in setOf(
            "localhost", "local", "lan", "internal", "home", "arpa", "test", "invalid", "example", "onion"))
        require(url == "wss://$trustedHost/relay/v2" || url == "wss://$trustedHost:443/relay/v2")
    }

    enum class Stage { DNS, PROXY, PROXY_AUTH, TLS, UPGRADE, LIMITED, DESKTOP_OFFLINE, PROTOCOL, TIMEOUT, ECHO }
    data class Result(val stage: Stage, val elapsedMs: Long, val rttMs: Long? = null, val status: Int? = null)

    fun probe(routeTicket: String): Result {
        val started = System.nanoTime()
        return try {
            val (client, request) = connection(routeTicket)
            Probe(client.proxy != Proxy.NO_PROXY, started).run(client, request)
        } catch (_: LinkError) { Result(Stage.PROXY, elapsed(started)) }
    }

    fun connection(routeTicket: String, deadline: Long? = null): Pair<OkHttpClient, Request> {
        val uri = URI("https://$trustedHost/relay/v2")
        // Resolve once through the phone's own selector. A failed proxy must never
        // make OkHttp retry directly. Android's default socket factory retains VPN routing.
        val selection = FutureTask {
            val selector = ProxySelector.getDefault()
            if (selector == null) Proxy.NO_PROXY else selector.select(uri).first()
        }
        val proxy = try {
            if (deadline == null) {
                selection.run()
                selection.get()
            } else {
                // A system PAC lookup can block before OkHttp starts its own timers.
                Thread(selection, "relay-proxy").apply { isDaemon = true; start() }
                selection.get(deadline - System.nanoTime(), TimeUnit.NANOSECONDS)
            }
        } catch (_: TimeoutException) {
            throw LinkError("relay_connect_timeout")
        } catch (_: Exception) {
            throw LinkError("relay_error")
        } finally {
            selection.cancel(true)
        }
        val client = OkHttpClient.Builder().proxy(proxy)
            .dns(object : Dns {
                override fun lookup(hostname: String): List<InetAddress> {
                    val addresses = Dns.SYSTEM.lookup(hostname)
                    if (proxy == Proxy.NO_PROXY && (hostname != trustedHost || addresses.any { !publicIp(it) }))
                        throw UnknownHostException()
                    return addresses
                }
            })
            .build()
        require(routeTicket.length <= 1017 && routeTicket.matches(
            Regex("""eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCJ9\.[a-zA-Z0-9_-]+\.[a-zA-Z0-9_-]{86}""")))
        val request = Request.Builder().url(uri.toString()).header("Authorization", "Bearer $routeTicket").build()
        return client to request
    }

    companion object {
        fun open(client: OkHttpClient, request: Request, listener: WebSocketListener): WebSocket {
            require(request.isHttps)
            return client.newBuilder()
                .followRedirects(false).followSslRedirects(false).retryOnConnectionFailure(false)
                .connectTimeout(12, TimeUnit.SECONDS).pingInterval(15, TimeUnit.SECONDS)
                .addInterceptor { chain ->
                    chain.proceed(chain.request().newBuilder().removeHeader("Sec-WebSocket-Extensions").build())
                }.build().newWebSocket(request, listener)
        }
        private fun elapsed(since: Long) = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - since)

        internal fun publicIp(address: InetAddress): Boolean {
            val bytes = address.address.map { it.toInt() and 255 }
            val (a, b, c, d) = bytes
            if (bytes.size == 16) {
                val first = a * 256 + b
                val second = c * 256 + d
                return first in 0x2000..0x3fff && first != 0x2002 &&
                    !(first == 0x2001 && (second <= 0x1ff || second == 0xdb8)) &&
                    !(first == 0x3fff && second <= 0xfff)
            }
            return a !in setOf(0, 10, 127) && a < 224 &&
                !(a == 100 && b in 64..127 || a == 169 && b == 254 || a == 172 && b in 16..31 ||
                    a == 192 && (b == 168 || b == 0 && c in setOf(0, 2) || b == 88 && c == 99) ||
                    a == 198 && (b in 18..19 || b == 51 && c == 100) || a == 203 && b == 0 && c == 113)
        }
    }

    internal class Probe(private val proxied: Boolean, private val started: Long = System.nanoTime()) : WebSocketListener() {
        private val done = CountDownLatch(1)
        private val outcome = AtomicReference<Result>()
        private var sentAt = 0L
        private var expected: ByteString? = null

        private fun finish(stage: Stage, status: Int? = null) {
            val result = Result(stage, elapsed(started), if (stage == Stage.ECHO) elapsed(sentAt) else null, status)
            if (outcome.compareAndSet(null, result)) done.countDown()
        }

        fun run(client: OkHttpClient, request: Request): Result {
            require(request.isHttps)
            // OkHttp 4 adds a permessage-deflate offer while building the upgrade.
            // Strip the offer before any hop (including the Wrangler dev proxy).
            val socket = open(client, request, this)
            try {
                if (!done.await(8, TimeUnit.SECONDS)) finish(Stage.TIMEOUT)
                return outcome.get()
            } finally {
                socket.cancel()
                client.dispatcher.executorService.shutdown()
            }
        }

        override fun onOpen(webSocket: WebSocket, response: Response) {
            if (response.header("Sec-WebSocket-Extensions") != null) finish(Stage.PROTOCOL)
        }

        override fun onMessage(webSocket: WebSocket, text: String) = finish(Stage.PROTOCOL)

        override fun onMessage(webSocket: WebSocket, bytes: ByteString) {
            if (outcome.get() != null) return
            if (expected != null) {
                finish(if (bytes == expected) Stage.ECHO else Stage.PROTOCOL)
                return
            }
            // READY has exactly the 22-byte v2 header and an empty JSON object.
            if (bytes.size != 24) return finish(Stage.PROTOCOL)
            val frame = bytes.asByteBuffer()
            if (frame.short.toInt() != 0x0203) return finish(Stage.PROTOCOL)
            val channel = ByteArray(16).also { frame.get(it) }
            if (frame.int != 2 || frame.short.toInt() != 0x7b7d) return finish(Stage.PROTOCOL)
            val nonce = ByteArray(16).also { SecureRandom().nextBytes(it) }
            val probe = ByteBuffer.allocate(42).put(2).put(4).put(channel).putInt(20)
                .put("HPR2".toByteArray()).put(nonce).array().toByteString()
            expected = probe
            sentAt = System.nanoTime()
            if (!webSocket.send(probe)) finish(Stage.PROTOCOL)
        }

        override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
            finish(if (reason == "LIMITED") Stage.LIMITED else Stage.PROTOCOL)
        }

        override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
            val status = response?.code
            val stage = when {
                status == 407 || proxied && t.message?.contains("authenticate with proxy", true) == true -> Stage.PROXY_AUTH
                status == 429 -> Stage.LIMITED
                status == 503 && response.header("Relay-Error") == "DESKTOP_OFFLINE" -> Stage.DESKTOP_OFFLINE
                t is UnknownHostException -> Stage.DNS
                t is SSLException -> Stage.TLS
                proxied && status == null -> Stage.PROXY
                else -> Stage.UPGRADE
            }
            finish(stage, status)
        }
    }
}

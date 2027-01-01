package com.harness.mobile

import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import okio.ByteString
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.IOException
import java.nio.ByteBuffer
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

class RemotePairTest {
    private fun packet(event: Int, wireFrames: Int = 0, payload: ByteArray = byteArrayOf()): ByteArray {
        val wire = ByteArray(wireFrames * 22)
        return ByteBuffer.allocate(1 + 4 + wire.size + payload.size)
            .put(event.toByte())
            .putInt(wire.size)
            .put(wire)
            .put(payload)
            .array()
    }

    private fun fakeRequest() = Request.Builder().url("https://relay.example.com/relay/v2").build()

    private class FakeWebSocket(
        private val id: String,
        private val request: Request,
        private val listener: WebSocketListener,
        private val events: MutableList<String>,
        private val onSendFrame: (FakeWebSocket, ByteString) -> Boolean = { _, _ -> true },
        private val closeHandshakeDelayMs: Long = 0L,
        private val onGracefulClosed: (() -> Unit)? = null,
    ) : WebSocket {
        val closeCalls = AtomicInteger(0)
        val cancelCalls = AtomicInteger(0)
        @Volatile var lastCloseCode: Int = 0
        @Volatile var lastCloseReason: String? = null

        override fun request(): Request = request
        override fun queueSize(): Long = 0L
        override fun send(text: String): Boolean = false
        override fun send(bytes: ByteString): Boolean {
            events.add("$id.send")
            return onSendFrame(this, bytes)
        }

        override fun close(code: Int, reason: String?): Boolean {
            closeCalls.incrementAndGet()
            lastCloseCode = code
            lastCloseReason = reason
            events.add("$id.close($code,$reason)")
            Thread({
                if (closeHandshakeDelayMs > 0) Thread.sleep(closeHandshakeDelayMs)
                if (cancelCalls.get() == 0) {
                    onGracefulClosed?.invoke()
                    events.add("$id.onClosed")
                    listener.onClosed(this, code, reason ?: "")
                }
            }, "fake-ws-close-$id").apply { isDaemon = true; start() }
            return true
        }

        override fun cancel() {
            cancelCalls.incrementAndGet()
            events.add("$id.cancel")
            listener.onFailure(this, IOException("cancelled"), null)
        }
    }

    @Test
    fun networkHandoffCarriesOnlyThePreviousReadyChannelForThisTicketAndHost() {
        val events = mutableListOf<String>()
        val request = fakeRequest()
        val ready = ByteBuffer.allocate(24).put(2).put(3).put(ByteArray(16) { it.toByte() })
            .putInt(2).put(123).put(125).array()
        val session = RemotePair(stepOverride = { op, _ ->
            when (op) { 2 -> packet(1,1); 4 -> packet(5); else -> byteArrayOf() }
        }, openOverride = { _, req, listener ->
            FakeWebSocket("old",req,listener,events,onSendFrame = { ws, _ ->
                listener.onMessage(ws,ByteString.of(*ready)); true
            }, closeHandshakeDelayMs=2000)
        })
        session.run(OkHttpClient(),request,2,byteArrayOf(),{true},{_,_->},{},{},keep=true)
        val handoff = RelayHandoff()
        handoff.remember(request,"a",requireNotNull(session.channel))
        val start = System.nanoTime()
        session.networkChanged()
        session.close()
        assertTrue(TimeUnit.NANOSECONDS.toMillis(System.nanoTime()-start)<1000)
        assertTrue(events.contains("old.close(1000,closed)"))
        val header="Relay-Previous-Channel"
        assertEquals("000102030405060708090a0b0c0d0e0f",handoff.upgrade(request,"a").header(header))
        assertEquals(null,handoff.upgrade(request,"b").header(header))
        val other=request.newBuilder().url("https://other.example.com/relay/v2").build()
        assertEquals(null,handoff.upgrade(other,"a").header(header))
    }

    @Test
    fun authenticatedHeartbeatsAndSnapshotsReuseOneSocketAcrossBackgroundIntervals() {
        for (seconds in listOf(60, 300, 900)) {
            val events = mutableListOf<String>()
            var opens = 0
            var replies = 0
            var op = 0
            val pair = RemotePair(stepOverride = { next, _ ->
                when (next) {
                    2, 8, 7 -> { op = next; packet(1, 1) }
                    4 -> {
                        replies++
                        packet(if (op == 7) 7 else 5, payload = replies.toString().toByteArray())
                    }
                    6 -> byteArrayOf()
                    else -> error("unexpected $next")
                }
            }, openOverride = { _, req, listener ->
                opens++
                FakeWebSocket("session", req, listener, events, onSendFrame = { ws, _ ->
                    listener.onMessage(ws, ByteString.of(*ByteArray(22)))
                    true
                })
            })
            pair.run(OkHttpClient(), fakeRequest(), 2, byteArrayOf(), { true }, { _, _ -> },
                { error("pair") }, { error("activate") }, keep = true)
            val beats = seconds * 1000L / heartbeatDelay("online", 0, false)
            repeat(beats.toInt()) {
                assertTrue(pair.available)
                pair.call(8, byteArrayOf(), current = { true })
            }
            val result = pair.call(7, byteArrayOf(), "workspace") { true }
            assertEquals((beats + 2).toString(), String(requireNotNull(result)))
            assertEquals(1, opens)
            assertTrue(events.none { it.contains("close") || it.contains("cancel") })
            pair.close()
        }
    }

    @Test
    fun backgroundDuringPendingSnapshotUsesGracefulCloseWithoutCancel() {
        val events = Collections.synchronizedList(mutableListOf<String>())
        val snapshotSent = CountDownLatch(1)
        val active = AtomicBoolean(true)
        lateinit var ws1: FakeWebSocket
        val stepCount = AtomicInteger(0)

        val pair = RemotePair(
            stepOverride = { op, _ ->
                events.add("s1.step($op)")
                when (op) {
                    2 -> packet(event = 1, wireFrames = 1)
                    4 -> {
                        if (stepCount.incrementAndGet() == 1) {
                            packet(event = 5, payload = """{"instance_id":"desk"}""".toByteArray())
                        } else {
                            packet(event = 7, payload = """{"ok":true}""".toByteArray())
                        }
                    }
                    7 -> packet(event = 1, wireFrames = 1)
                    6 -> byteArrayOf()
                    else -> error("unexpected op $op")
                }
            },
            openOverride = { _, req, listener ->
                val sent = AtomicInteger(0)
                ws1 = FakeWebSocket("ws1", req, listener, events, onSendFrame = { ws, _ ->
                    if (sent.incrementAndGet() == 1) {
                        // Reply to initial handshake immediately so run(keep = true) succeeds.
                        Thread { listener.onMessage(ws, ByteString.of(*ByteArray(22))) }.start()
                    } else {
                        // Second send is the snapshot request; leave it pending until onStop.
                        snapshotSent.countDown()
                    }
                    true
                }, closeHandshakeDelayMs = 20L)
                ws1
            },
            gracefulWaitMs = 1000L,
        )

        val meta = pair.run(
            OkHttpClient(), fakeRequest(), 2, "{}".toByteArray(),
            current = { active.get() },
            status = { _, _ -> }, persist = {}, promote = {}, keep = true
        )
        assertTrue(meta != null && String(meta).contains("desk"))
        assertTrue(pair.available)

        val worker = Executors.newSingleThreadExecutor()
        try {
            val pendingCall = worker.submit<LinkError?> {
                try {
                    pair.call(7, """{"operation":"workspace"}""".toByteArray(), "workspace") { active.get() }
                    null
                } catch (e: LinkError) {
                    e
                }
            }
            assertTrue("snapshot request was sent", snapshotSent.await(2, TimeUnit.SECONDS))

            // Simulate ConnectionPlugin.onStop while waiting for snapshot reply.
            active.set(false)
            pair.closeGracefully()

            val err = pendingCall.get(3, TimeUnit.SECONDS)
            assertEquals("interrupted", err?.state)
            assertEquals(1, ws1.closeCalls.get())
            assertEquals(1000, ws1.lastCloseCode)
            assertEquals("closed", ws1.lastCloseReason)
            assertEquals("socket.cancel() must not override graceful close", 0, ws1.cancelCalls.get())
            assertFalse(pair.available)
        } finally {
            worker.shutdownNow()
        }
    }

    @Test
    fun backgroundRaceBeforeCloseGracefullyStillAvoidsCancel() {
        val events = Collections.synchronizedList(mutableListOf<String>())
        val snapshotSent = CountDownLatch(1)
        val active = AtomicBoolean(true)
        lateinit var ws1: FakeWebSocket

        val pair = RemotePair(
            stepOverride = { op, _ ->
                when (op) {
                    2 -> packet(event = 1, wireFrames = 1)
                    4 -> packet(event = 5, payload = """{"ok":1}""".toByteArray())
                    7 -> packet(event = 1, wireFrames = 1)
                    6 -> byteArrayOf()
                    else -> error("unexpected op $op")
                }
            },
            openOverride = { _, req, listener ->
                val sent = AtomicInteger(0)
                ws1 = FakeWebSocket("ws1", req, listener, events, onSendFrame = { ws, _ ->
                    if (sent.incrementAndGet() == 1) {
                        Thread { listener.onMessage(ws, ByteString.of(*ByteArray(22))) }.start()
                    } else {
                        snapshotSent.countDown()
                    }
                    true
                }, closeHandshakeDelayMs = 15L)
                ws1
            },
            gracefulWaitMs = 1000L,
        )

        pair.run(OkHttpClient(), fakeRequest(), 2, "{}".toByteArray(), { active.get() }, { _, _ -> }, {}, {}, keep = true)

        val worker = Executors.newSingleThreadExecutor()
        try {
            val pendingCall = worker.submit<LinkError?> {
                try {
                    pair.call(7, "{}".toByteArray(), "workspace") { active.get() }
                    null
                } catch (e: LinkError) {
                    e
                }
            }
            assertTrue(snapshotSent.await(2, TimeUnit.SECONDS))

            // Simulate the race where foreground=false / generation++ happens before closeGracefully().
            active.set(false)
            val err = pendingCall.get(3, TimeUnit.SECONDS)
            assertEquals("interrupted", err?.state)
            assertEquals(1, ws1.closeCalls.get())
            assertEquals("race must still close gracefully without socket.cancel()", 0, ws1.cancelCalls.get())
        } finally {
            worker.shutdownNow()
        }
    }

    @Test
    fun backgroundDuringSnapshotThenImmediateResumeReconnectsInOrderWithout409() {
        val events = Collections.synchronizedList(mutableListOf<String>())
        val relaySlotHeld = AtomicBoolean(false)
        val rejected409 = AtomicInteger(0)
        val snapshotSent = CountDownLatch(1)
        val active1 = AtomicBoolean(true)
        val active2 = AtomicBoolean(true)
        lateinit var ws1: FakeWebSocket
        lateinit var ws2: FakeWebSocket

        fun buildSession(label: String, delayFirstSnapshot: Boolean): RemotePair {
            val responses = AtomicInteger(0)
            return RemotePair(
                stepOverride = { op, _ ->
                    events.add("$label.step($op)")
                    when (op) {
                        2 -> packet(event = 1, wireFrames = 1)
                        4 -> if (responses.incrementAndGet() == 1) {
                            packet(event = 5, payload = """{"session":"$label"}""".toByteArray())
                        } else {
                            packet(event = 7, payload = """{"snapshot":"$label"}""".toByteArray())
                        }
                        7 -> packet(event = 1, wireFrames = 1)
                        6 -> byteArrayOf()
                        else -> error("unexpected op $op")
                    }
                },
                openOverride = { _, req, listener ->
                    events.add("$label.open")
                    if (!relaySlotHeld.compareAndSet(false, true)) {
                        // Mirror relay/worker.ts rejecting same-route reconnect with 409 while old socket is still live.
                        rejected409.incrementAndGet()
                        val resp = Response.Builder()
                            .request(req)
                            .protocol(Protocol.HTTP_1_1)
                            .code(409)
                            .message("Conflict")
                            .build()
                        val rejected = FakeWebSocket("$label-409", req, listener, events)
                        Thread { listener.onFailure(rejected, IOException("HTTP 409"), resp) }.start()
                        return@RemotePair rejected
                    }
                    val sends = AtomicInteger(0)
                    val ws = FakeWebSocket(
                        label, req, listener, events,
                        onSendFrame = { socket, _ ->
                            val n = sends.incrementAndGet()
                            if (n == 1) {
                                Thread { listener.onMessage(socket, ByteString.of(*ByteArray(22))) }.start()
                            } else if (delayFirstSnapshot) {
                                snapshotSent.countDown()
                            } else {
                                Thread { listener.onMessage(socket, ByteString.of(*ByteArray(22))) }.start()
                            }
                            true
                        },
                        closeHandshakeDelayMs = 40L,
                        onGracefulClosed = { relaySlotHeld.set(false) },
                    )
                    if (label == "ws1") ws1 = ws else ws2 = ws
                    ws
                },
                gracefulWaitMs = 1500L,
            )
        }

        val worker = Executors.newSingleThreadExecutor()
        try {
            val s1 = buildSession("ws1", delayFirstSnapshot = true)
            worker.submit {
                s1.run(OkHttpClient(), fakeRequest(), 2, "{}".toByteArray(), { active1.get() }, { _, _ -> }, {}, {}, keep = true)
            }.get(2, TimeUnit.SECONDS)

            // Start waiting for snapshot on the plugin single worker.
            val interruptedFuture = worker.submit<String> {
                try {
                    s1.call(7, """{"cmd":"get_snapshot"}""".toByteArray(), "workspace") { active1.get() }
                    "unexpected_success"
                } catch (e: LinkError) {
                    e.state
                }
            }
            assertTrue(snapshotSent.await(2, TimeUnit.SECONDS))

            // Switch to background (onStop) and immediately return to foreground (onResume -> reconnect + snapshot).
            active1.set(false)
            s1.closeGracefully()
            worker.execute { s1.close(force = false) }

            val reconnectFuture = worker.submit<String> {
                val s2 = buildSession("ws2", delayFirstSnapshot = false)
                try {
                    s2.run(OkHttpClient(), fakeRequest(), 2, "{}".toByteArray(), { active2.get() }, { _, _ -> }, {}, {}, keep = true)
                    val snap = s2.call(7, """{"cmd":"get_snapshot"}""".toByteArray(), "workspace") { active2.get() }!!
                    String(snap, Charsets.UTF_8)
                } finally {
                    s2.close(force = false)
                }
            }

            assertEquals("interrupted", interruptedFuture.get(3, TimeUnit.SECONDS))
            val reconnectedSnap = reconnectFuture.get(3, TimeUnit.SECONDS)
            assertEquals("""{"snapshot":"ws2"}""", reconnectedSnap)
            assertEquals("old socket must never be force-cancelled", 0, ws1.cancelCalls.get())
            assertEquals("relay must not see overlapping reconnect 409", 0, rejected409.get())

            val idxClose = events.indexOf("ws1.close(1000,closed)")
            val idxClosed = events.indexOf("ws1.onClosed")
            val idxStep6 = events.indexOf("ws1.step(6)")
            val idxOpen2 = events.indexOf("ws2.open")
            assertTrue("expected ordered close -> onClosed -> step(6) -> ws2.open, got $events",
                idxClose >= 0 && idxClosed > idxClose && idxStep6 > idxClosed && idxOpen2 > idxStep6)
        } finally {
            worker.shutdownNow()
        }
    }

    @Test
    fun backgroundDuringHandshakeRunDoesNotOverrideGracefulCloseWithCancel() {
        val events = Collections.synchronizedList(mutableListOf<String>())
        val handshakeSent = CountDownLatch(1)
        val active = AtomicBoolean(true)
        lateinit var ws1: FakeWebSocket

        val pair = RemotePair(
            stepOverride = { op, _ ->
                when (op) {
                    2 -> packet(event = 1, wireFrames = 1)
                    6 -> byteArrayOf()
                    else -> error("unexpected op $op")
                }
            },
            openOverride = { _, req, listener ->
                ws1 = FakeWebSocket("ws1", req, listener, events, onSendFrame = { _, _ ->
                    handshakeSent.countDown()
                    true
                }, closeHandshakeDelayMs = 15L)
                ws1
            },
            gracefulWaitMs = 1000L,
        )

        val worker = Executors.newSingleThreadExecutor()
        try {
            val runFuture = worker.submit<LinkError?> {
                try {
                    pair.run(OkHttpClient(), fakeRequest(), 2, "{}".toByteArray(), { active.get() }, { _, _ -> }, {}, {}, keep = true)
                    null
                } catch (e: LinkError) {
                    e
                }
            }
            assertTrue(handshakeSent.await(2, TimeUnit.SECONDS))
            active.set(false)
            pair.closeGracefully()

            val err = runFuture.get(3, TimeUnit.SECONDS)
            assertEquals("interrupted", err?.state)
            assertEquals(1, ws1.closeCalls.get())
            assertEquals(0, ws1.cancelCalls.get())
        } finally {
            worker.shutdownNow()
        }
    }

    @Test
    fun transportFailureInForegroundStillCancelsSocket() {
        val events = Collections.synchronizedList(mutableListOf<String>())
        val active = AtomicBoolean(true)
        lateinit var ws1: FakeWebSocket

        val pair = RemotePair(
            stepOverride = { op, _ ->
                when (op) {
                    2 -> packet(event = 1, wireFrames = 1)
                    4 -> packet(event = 5, payload = """{"ok":1}""".toByteArray())
                    7 -> packet(event = 1, wireFrames = 1)
                    6 -> byteArrayOf()
                    else -> error("unexpected op $op")
                }
            },
            openOverride = { _, req, listener ->
                val sent = AtomicInteger(0)
                ws1 = FakeWebSocket("ws1", req, listener, events, onSendFrame = { ws, _ ->
                    if (sent.incrementAndGet() == 1) {
                        Thread { listener.onMessage(ws, ByteString.of(*ByteArray(22))) }.start()
                        true
                    } else {
                        // Simulate foreground transport send failure.
                        false
                    }
                })
                ws1
            },
            gracefulWaitMs = 1000L,
        )

        pair.run(OkHttpClient(), fakeRequest(), 2, "{}".toByteArray(), { active.get() }, { _, _ -> }, {}, {}, keep = true)
        val err = assertThrows(LinkError::class.java) {
            pair.call(7, "{}".toByteArray(), "workspace") { active.get() }
        }
        assertEquals("interrupted", err.state)
        assertTrue("foreground transport failure must cancel socket", ws1.cancelCalls.get() >= 1)
        assertEquals(0, ws1.closeCalls.get())
    }
}

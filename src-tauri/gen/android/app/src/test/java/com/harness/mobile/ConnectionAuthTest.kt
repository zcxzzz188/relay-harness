package com.harness.mobile

import java.io.IOException
import javax.net.ssl.SSLException
import org.junit.Assert.*
import org.junit.Test

class ConnectionAuthTest {
    @Test fun reusedLanRetriesOnlyReadTransportFailuresAndClosesBothFailedClients() {
        assertTrue(LAN_IDLE_SECONDS * 1000 in (heartbeatDelay("online",0,true)+1)..7999L)
        for (op in listOf("", "catalog", "receipt", "accounts", "models", "overview", "file"))
            assertTrue(retryableRead("tasks",op))
        for (op in listOf("workspace","dispatch","takeover","account-change"))
            assertFalse(retryableRead("tasks",op))
        for (action in listOf("unlink","scan")) assertFalse(retryableRead(action,null))
        var discarded = 0
        val value = lanRequest(true,retryableRead("refresh",null),{ true },{ discarded++ }) {
            if (discarded == 0) throw IOException("idle EOF")
            "new"
        }
        assertEquals("new",value)
        assertEquals(1,discarded)
        for ((reused, read, active) in listOf(Triple(true,true,true), Triple(false,true,true),
            Triple(true,false,true), Triple(true,true,false))) {
            discarded = 0
            assertThrows(IOException::class.java) {
                lanRequest(reused,read,{ active },{discarded++}) { throw IOException() }
            }
            assertEquals(if (reused && read && active) 2 else 1,discarded)
        }
        for (failure in listOf(SSLException("pin"),LinkError("revoked"))) {
            var calls=0
            assertThrows(IOException::class.java) {
                lanRequest(true,true,{true},{}) { calls++; throw failure }
            }
            assertEquals(1,calls)
        }
    }

    @Test fun backgroundHeartbeatsDeliverOnlyEnabledAlertsWithoutSecondRoute() {
        var delivered = 0
        HeartbeatAlerts.active = true
        try {
            repeat(45) {
                assertFalse(HeartbeatAlerts.canOpenRemote())
                HeartbeatAlerts.deliver(false,{true}) { delivered++ }
                HeartbeatAlerts.deliver(false,{false}) { delivered++ }
            }
            assertEquals(45,delivered)
            HeartbeatAlerts.deliver(true,{false}) { delivered++ }
            assertEquals(46,delivered)
        } finally { HeartbeatAlerts.active = false }
        assertTrue(HeartbeatAlerts.canOpenRemote())
    }

    @Test fun backgroundKeepsBearerUntilExpiryThenRenewsOnce() {
        val s = Session("old")
        val interval = heartbeatDelay("online", 0, true)
        assertTrue(interval in 1L..7999L)
        for (elapsed in interval..900_000L step interval) {
            if (elapsed >= 900_000L) s.request = { if (it == "old") throw LinkError("unauthorized") }
            s.run()
            assertEquals(if (elapsed < 900_000L) 0 else 1, s.exchanges)
        }
        s.run()
        assertEquals(1, s.exchanges)
        assertEquals("new", s.token)
        assertEquals(45_000L, heartbeatDelay("limited", 45, true))
        assertEquals(60_000L, heartbeatDelay("limited", 0, false))
    }

    @Test fun remoteRetryAfterSurvivesPageChangeAndRoundsUp() {
        val limit = RemoteLimit()
        limit.check(0)
        limit.record(remoteError("429:15"), 1)
        limit.record(remoteError("403:60"), 2)
        assertEquals(15, assertThrows(LinkError::class.java) { limit.check(3) }.retryAfter)
        assertEquals(1, assertThrows(LinkError::class.java) { limit.check(15_000_000_000L) }.retryAfter)
        limit.check(15_000_000_001L)
        assertEquals("missing", remoteError("404:60").state)
        assertEquals("unauthorized", remoteError("401:60").state)
    }

    @Test fun remoteBodyLimitsUseOriginalUtf8BeforeSending() {
        for ((op, max) in listOf("dispatch" to 65536, "takeover" to 16384, "account-change" to 2048)) {
            val text = "合" + "a".repeat(max - 3)
            checkRemoteBody(op, text)
            assertEquals("oversize", assertThrows(LinkError::class.java) { checkRemoteBody(op, text + "x") }.state)
        }
        assertEquals("oversize", assertThrows(LinkError::class.java) {
            checkRemoteBody("dispatch", "x".repeat(410000))
        }.state)
    }

    private class Session(var token: String? = null) {
        var paired = true
        var foreground = true
        var generation = 0
        var exchanges = 0
        var clears = 0
        val requests = mutableListOf<String>()
        var exchange: () -> String = { "new" }
        var request: (String) -> Unit = {}

        fun run(unlink: Boolean = false): String? {
            val start = generation
            return authenticatedRequest(
                cached = token,
                current = { foreground && generation == start },
                cache = { token = it },
                exchange = { exchanges++; exchange() },
                meta = { requests.add("meta/$it"); request(it); "metadata" },
                unlink = if (unlink) { bearer ->
                    requests.add("unlink/$bearer")
                    request(bearer)
                } else null,
                clearPairing = { clears++; paired = false }
            )
        }

        fun assertPaired() {
            assertTrue(paired)
            assertEquals(0, clears)
        }
    }

    @Test fun expiredCachedTokenExchangesOnce() {
        val s = Session("old")
        s.request = { if (it == "old") throw LinkError("unauthorized") }
        assertEquals("metadata", s.run())
        assertEquals(listOf("meta/old", "meta/new"), s.requests)
        assertEquals("new", s.token)
        assertEquals(1, s.exchanges)
        s.assertPaired()
    }

    private fun restartAfterExchange(unlink: Boolean) {
        val s = Session()
        s.request = { throw LinkError("unauthorized") }
        val error = assertThrows(LinkError::class.java) { s.run(unlink) }
        assertEquals("offline", error.state)
        assertNull(s.token)
        assertEquals(1, s.exchanges)
        s.assertPaired()
        s.exchange = { "reconnected" }
        s.request = {}
        assertEquals("metadata", s.run())
        assertEquals(2, s.exchanges)
        assertEquals(listOf(if (unlink) "unlink/new" else "meta/new", "meta/reconnected"), s.requests)
        s.assertPaired()
    }

    @Test fun metaUnauthorizedAfterExchangeCanReconnect() = restartAfterExchange(false)
    @Test fun unlinkUnauthorizedAfterExchangeIsNotReplayed() = restartAfterExchange(true)

    @Test fun repeatedUnauthorizedStopsAfterOneExchange() {
        val s = Session("old")
        s.request = { throw LinkError("unauthorized") }
        assertEquals("offline", assertThrows(LinkError::class.java) { s.run() }.state)
        assertEquals(1, s.exchanges)
        assertEquals(listOf("meta/old", "meta/new"), s.requests)
        assertNull(s.token)
        s.assertPaired()
    }

    @Test fun deviceRejectedClearsExactlyOnce() {
        for (cached in listOf(null, "old")) {
            val s = Session(cached)
            s.request = { throw LinkError("unauthorized") }
            s.exchange = { throw LinkError("unauthorized") }
            assertEquals("revoked", assertThrows(LinkError::class.java) { s.run() }.state)
            assertEquals(1, s.exchanges)
            assertEquals(1, s.clears)
            assertFalse(s.paired)
            assertNull(s.token)
        }
    }

    @Test fun successfulUnlinkClearsExactlyOnce() {
        val s = Session("valid")
        assertNull(s.run(unlink = true))
        assertEquals(listOf("unlink/valid"), s.requests)
        assertEquals(0, s.exchanges)
        assertEquals(1, s.clears)
        assertFalse(s.paired)
        assertNull(s.token)
    }

    @Test fun nonAuthFailuresPreservePairingAndPropagate() {
        val incompatible = remoteError("426:60")
        assertEquals("incompatible", incompatible.state)
        for (error in listOf(LinkError("forbidden"), LinkError("limited", 60), incompatible, IOException(), SSLException("pin"))) {
            for (stage in listOf("exchange", "meta", "unlink")) {
                val s = Session()
                if (stage == "exchange") s.exchange = { throw error }
                else s.request = { throw error }
                assertSame(error, assertThrows(IOException::class.java) { s.run(stage == "unlink") })
                assertEquals(1, s.exchanges)
                s.assertPaired()
            }
        }
    }

    @Test fun backgroundAndStaleCallbacksPreservePairing() {
        val background = Session()
        background.foreground = false
        assertEquals("offline", assertThrows(LinkError::class.java) { background.run() }.state)
        assertEquals(0, background.exchanges)
        background.assertPaired()
        for (stage in listOf("exchange", "rejected", "meta", "unlink")) {
            val s = Session()
            when (stage) {
                "exchange" -> s.exchange = { s.generation++; "late" }
                "rejected" -> s.exchange = { s.generation++; throw LinkError("unauthorized") }
                else -> s.request = { s.generation++ }
            }
            assertEquals("offline", assertThrows(LinkError::class.java) { s.run(stage == "unlink") }.state)
            assertEquals(1, s.exchanges)
            assertNull(s.token)
            s.assertPaired()
        }
    }
}

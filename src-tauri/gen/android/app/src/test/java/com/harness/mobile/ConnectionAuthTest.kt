package com.harness.mobile

import java.io.IOException
import javax.net.ssl.SSLException
import org.junit.Assert.*
import org.junit.Test

class ConnectionAuthTest {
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
        for (error in listOf(LinkError("forbidden"), LinkError("limited", 60), IOException(), SSLException("pin"))) {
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

package com.harness.mobile

import java.io.IOException

internal class LinkError(val state: String, val retryAfter: Int = 0) : IOException()

// A null result means unlink succeeded. Only an exchange can reject the device credential.
internal fun <M : Any> authenticatedRequest(
    cached: String?,
    current: () -> Boolean,
    cache: (String?) -> Unit,
    exchange: () -> String,
    meta: (String) -> M,
    unlink: ((String) -> Unit)?,
    clearPairing: () -> Unit
): M? {
    fun checkCurrent() {
        if (!current()) {
            cache(null)
            throw LinkError("offline")
        }
    }

    var token = cached
    while (true) {
        checkCurrent()
        val exchanged = token == null
        val bearer = token ?: try {
            exchange().also {
                checkCurrent()
                cache(it)
            }
        } catch (e: LinkError) {
            if (e.state != "unauthorized") throw e
            checkCurrent()
            cache(null)
            clearPairing()
            throw LinkError("revoked")
        }

        checkCurrent()
        try {
            if (unlink == null) return meta(bearer).also { checkCurrent() }
            unlink(bearer)
        } catch (e: LinkError) {
            if (e.state != "unauthorized") throw e
            cache(null)
            if (exchanged) throw LinkError("offline")
            token = null
            continue
        }
        checkCurrent()
        cache(null)
        clearPairing()
        return null
    }
}

internal fun remoteError(response: String): LinkError {
    val (code, delay) = response.split(':')
    return when (code) {
        "401" -> LinkError("unauthorized")
        "403" -> LinkError("forbidden")
        "404" -> LinkError("missing")
        "410" -> LinkError("expired")
        "413" -> LinkError("oversize")
        "426" -> LinkError("incompatible")
        "429" -> LinkError("limited", delay.toIntOrNull()?.coerceIn(1, 3600) ?: 60)
        else -> LinkError("interrupted")
    }
}

// The plugin worker owns the deadline across pages, token changes and redials.
internal class RemoteLimit {
    private var until: Long? = null

    fun record(error: LinkError, now: Long = System.nanoTime()) {
        if (error.state == "limited") {
            val seconds = error.retryAfter.takeIf { it > 0 } ?: 60
            until = now + seconds * 1_000_000_000L
        }
    }

    fun check(now: Long = System.nanoTime()) {
        val left = (until ?: return) - now
        if (left > 0) throw LinkError("limited", ((left - 1) / 1_000_000_000L + 1).toInt())
        until = null
    }
}

internal fun checkRemoteBody(operation: String, payload: String) {
    val maxBytes = when (operation) {
        "workspace" -> 393216
        "dispatch" -> 65536
        "takeover", "message", "correct" -> 16384
        else -> 2048
    }
    if (payload.length > maxBytes || payload.toByteArray().size > maxBytes) throw LinkError("oversize")
}

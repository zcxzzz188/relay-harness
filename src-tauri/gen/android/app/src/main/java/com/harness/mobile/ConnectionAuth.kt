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

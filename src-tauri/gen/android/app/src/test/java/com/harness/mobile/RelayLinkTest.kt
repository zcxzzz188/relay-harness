package com.harness.mobile

import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Dns
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import java.net.InetAddress
import java.net.Proxy
import java.net.ProxySelector
import java.net.SocketAddress
import java.net.URI
import java.security.KeyStore
import java.security.cert.CertificateFactory
import java.util.Base64
import javax.net.ssl.SSLContext
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509TrustManager

class RelayLinkTest {
    @Test fun lanCatalogIncludesConnectAndProcessCleanup() {
        val base = OkHttpClient.Builder().connectTimeout(7, java.util.concurrent.TimeUnit.SECONDS)
            .readTimeout(12, java.util.concurrent.TimeUnit.SECONDS).build()
        val catalog = lanRequestClient(base, "catalog")
        assertTrue(catalog.readTimeoutMillis >= 15000)
        assertTrue(catalog.callTimeoutMillis > catalog.connectTimeoutMillis + catalog.readTimeoutMillis)
        assertTrue(lanRequestClient(base, "pair").readTimeoutMillis == 125000)
        assertTrue(lanRequestClient(base, "tasks") === base)
    }

    @Test fun onlyCatalogMayOutlastDesktopCapabilityRefresh() {
        assertTrue(remoteReplySeconds(7, "catalog") >= 20L)
        org.junit.Assert.assertEquals(15L, remoteReplySeconds(7, "workspace"))
        for (task in listOf(null, "", "overview", "dispatch", "takeover", "receipt")) {
            org.junit.Assert.assertEquals(12L, remoteReplySeconds(7, task))
        }
        for (operation in listOf(8, 9)) {
            org.junit.Assert.assertEquals(12L, remoteReplySeconds(operation, "catalog"))
        }
    }

    @Test fun pendingDeadlineIncludesProxySelection() {
        val original = ProxySelector.getDefault()
        try {
            ProxySelector.setDefault(object : ProxySelector() {
                override fun select(uri: URI): List<Proxy> {
                    Thread.sleep(8000)
                    return listOf(Proxy.NO_PROXY)
                }
                override fun connectFailed(uri: URI, address: SocketAddress, error: java.io.IOException) = Unit
            })
            val link = RelayLink("wss://demo.workers.dev/relay/v2", "demo.workers.dev")
            val error = assertThrows(LinkError::class.java) {
                link.connection("", System.nanoTime() + 50_000_000L)
            }
            assertTrue(error.state == "relay_connect_timeout")
        } finally {
            ProxySelector.setDefault(original)
        }
    }

    @Test fun proxySelectionFailureIncludesElapsedTime() {
        val original = ProxySelector.getDefault()
        try {
            ProxySelector.setDefault(object : ProxySelector() {
                override fun select(uri: URI): List<Proxy> {
                    Thread.sleep(25)
                    throw IllegalStateException()
                }
                override fun connectFailed(uri: URI, address: SocketAddress, error: java.io.IOException) = Unit
            })
            val link = RelayLink("wss://demo.workers.dev/relay/v2", "demo.workers.dev")
            val result = link.probe("")
            assertTrue(result.stage == RelayLink.Stage.PROXY)
            assertTrue(result.elapsedMs >= 10)
        } finally {
            ProxySelector.setDefault(original)
        }
    }

    @Test fun exactOrigin() {
        RelayLink("wss://demo.workers.dev:443/relay/v2", "demo.workers.dev")
        for (url in listOf("ws://demo.workers.dev/relay/v2", "wss://demo.workers.dev/relay/v2?",
            "wss://demo.workers.dev/relay/v2#x", "wss://demo.workers.dev:9443/relay/v2",
            "wss://a@demo.workers.dev/relay/v2", "wss://other.workers.dev/relay/v2")) {
            assertThrows(IllegalArgumentException::class.java) { RelayLink(url, "demo.workers.dev") }
        }
        for (name in listOf("relay.probe.invalid", "127.0.0.1", "host.local", "localhost", "[::1]")) {
            assertThrows(IllegalArgumentException::class.java) { RelayLink("wss://$name/relay/v2", name) }
        }
    }

    @Test fun reservedAddresses() {
        for (ip in listOf("127.0.0.1", "10.1.1.1", "172.16.0.1", "192.168.0.1", "100.64.0.1",
            "169.254.169.254", "192.0.2.1", "224.0.0.1", "::1", "fe80::1", "fd00::1", "2001:db8::1")) {
            assertFalse(RelayLink.publicIp(InetAddress.getByName(ip)))
        }
        assertTrue(RelayLink.publicIp(InetAddress.getByName("1.1.1.1")))
        assertTrue(RelayLink.publicIp(InetAddress.getByName("2606:4700:4700::1111")))
    }
}

// JVM peer for the Rust local_wss test. Only this test source set can supply
// loopback DNS and the one ephemeral certificate received through stdin.
fun main(args: Array<String>) {
    val input = System.`in`.bufferedReader()
    val port = input.readLine().toInt()
    val der = Base64.getUrlDecoder().decode(input.readLine())
    val ticket = input.readLine()
    val store = KeyStore.getInstance(KeyStore.getDefaultType()).apply {
        load(null)
        setCertificateEntry("probe", CertificateFactory.getInstance("X.509").generateCertificate(der.inputStream()))
    }
    val tm = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm()).apply { init(store) }
    val trust = tm.trustManagers.single() as X509TrustManager
    val ssl = SSLContext.getInstance("TLS").apply { init(null, arrayOf(trust), null) }
    val client = OkHttpClient.Builder().proxy(Proxy.NO_PROXY).dns(object : Dns {
        override fun lookup(hostname: String): List<InetAddress> {
            check(hostname == "relay.probe.invalid")
            return listOf(InetAddress.getByAddress(byteArrayOf(127, 0, 0, 1)))
        }
    }).sslSocketFactory(ssl.socketFactory, trust).build()
    val request = Request.Builder().url("https://relay.probe.invalid:$port/relay/v2")
        .header("Authorization", "Bearer $ticket").build()
    if (args.first() in setOf("PAIR", "SAVE_FAIL", "BUSINESS")) {
        System.load(args[1])
        val failSave = args.first() == "SAVE_FAIL"
        var checked = false
        var saving = false
        var candidate: ByteArray? = null
        var active = false
        try {
            val scan = input.readLine().toByteArray()
            val dispatch = input.readLine().toByteArray()
            val session = RemotePair()
            val data = session.run(client, request, 0, scan, { true },
                { state, code ->
                    check((code != null) == (state == "remote_check"))
                    if (code != null) {
                        check(!checked && code.matches(Regex("[0-9]{6}")))
                        checked = true
                        println(code) // private pipe to the approving test, never inherited stdout
                    }
                },
                {
                    check(checked && !saving && !active && candidate == null)
                    saving = true
                    if (failSave) throw java.io.IOException("synthetic failure")
                    candidate = it
                },
                { check(candidate != null && !active); active = true }, keep = true)
            try {
                check(!failSave && active && data != null && String(data).contains("\"tasks\""))
                val tasks = String(session.call(7, "{}".toByteArray()) { true }!!)
                check("T103" in tasks && "DO_NOT_SEND" !in tasks)
                val etag = Regex("[a-f0-9]{64}").find(tasks.substringAfter("\"etag\""))!!.value
                check("unchanged" in String(session.call(7, """{"etag":"\"$etag\""}""".toByteArray()) { true }!!))
                if (args.first() == "BUSINESS") {
                    fun read(query: ByteArray) = String(session.call(7, query) { true }!!)
                    val accounts = read("""{"operation":"accounts"}""".toByteArray())
                    check("\"accounts\"" in accounts && "synthetic-a" !in accounts)
                    val accepted = read(dispatch)
                    check("\"state\":\"accepted\"" in accepted)
                    check(accepted == read("""{"operation":"receipt","key":"${"a".repeat(32)}"}""".toByteArray()))
                    check(accepted == read(dispatch))
                    return
                }
                val deniedWrite = assertThrows(LinkError::class.java) { session.call(7, dispatch) { true } }
                check(deniedWrite.state == "forbidden")
                for (op in listOf("accounts", "models", "catalog")) {
                    val denied = assertThrows(LinkError::class.java) {
                        session.call(7, """{"operation":"$op"}""".toByteArray()) { true }
                    }
                    check(denied.state == "forbidden")
                }
            } finally {
                session.close()
            }
        } catch (e: LinkError) {
            check(failSave && e.state == "storage" && saving && !active && candidate == null)
        }
        return
    }
    val result = RelayLink.Probe(false).run(client, request)
    println("OkHttp WSS $result")
    check(result.stage == RelayLink.Stage.valueOf(args.single()))
}

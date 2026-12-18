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
    if (args.first() in setOf("PAIR", "SAVE_FAIL")) {
        System.load(args[1])
        val failSave = args.first() == "SAVE_FAIL"
        var checked = false
        var saving = false
        var candidate: ByteArray? = null
        var active = false
        try {
            val data = RemotePair().run(client, request, 0, input.readLine().toByteArray(), { true },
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
                { check(candidate != null && !active); active = true })
            check(!failSave && active && data != null && String(data).contains("\"features\":[]"))
        } catch (e: LinkError) {
            check(failSave && e.state == "storage" && saving && !active && candidate == null)
        }
        return
    }
    val result = RelayLink.Probe(false).run(client, request)
    println("OkHttp WSS $result")
    check(result.stage == RelayLink.Stage.valueOf(args.single()))
}

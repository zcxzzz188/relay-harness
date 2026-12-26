package com.harness.mobile

import okhttp3.ResponseBody.Companion.toResponseBody
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Response
import org.junit.Assert.*
import org.junit.Test
import java.io.File

class MobileUpdateTest {
    @Test fun legacyManifestAndRateLimitUsePublishedApkAndItsOwnDigest() {
        val base = "https://github.com/zcxzzz188/relay-harness/releases"
        val path = "/zcxzzz188/relay-harness/releases/download/v2.1.1/renamed-universal.apk"
        val digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        val requests = mutableListOf<String>()
        val http = OkHttpClient.Builder().addInterceptor { chain ->
            val req = chain.request()
            requests.add(req.method + " " + req.url)
            val res = Response.Builder().request(req).protocol(Protocol.HTTP_1_1).message("").code(200)
            val body = when (req.url.toString()) {
                "$base/latest/download/latest.json" -> """{"version":"2.1.1","platforms":{}}"""
                "https://api.github.com/repos/zcxzzz188/relay-harness/releases/latest" -> {
                    res.code(403)
                    "rate limit exceeded"
                }
                "$base/latest" -> {
                    res.request(req.newBuilder().url("$base/tag/v2.1.1").build())
                    ""
                }
                "$base/expanded_assets/v2.1.1" -> """
                    <li><a href="other.zip">Windows</a>sha256:${"0".repeat(64)}</li>
                    <li><a href="$path">Android</a><span>$digest</span></li>
                """
                "https://github.com$path" -> {
                    res.header("Content-Length", "3")
                    if (req.method == "HEAD") "" else "abc"
                }
                else -> error("unexpected request: ${req.url}")
            }
            res.body(body.toResponseBody()).build()
        }.build()
        val source = UpdateSource("2.1.0", client = http)
        val release = requireNotNull(source.latest())
        assertEquals("2.1.1", release.version)
        assertEquals("https://github.com$path", release.url)
        assertEquals(digest, release.digest)
        assertEquals("HEAD ${release.url}", requests.last())
        val temp = File.createTempFile("published", ".apk")
        try {
            source.fetch(release, temp)
            assertEquals("abc", temp.readText())
            assertEquals("GET ${release.url}", requests.last())
        } finally { temp.delete() }
        requests.clear()
        assertNull(UpdateSource("2.1.1", client = http).latest())
        assertEquals(listOf("GET $base/latest/download/latest.json"), requests)
    }

    @Test fun localManifestApiFallbackAndDownload() {
        val server = java.net.ServerSocket(0, 8, java.net.InetAddress.getByName("127.0.0.1"))
        val digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        val pages = mutableMapOf<String, String>()
        fun serve(path: String, text: String) { pages[path] = text }
        serve("/latest", """{"version":"2.2.0","android":{"size":3,"url":"https://example.org/a","digest":"$digest"}}""")
        serve("/api", """{"tag_name":"v2.2.0","assets":[{"name":"mobile-release.apk","size":3,"browser_download_url":"https://example.org/a","digest":"$digest"}]}""")
        serve("/file", "abc")
        val url = "http://127.0.0.1:" + server.localPort
        val temp = File.createTempFile("http-update", ".apk")
        val worker = kotlin.concurrent.thread(isDaemon = true) {
            while (!server.isClosed) {
                val socket = try { server.accept() } catch (_: java.net.SocketException) { break }
                socket.use {
                    val input = it.getInputStream().bufferedReader()
                    val path = input.readLine().split(" ")[1]
                    while (!input.readLine().isNullOrEmpty()) { }
                    val status = if (path in pages) "200 OK" else "404 Not Found"
                    val data = pages[path].orEmpty().toByteArray()
                    val output = it.getOutputStream()
                    output.write("HTTP/1.1 $status\r\nConnection: close\r\nContent-Length: ${data.size}\r\n\r\n".toByteArray())
                    output.write(data)
                }
            }
        }
        try {
            val source = UpdateSource("2.1.1", "$url/latest", "$url/missing")
            val release = requireNotNull(source.latest())
            assertEquals(release, UpdateSource("2.1.1", "$url/missing", "$url/api").latest())
            assertNull(UpdateSource("2.2.0", "$url/latest", "$url/missing").latest())
            source.fetch(release.copy(url = "$url/file"), temp)
            assertEquals("abc", temp.readText())
            val error = assertThrows(IllegalStateException::class.java) {
                source.fetch(release.copy(url = "$url/missing"), temp)
            }
            assertEquals("HTTP 404", error.message)
        } finally {
            server.close()
            worker.join(2000)
            temp.delete()
        }
    }

    @Test fun manifestWorksWhenGithubApiIsRateLimited() {
        val digest = "sha256:" + "a".repeat(64)
        val release = resolveUpdate({
            manifestRelease("2.2.0","2.1.1","说明","https://example.org/new.apk",12,digest)
        }, { error("HTTP 403") })
        assertEquals("2.2.0", release?.version)
        assertEquals(digest, release?.digest)
        assertNull(resolveUpdate({ null }, { error("must not request API") }))
        assertEquals(release,resolveUpdate({ error("legacy manifest") }, { release }))
        assertThrows(IllegalArgumentException::class.java) {
            manifestRelease("2.2.0","2.1.1","","https://example.org/a.apk",12,"")
        }
    }

    @Test fun comparesReleaseVersionsNumerically() {
        assertTrue(newerRelease("v2.2.1", "2.1.1"))
        assertTrue(newerRelease("2.2.1", "2.2.0"))
        assertFalse(newerRelease("2.2.1", "2.2.1"))
        assertFalse(newerRelease("v2.1.1", "2.2.0"))
        assertTrue(newerRelease("v1.0.20", "1.0.9"))
        assertTrue(newerRelease("1.1.0", "1.0.20"))
        assertTrue(newerRelease("v2.0.0", "1.10.19"))
        assertFalse(newerRelease("v1.0.20", "1.0.20"))
        assertFalse(newerRelease("v1.0.9", "1.0.20"))
        assertThrows(IllegalArgumentException::class.java) { newerRelease("invalid", "1.0.20") }
    }

    @Test fun verifiesDownloadedBytesAgainstReleaseAsset() {
        val file = File.createTempFile("update", ".apk")
        val digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        try {
            copyApk("abc".toResponseBody(), file, 3, digest)
            assertEquals("abc", file.readText())
            assertThrows(IllegalStateException::class.java) { copyApk("ab".toResponseBody(), file, 3, digest) }
            assertThrows(IllegalStateException::class.java) { copyApk("abd".toResponseBody(), file, 3, digest) }
            assertThrows(IllegalStateException::class.java) { copyApk("abc".toResponseBody(), file, 4, digest) }
        } finally {
            file.delete()
        }
    }
}

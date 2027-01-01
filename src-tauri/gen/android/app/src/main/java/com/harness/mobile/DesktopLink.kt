package com.harness.mobile

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import okhttp3.ConnectionPool
import okhttp3.Dns
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.net.InetAddress
import java.net.Proxy
import java.net.UnknownHostException
import java.nio.ByteBuffer
import java.security.KeyStore
import java.security.MessageDigest
import java.security.SecureRandom
import java.security.cert.CertificateException
import java.security.cert.X509Certificate
import java.util.concurrent.TimeUnit
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import javax.net.ssl.SSLContext
import javax.net.ssl.X509TrustManager

internal fun ByteArray.hex() = joinToString("") { "%02x".format(it) }
internal fun ByteArray.sha256() = MessageDigest.getInstance("SHA-256").digest(this)
internal fun nonce() = ByteArray(16).also { SecureRandom().nextBytes(it) }.hex()
internal fun checkCode(token: String, nonce: String): String {
    val bytes = "$token:$nonce".toByteArray().sha256()
    return ((ByteBuffer.wrap(bytes).int.toLong() and 0xffffffffL) % 1000000).toString().padStart(6, '0')
}

internal class Vault(context: Context, candidate: Boolean = false) {
    private val name = if (candidate) "activation" else "desktop"
    private val file = AtomicFile(File(context.noBackupFilesDir, "$name.gcm"))
    private val alias = "com.harness.mobile.$name"
    private fun key(): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        val existing = store.getKey(alias, null) as? SecretKey
        if (existing != null) return existing
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        generator.init(KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
            .setKeySize(256).setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE).build())
        return generator.generateKey()
    }

    fun exists() = file.baseFile.exists() || File(file.baseFile.path + ".bak").exists()
    fun clear() {
        file.delete()
        KeyStore.getInstance("AndroidKeyStore").apply { load(null); deleteEntry(alias) }
    }

    fun save(record: JSONObject) {
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key())
        require(cipher.iv.size == 12)
        val encrypted = cipher.iv + cipher.doFinal(record.toString().toByteArray())
        val remote = record.optInt("v") == 2
        val out = file.startWrite()
        try {
            out.write(encrypted)
            // AtomicFile may only log sync/rename failures. Propagate a failed
            // sync before committing either remote record or releasing its barrier.
            if (remote) out.fd.sync()
            file.finishWrite(out)
        } catch (e: Exception) {
            file.failWrite(out)
            throw e
        }
        if (remote) check(file.readFully().contentEquals(encrypted))
    }

    fun read(): JSONObject {
        val encrypted = file.readFully()
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, encrypted, 0, 12))
        return JSONObject(String(cipher.doFinal(encrypted, 12, encrypted.size - 12), Charsets.UTF_8))
    }
}

// The QR fixes both the TLS name and the only allowed destination IP.
// Even a DNS change between pairing and reconnect cannot select a different address.
internal class DesktopLink(record: JSONObject, private val protocol: Int, private val hello: String) {
    private val ip = record.getString("ip")
    private val host = record.getString("host")
    val instance = record.getString("instance_id")
    private val pin = record.getString("fingerprint")
    val local: Boolean
    private val client: OkHttpClient

    init {
        require(record.getInt("v") == protocol && record.getInt("port") == 38473)
        require(instance.matches(Regex("[a-f0-9]{32}")) && pin.matches(Regex("[a-f0-9]{64}")))
        val octets = ip.split('.').map { it.toInt() }
        require(octets.size == 4 && octets.all { it in 0..255 } && octets.joinToString(".") == ip)
        val tail = octets[0] == 100 && octets[1] in 64..127
        local = !tail
        require(tail || octets[0] == 10 || (octets[0] == 172 && octets[1] in 16..31) ||
            (octets[0] == 192 && octets[1] == 168))
        require(host == ip || (tail && host.length <= 253 &&
            host.matches(Regex("""(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+ts\.net"""))))
        val address = InetAddress.getByAddress(octets.map { it.toByte() }.toByteArray())
        val trust = object : X509TrustManager {
            override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
            override fun checkClientTrusted(chain: Array<X509Certificate>, type: String) {
                throw CertificateException()
            }
            override fun checkServerTrusted(chain: Array<X509Certificate>, type: String) {
                val leaf = chain.firstOrNull() ?: throw CertificateException()
                leaf.checkValidity()
                if (leaf.encoded.sha256().hex() != pin) throw CertificateException()
            }
        }
        val ssl = SSLContext.getInstance("TLS").apply { init(null, arrayOf(trust), null) }
        client = OkHttpClient.Builder()
            // Retire idle sockets before the desktop's 8s header deadline.
            .connectionPool(ConnectionPool(1, LAN_IDLE_SECONDS, TimeUnit.SECONDS))
            .proxy(Proxy.NO_PROXY)
            .dns(object : Dns {
                override fun lookup(hostname: String): List<InetAddress> {
                    if (hostname != host) throw UnknownHostException()
                    if (host != ip && InetAddress.getAllByName(host).none { it == address }) {
                        throw UnknownHostException()
                    }
                    return listOf(address)
                }
            })
            .sslSocketFactory(ssl.socketFactory, trust)
            // OkHttp's default hostname verifier still checks the certificate SAN.
            .followRedirects(false).followSslRedirects(false).retryOnConnectionFailure(false)
            .connectTimeout(7, TimeUnit.SECONDS).readTimeout(12, TimeUnit.SECONDS)
            .callTimeout(20, TimeUnit.SECONDS).build()
    }

    fun cancel() = client.dispatcher.cancelAll()

    fun close() {
        cancel()
        client.connectionPool.evictAll()
        client.dispatcher.executorService.shutdown()
    }

    internal fun requestBuilder(path: String): Request.Builder {
        val builder = Request.Builder().url("https://$host:38473/api/v1/$path")
            .header("X-Harness-Protocol-Major", protocol.toString())
        if (path == "meta") builder.header("X-Harness-Client", hello)
        return builder
    }

    private fun request(path: String, data: JSONObject? = null, bearer: String? = null, etag: String = "", key: String = "", revision: String = ""): JSONObject {
        val builder = requestBuilder(path)
        if (key.isNotEmpty()) builder.header("Idempotency-Key", key)
        if (revision.isNotEmpty()) builder.header("If-Match", "\"$revision\"")
        if (etag.isNotEmpty()) {
            require(etag.matches(Regex("\"[0-9a-f]{64}\"")))
            builder.header("If-None-Match", etag)
        }
        if (bearer != null) builder.header("Authorization", "Bearer $bearer")
        if (data != null) {
            val body = data.toString().toRequestBody("application/json".toMediaType())
            if (path.startsWith("accounts/codex/") || path.startsWith("models/")) builder.patch(body)
            else builder.post(body)
        }
        if (path == "devices/self") builder.delete()
        val http = lanRequestClient(client, path)
        http.newCall(builder.build()).execute().use { response ->
            when (response.code) {
                304 -> if (etag.isNotEmpty()) return JSONObject().put("unchanged", true) else throw IOException()
                404 -> throw LinkError("missing")
                401 -> throw LinkError("unauthorized")
                403 -> throw LinkError("forbidden")
                410 -> throw LinkError("expired")
                426 -> throw LinkError("incompatible")
                429 -> throw LinkError("limited", response.header("Retry-After")?.toIntOrNull()?.coerceIn(1,3600) ?: 60)
                204 -> return JSONObject()
                413 -> throw LinkError("oversize")
                200, 202, 409, 412 -> {
                    val source = response.body?.source() ?: throw IOException()
                    val tasks = path == "workspace" || path.startsWith("tasks") || path == "catalog" || path == "overview" || path.startsWith("operations/") ||
                        path.startsWith("accounts") || path.startsWith("models")
                    if (source.request(if (tasks) 524289L else 8193L)) throw IOException()
                    val value = JSONObject(source.readUtf8())
                    if (tasks) return JSONObject().put("data", value).put("etag", response.header("ETag"))
                    return value
                }
                else -> throw LinkError("rejected")
            }
        }
    }

    fun pair(token: String, nonce: String) = request("pair", JSONObject()
        .put("token", token).put("name", "Android").put("nonce", nonce).put("instance_id", instance))

    fun exchange(record: JSONObject): String = request("sessions/token", JSONObject()
        .put("device_id", record.getString("device_id")).put("credential", record.getString("credential")))
        .getString("access_token").also { require(it.matches(Regex("[a-f0-9]{64}"))) }

    fun meta(token: String) = request("meta", bearer = token).also {
        require(it.getString("instance_id") == instance)
    }

    fun tasks(token: String, query: JSONObject): JSONObject {
        val op = query.optString("operation")
        if (op.isNotEmpty()) {
            val key = query.getString("key")
            val revision = query.getString("revision")
            if (op == "file") {
                val id = query.getString("id")
                val cursor = query.getString("cursor").toLong()
                require(id.matches(Regex("[0-9a-f]{64}")) && key.matches(Regex("[0-9a-f]{64}")) && cursor >= 0)
                return request("tasks/$id/files/$key?cursor=$cursor", bearer = token)
            }
            val route = controlRoute(op, query.getString("id"), key, revision)
            if (op in listOf("catalog", "receipt", "accounts", "models", "overview")) return request(route, bearer = token)
            return request(route, JSONObject(query.getString("payload")), token, key = key, revision = revision)
        }
        val path = taskRoute(query.getString("id"), query.getString("batch"), query.getString("cursor"),
            query.getString("status"), query.getString("project"), query.getString("task"))
        return request(path, bearer = token, etag = query.getString("etag"))
    }

    fun unlink(token: String) { request("devices/self", bearer = token) }
}

internal fun lanRequestClient(client: OkHttpClient, path: String): OkHttpClient = when (path) {
    "pair" -> client.newBuilder().readTimeout(125, TimeUnit.SECONDS)
        .callTimeout(130, TimeUnit.SECONDS).build()
    // Allow the full connect budget plus capability discovery and process cleanup.
    "catalog" -> client.newBuilder().readTimeout(remoteReplySeconds(7, path), TimeUnit.SECONDS)
        .callTimeout(30, TimeUnit.SECONDS).build()
    else -> client
}

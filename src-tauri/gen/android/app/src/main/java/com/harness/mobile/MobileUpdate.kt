package com.harness.mobile

import android.content.Intent
import android.content.pm.PackageInfo
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.provider.Settings
import com.google.android.material.snackbar.Snackbar
import androidx.core.content.FileProvider
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.withResumed
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.ResponseBody
import okio.HashingSource
import okio.buffer
import okio.sink
import com.google.gson.JsonParser
import java.util.concurrent.TimeUnit
import java.io.File

private const val RELEASES = "https://github.com/zcxzzz188/relay-harness/releases"
private const val MANIFEST = "$RELEASES/latest/download/latest.json"
private const val API = "https://api.github.com/repos/zcxzzz188/relay-harness/releases/latest"

class UpdateFileProvider : FileProvider()

internal fun newerRelease(tag: String, installed: String): Boolean {
    fun parts(version: String) = version.split('.').map { it.toInt() }
    val remote = parts(tag.removePrefix("v"))
    val local = parts(installed)
    require(remote.size == 3 && local.size == 3)
    return remote.indices.firstOrNull { remote[it] != local[it] }?.let { remote[it] > local[it] } ?: false
}

internal fun copyApk(body: ResponseBody, file: File, size: Long, digest: String) {
    val source = HashingSource.sha256(body.source())
    val written = file.sink().buffer().use { it.writeAll(source) }
    check(written == size) { "文件大小不符，收到 $written 字节，预期 $size 字节" }
    check("sha256:${source.hash.hex()}".equals(digest, ignoreCase = true)) { "SHA-256 摘要不一致" }
}

internal data class Release(val version: String, val notes: String, val url: String, val size: Long, val digest: String)

internal fun manifestRelease(version: String, installed: String, notes: String, url: String, size: Long, digest: String): Release? {
    if (!newerRelease(version, installed)) return null
    require(url.startsWith("https://") && size > 0 && digest.matches(Regex("sha256:[a-fA-F0-9]{64}")))
    return Release(version.removePrefix("v"), notes.ifBlank { "该版本未提供更新说明。" }, url, size, digest)
}

internal fun resolveUpdate(manifest: () -> Release?, api: () -> Release?): Release? =
    try { manifest() } catch (first: Exception) {
        try { api() } catch (second: Exception) {
            throw java.io.IOException("清单 " + first.message + "，API " + second.message)
        }
    }

internal class UpdateSource(
    private val installed: String,
    private val manifestUrl: String = MANIFEST,
    private val apiUrl: String = API,
    private val client: OkHttpClient = OkHttpClient.Builder().readTimeout(20, TimeUnit.SECONDS).build()
) {
    private val downloads = client.newBuilder().readTimeout(120, TimeUnit.SECONDS).build()

    fun fetch(release: Release, temp: File) {
        get(release.url, downloads) { copyApk(it, temp, release.size, release.digest) }
    }

    private fun <T> request(url: String, http: OkHttpClient = client, head: Boolean = false, read: (Response) -> T): T {
        val request = Request.Builder().url(url).header("User-Agent", "Harness-Android")
            .apply { if (head) head() }.build()
        return http.newCall(request).execute().use {
            check(it.isSuccessful) { "HTTP ${it.code}" }
            read(it)
        }
    }

    private fun <T> get(url: String, http: OkHttpClient = client, read: (ResponseBody) -> T): T =
        request(url, http) { read(requireNotNull(it.body)) }

    fun latest(): Release? = try {
        resolveUpdate(::manifest, ::apiRelease)
    } catch (error: Exception) {
        try { publishedAsset() } catch (failure: Exception) {
            throw java.io.IOException("${error.message}，发布页 ${failure.message}", failure)
        }
    }

    private fun manifest(): Release? {
        val data = get(manifestUrl) { JsonParser.parseString(it.string()).asJsonObject }
        val version = data["version"].asString
        if (!newerRelease(version, installed)) return null
        val apk = requireNotNull(data["android"]) { "缺少 Android 附件" }.asJsonObject
        return manifestRelease(version, installed, data["notes"]?.asString.orEmpty(),
            apk["url"].asString, apk["size"].asLong, apk["digest"].asString)
    }

    private fun apiRelease(): Release? {
        val data = get(apiUrl) { JsonParser.parseString(it.string()).asJsonObject }
        val tag = data["tag_name"].asString
        if (!newerRelease(tag, installed)) return null
        val version = tag.removePrefix("v")
        val assets = data["assets"].asJsonArray
        val apk = (0 until assets.size()).asSequence().map { assets[it].asJsonObject }
            .first { it["name"].asString.endsWith(".apk", ignoreCase = true) }
        val notes = data["body"]?.takeUnless { it.isJsonNull }?.asString.orEmpty()
        return manifestRelease(version, installed, notes,
            apk["browser_download_url"].asString, apk["size"].asLong, apk["digest"].asString)
    }

    // Older manifests only describe Windows. GitHub still lists the actual asset
    // links and digests on the release page when anonymous REST requests hit 403.
    private fun publishedAsset(): Release? {
        val tag = request("$RELEASES/latest") { it.request.url.pathSegments.last() }
        if (!newerRelease(tag, installed)) return null
        val page = "$RELEASES/expanded_assets/$tag"
        val (url, digest) = request(page) { response ->
            val rows = requireNotNull(response.body).string().split("</li>")
            val link = Regex("""href="([^"]+\.apk)"""", RegexOption.IGNORE_CASE)
            val row = rows.first { link.containsMatchIn(it) }
            val href = link.find(row)!!.groupValues[1]
            val hash = Regex("sha256:[a-fA-F0-9]{64}").find(row)?.value
            requireNotNull(response.request.url.resolve(href)).toString() to requireNotNull(hash)
        }
        val size = request(url, head = true) { it.header("Content-Length")?.toLong() ?: 0 }
        return manifestRelease(tag, installed, "", url, size, digest)
    }

}

internal class MobileUpdate(private val activity: MainActivity) {
    private val source = UpdateSource(BuildConfig.VERSION_NAME)
    private val listeners = mutableListOf<(String) -> Unit>()
    private var checking = false
    private var showResult = false
    private var downloading = false

    private var dismissRelease: (() -> Unit)? = null

    private fun message(text: String) =
        Snackbar.make(activity.findViewById(android.R.id.content), text, Snackbar.LENGTH_LONG).show()

    fun checkForUpdate(manual: Boolean, done: ((String) -> Unit)? = null) {
        if (downloading) {
            done?.invoke("正在下载更新")
            return message("正在下载更新")
        }
        if (done != null) listeners.add(done)
        showResult = showResult || manual
        if (manual) message("正在检查更新…")
        if (checking) return
        checking = true
        activity.lifecycleScope.launch {
            val result = withContext(Dispatchers.IO) { runCatching { source.latest() } }
            activity.lifecycle.withResumed {
                checking = false
                val release = result.getOrNull()
                val status = when {
                    release != null -> "发现新版本 v${release.version}"
                    result.isSuccess -> "已是最新版本"
                    else -> "检查更新失败，${result.exceptionOrNull()?.message}"
                }
                listeners.forEach { it(status) }
                listeners.clear()
                if (release != null) {
                    dismissRelease?.invoke()
                    dismissRelease = activity.showChoice("$status\n${release.notes}", "下载并安装",
                        { dismissRelease = null }) {
                        dismissRelease = null
                        download(release)
                    }
                } else if (showResult) {
                    message(status)
                }
                showResult = false
            }
        }
    }

    private fun download(release: Release) {
        downloading = true
        message("正在下载 v${release.version}…")
        activity.lifecycleScope.launch {
            val result = withContext(Dispatchers.IO) { runCatching { verifiedApk(release) } }
            activity.lifecycle.withResumed {
                downloading = false
                val file = result.getOrNull()
                if (file == null) {
                    val error = result.exceptionOrNull()
                    val reason = if (error is java.net.SocketTimeoutException) "网络超时，请重试" else error?.message
                    message("未安装，$reason")
                    return@withResumed
                }
                install(file)
            }
        }
    }

    private fun install(file: File) {
        fun openInstaller() {
            runCatching {
                val uri = FileProvider.getUriForFile(activity, "${activity.packageName}.updates", file)
                activity.startActivity(Intent(Intent.ACTION_VIEW)
                    .setDataAndType(uri, "application/vnd.android.package-archive")
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
            }.onFailure { message("无法打开系统安装界面") }
        }
        if (Build.VERSION.SDK_INT >= 26 && !activity.packageManager.canRequestPackageInstalls()) {
            val settings = Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:${activity.packageName}"))
            runCatching {
                activity.launchActivityForResult(settings) {
                    if (activity.packageManager.canRequestPackageInstalls()) openInstaller()
                    else message("未允许此来源安装应用")
                }
            }.onFailure { openInstaller() }
        } else openInstaller()
    }

    @Suppress("DEPRECATION")
    private fun verifiedApk(release: Release): File {
        val dir = File(activity.cacheDir, "updates").apply { mkdirs() }
        val temp = File.createTempFile("download-", ".apk", dir)
        try {
            source.fetch(release, temp)
            val pm = activity.packageManager
            val flags = if (Build.VERSION.SDK_INT >= 28) PackageManager.GET_SIGNING_CERTIFICATES
                else PackageManager.GET_SIGNATURES
            fun PackageInfo.signers() = if (Build.VERSION.SDK_INT >= 28)
                signingInfo?.apkContentsSigners?.toSet() else signatures?.toSet()
            val apk = requireNotNull(pm.getPackageArchiveInfo(temp.path, flags)) { "无法解析 APK" }
            val current = pm.getPackageInfo(activity.packageName, flags)
            val signers = apk.signers()
            check(apk.packageName == current.packageName) { "应用包名不一致" }
            check(apk.versionName == release.version) { "APK 版本不符" }
            check(!signers.isNullOrEmpty() && signers == current.signers()) { "APK 签名不一致" }
            val file = File(dir, "update.apk")
            check(temp.renameTo(file)) { "无法保存安装包，请检查存储空间" }
            return file
        } finally {
            temp.delete()
        }
    }
}

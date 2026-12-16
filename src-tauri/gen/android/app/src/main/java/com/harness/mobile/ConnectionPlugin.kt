package com.harness.mobile

import android.Manifest
import android.app.Activity
import android.app.Dialog
import android.content.pm.PackageManager
import android.os.Build
import android.view.WindowManager
import androidx.annotation.Keep
import androidx.appcompat.app.AppCompatActivity
import app.tauri.annotation.Command
import app.tauri.annotation.Permission
import app.tauri.annotation.PermissionCallback
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import com.google.zxing.BarcodeFormat
import com.journeyapps.barcodescanner.BarcodeView
import com.journeyapps.barcodescanner.DefaultDecoderFactory
import org.json.JSONObject
import java.io.IOException
import java.util.concurrent.Executors
import javax.net.ssl.SSLException

private const val LOCAL = "android.permission.ACCESS_LOCAL_NETWORK"

@Keep
@TauriPlugin(permissions = [
    Permission(strings = [Manifest.permission.CAMERA], alias = "camera"),
    Permission(strings = [LOCAL], alias = "local")
])
class ConnectionPlugin(private val screen: Activity) : Plugin(screen) {
    private val vault = Vault(screen)
    private val worker = Executors.newSingleThreadExecutor()
    private var scanner: Dialog? = null
    private var scanned: JSONObject? = null
    private var busy = false
    @Volatile private var foreground = true
    @Volatile private var current: DesktopLink? = null
    @Volatile private var access: String? = null
    @Volatile private var code: String? = null
    @Volatile private var generation = 0

    private fun result(state: String) = JSObject().apply {
        put("state", state)
        put("paired", vault.exists())
    }

    private fun finish(invoke: Invoke, response: JSObject) {
        screen.runOnUiThread {
            busy = false
            code = null
            invoke.resolve(response)
        }
    }

    @Command
    fun control(invoke: Invoke) {
        screen.runOnUiThread {
            val action = invoke.getArgs().getString("action")
            if (action == "status") {
                invoke.resolve(result("pending").apply { put("code", code) })
            } else if (busy || !foreground) {
                invoke.resolve(result("busy"))
            } else {
                busy = true
                if (action == "scan") {
                    if (screen.checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) {
                        cameraReady(invoke)
                    } else requestPermissionForAlias("camera", invoke, "cameraReady")
                } else if (!vault.exists()) {
                    finish(invoke, result("unpaired"))
                } else connect(invoke, null, action == "retry")
            }
        }
    }

    @PermissionCallback
    fun cameraReady(invoke: Invoke) {
        if (!foreground || screen.checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            finish(invoke, result("camera"))
            return
        }
        val view = BarcodeView(screen)
        view.decoderFactory = DefaultDecoderFactory(listOf(BarcodeFormat.QR_CODE))
        val dialog = Dialog(screen, android.R.style.Theme_Material_NoActionBar)
        scanner = dialog
        dialog.setContentView(view)
        dialog.window?.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        dialog.setOnCancelListener { finish(invoke, result("cancelled")) }
        dialog.setOnDismissListener { view.pause(); scanner = null }
        dialog.show()
        view.decodeSingle { barcode ->
            if (!dialog.isShowing) return@decodeSingle
            dialog.dismiss()
            try {
                val text = barcode.text
                require(text.length <= 1024)
                val ticket = JSONObject(text)
                require(ticket.getString("token").matches(Regex("[a-f0-9]{32}")))
                val ttl = ticket.getLong("expires") - System.currentTimeMillis() / 1000
                if (ttl !in 1L..150L) finish(invoke, result("expired"))
                else connect(invoke, ticket, true)
            } catch (_: Exception) {
                finish(invoke, result("invalid"))
            }
        }
        view.resume()
    }

    @PermissionCallback
    fun localReady(invoke: Invoke) {
        val ticket = scanned
        scanned = null
        if (!foreground || screen.checkSelfPermission(LOCAL) != PackageManager.PERMISSION_GRANTED ||
            (ticket == null && invoke.getArgs().getString("action") == "scan")) {
            finish(invoke, result("local"))
        } else connect(invoke, ticket, false)
    }

    private fun connect(invoke: Invoke, ticket: JSONObject?, prompt: Boolean) {
        val start = generation
        val protocol = invoke.getArgs().getInt("protocol")
        val action = invoke.getArgs().getString("action")
        worker.execute {
            try {
                val stored = ticket ?: try { vault.read() } catch (_: Exception) { throw LinkError("storage") }
                val link = DesktopLink(stored, protocol)
                current = link
                if (!foreground || start != generation) throw LinkError("offline")
                if (link.local && Build.VERSION.SDK_INT >= 37 &&
                    screen.checkSelfPermission(LOCAL) != PackageManager.PERMISSION_GRANTED) {
                    if (!prompt) throw LinkError("local")
                    screen.runOnUiThread {
                        if (!foreground || start != generation) finish(invoke, result("offline"))
                        else {
                            scanned = ticket
                            requestPermissionForAlias("local", invoke, "localReady")
                        }
                    }
                    return@execute
                }
                if (ticket != null) {
                    val token = ticket.getString("token")
                    val nonce = nonce()
                    code = checkCode(token, nonce)
                    val reply = try { link.pair(token, nonce) } catch (e: LinkError) {
                        if (e.state == "unauthorized" || e.state == "forbidden") throw LinkError("denied")
                        throw e
                    }
                    code = null
                    val credential = reply.getString("credential")
                    val device = reply.getString("device_id")
                    require(credential.matches(Regex("[a-f0-9]{64}")) && device.matches(Regex("[a-f0-9]{32}")))
                    val record = JSONObject()
                    for (key in listOf("ip", "host", "port", "fingerprint", "instance_id", "v")) {
                        record.put(key, ticket.get(key))
                    }
                    record.put("credential", credential).put("device_id", device)
                    try { vault.save(record) } catch (_: Exception) { throw LinkError("storage") }
                    access = null
                    finish(invoke, result("paired"))
                } else {
                    val query = if (action == "tasks") invoke.getArgs().getJSONObject("query") else null
                    val response = authenticated(link, stored, action == "unlink", start, query)
                    finish(invoke, response)
                }
            } catch (e: LinkError) {
                finish(invoke, result(e.state).apply { put("retry_after", e.retryAfter) })
            } catch (_: SSLException) {
                finish(invoke, result("certificate"))
            } catch (_: IOException) {
                finish(invoke, result(if (ticket == null) "offline" else "interrupted"))
            } catch (_: Exception) {
                finish(invoke, result("invalid"))
            } finally {
                current = null
            }
        }
    }

    private fun authenticated(link: DesktopLink, record: JSONObject, unlink: Boolean, start: Int, query: JSONObject?): JSObject {
        val meta = authenticatedRequest(
            cached = access,
            current = { foreground && generation == start },
            cache = { access = it },
            exchange = { link.exchange(record) },
            meta = { token -> if (query == null) link.meta(token) else link.tasks(token, query) },
            unlink = if (unlink) link::unlink else null,
            clearPairing = vault::clear
        ) ?: return result("unpaired")
        if (query != null) return result("tasks").apply { put("page", meta) }
        return result("online").apply { put("meta", meta) }
    }

    override fun onStop(activity: AppCompatActivity) {
        foreground = false
        generation++
        access = null
        code = null
        scanned = null
        scanner?.cancel()
        current?.cancel()
    }

    override fun onResume(activity: AppCompatActivity) { foreground = true }

    override fun onDestroy(activity: AppCompatActivity) {
        current?.cancel()
        worker.shutdownNow()
    }
}

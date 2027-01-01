package com.harness.mobile

import android.app.job.JobParameters
import android.app.job.JobService
import android.os.Handler
import android.os.Looper
import org.json.JSONObject
import kotlin.concurrent.thread

// A running plugin owns the remote slot. The periodic job remains available
// after process death, when there is no plugin to deliver heartbeat metadata.
internal object HeartbeatAlerts {
    @Volatile var active = false
    fun canOpenRemote() = !active
    fun deliver(foreground: Boolean, allowed: () -> Boolean, sync: () -> Unit) {
        if (foreground || allowed()) sync()
    }
}

// A background check never pairs, unlinks, writes a credential or submits a task.
class AlertJob : JobService() {
    private external fun clientHello(): String
    internal fun backgroundLan(record: JSONObject) = DesktopLink(record, 1, clientHello())
    @Volatile private var active: JobParameters? = null
    @Volatile private var remote: RemotePair? = null
    @Volatile private var lan: DesktopLink? = null

    override fun onStartJob(params: JobParameters): Boolean {
        val alerts = TaskAlerts(this)
        if (getSharedPreferences("connection", 0).getBoolean("disconnected", false) || !alerts.shouldSync()) return false
        active = params
        thread(name = "task-alerts") {
            val result = runCatching {
                check(!Vault(this, candidate = true).exists())
                val record = Vault(this).read()
                check(active === params)
                System.loadLibrary("harness_lib")
                if (record.getInt("v") == 2) {
                    if (!HeartbeatAlerts.canOpenRemote()) return@runCatching null
                    val session = RemotePair()
                    remote = session
                    val url = record.getString("relay_url")
                    val relay = RelayLink(url, requireNotNull(java.net.URI(url).host))
                    val route = record.getJSONObject("grant").getString("route_ticket")
                    val (client, request) = relay.connection(route, session.receiveBy)
                    val bytes = session.run(client, request, 2, record.toString().toByteArray(),
                        { active === params && HeartbeatAlerts.canOpenRemote() }, { _, _ -> }, { error("pairing disabled") },
                        { error("activation disabled") })
                    JSONObject(String(requireNotNull(bytes), Charsets.UTF_8))
                } else {
                    val link = backgroundLan(record)
                    lan = link
                    check(active === params)
                    try {
                        val token = link.exchange(record)
                        check(active === params)
                        link.meta(token)
                    } finally { link.close() }
                }
            }
            Handler(Looper.getMainLooper()).post {
                if (active !== params) return@post
                active = null
                remote = null
                lan = null
                runCatching {
                    if (alerts.shouldSync()) result.getOrNull()?.let { alerts.sync(it) }
                    if ((result.exceptionOrNull() as? LinkError)?.state in listOf("revoked","forbidden"))
                        alerts.reset()
                }
                jobFinished(params, false)
            }
        }
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        active = null
        remote?.cancel()
        lan?.cancel()
        return false
    }
}

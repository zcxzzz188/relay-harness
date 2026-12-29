package com.harness.mobile

import android.Manifest
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.job.JobInfo
import android.app.job.JobScheduler
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import androidx.core.app.NotificationCompat
import app.tauri.plugin.JSObject
import org.json.JSONObject

private const val CHANNEL = "tasks"
private const val JOB = 301
private const val ALERT_LIMIT = 64
private val labels = mapOf(
    "completed" to "任务完成", "failed" to "任务失败", "partial" to "部分步骤失败",
    "interrupted" to "任务中断", "approval" to "需要审批", "takeover" to "等待接手",
    "delivery" to "任务回信失败", "rejected" to "待补/未受理"
)

internal fun alertText(kind: String, title: String?, body: String?): Pair<String, String> {
    val name = title?.takeIf { it.isNotBlank() } ?: "Harness"
    val detail = body?.takeIf { it.isNotBlank() } ?: when (kind) {
        "completed" -> "已完成，点按查看答复。"
        "approval" -> "请打开对话批准或拒绝操作。"
        "takeover" -> "已暂停，请查看原因并选择接手。"
        "rejected" -> "尚未执行，请打开对话补充信息。"
        "delivery" -> "回信失败，请检查邮箱设置。"
        "interrupted" -> "已停止，点按查看进度。"
        else -> "请打开对话查看结果和日志。"
    }
    return (name + " · " + labels[kind]) to detail
}

internal fun canNotify(api: Int, permission: Boolean, app: Boolean, channel: Boolean) =
    (api < 33 || permission) && app && (api < 26 || channel)

internal fun alertKey(id: String, kind: String, token: String): String? {
    require(id.matches(Regex("[0-9a-f]{64}")) && token.matches(Regex("[0-9a-f]{1,20}")))
    return if (kind in labels) "$id/$kind/$token" else null
}

internal fun newAlerts(previous: Set<String>?, current: Set<String>, enabled: Boolean) =
    current.filter { key ->
        enabled && (previous?.let { key !in it } ?: (key.split('/')[1] in listOf("approval", "takeover", "rejected")))
    }

private fun isAction(event: String) = event.split('/')[1] in listOf("approval", "takeover", "rejected")

internal fun remainingAlerts(unread: Set<String>, current: Set<String>, known: Set<String> = emptySet(),
                             rowCount: Int = current.size, ignored: Set<String> = emptySet()): Set<String> {
    // An unknown kind still occupies a slot and cannot resolve an existing unread task.
    val visible = current.map { it.substringBefore('/') }.toSet() + ignored
    if (rowCount < ALERT_LIMIT) return unread.intersect(visible)
    // Pending actions sort before results. Only a window full of actions can displace one.
    if (current.all(::isAction)) return unread
    val resolved = known.filter(::isAction).map { it.substringBefore('/') }.toSet() - visible
    return unread - resolved
}

internal fun displacedAlerts(known: Set<String>, current: Set<String>, pending: Set<String>): Set<String> {
    val visible = current.map { it.substringBefore('/') }.toSet()
    val missing = known.filter { it.substringBefore('/') !in visible }
    val unread = missing.filter { it.substringBefore('/') in pending }
    val recent = (known - current).filterNot(::isAction).take(ALERT_LIMIT)
    return (unread + recent).toSet()
}

// Reading a notification and routing a click have different lifetimes.
internal fun openTarget(id: String?, source: String?, scope: String?, notification: Boolean): String? = when {
    !notification -> null
    !id.isNullOrBlank() && source != null && source == scope -> id
    else -> "legacy"
}

internal fun clickTarget(target: String?, source: String?, scope: String?, unread: Set<String>) =
    target?.takeIf { scope != null && source == scope && it in unread }

internal fun alertAction(action: String, id: String?, source: String?, scope: String?, unread: Set<String>,
                        clear: (Set<String>) -> Unit): String? {
    val target = clickTarget(id, source, scope, unread) ?: return null
    if (action == "read") {
        clear(setOf(target))
        return null
    }
    return target
}

// Called on the main thread, including JobService results.
internal class TaskAlerts(private val context: Context) {
    private val prefs = context.getSharedPreferences("task-alerts", Context.MODE_PRIVATE)
    private val manager = context.getSystemService(NotificationManager::class.java)
    private val scheduler = context.getSystemService(JobScheduler::class.java)
    private val enabled get() = prefs.getBoolean("enabled", false)
    private val unread get() = prefs.getStringSet("unread", emptySet()).orEmpty()
    private val scope get() = prefs.getString("scope", null)

    fun channel() {
        if (Build.VERSION.SDK_INT >= 26) manager.createNotificationChannel(
            NotificationChannel(CHANNEL, "任务动态", NotificationManager.IMPORTANCE_DEFAULT).apply { setShowBadge(true) })
    }

    fun granted() = Build.VERSION.SDK_INT < 33 ||
        context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED

    fun allowed() = canNotify(Build.VERSION.SDK_INT, granted(), manager.areNotificationsEnabled(),
        Build.VERSION.SDK_INT < 26 || manager.getNotificationChannel(CHANNEL)?.importance != NotificationManager.IMPORTANCE_NONE)

    fun enable(on: Boolean) {
        prefs.edit().putBoolean("enabled", on).apply()
        if (!on) {
            cancelJob()
            clear(unread)
        }
    }

    fun reset() {
        clear(unread)
        prefs.edit().remove("scope").remove("seen").remove("recent").apply()
        cancelJob()
    }

    fun status(intent: Intent?): JSObject {
        if (enabled && !allowed()) enable(false)
        val uri = intent?.data?.takeIf { it.scheme == "harness-task" }
        val id = intent?.getStringExtra("alert") ?: uri?.lastPathSegment
        val source = intent?.getStringExtra("scope") ?: uri?.host
        // A background sync may already have removed a clicked notification from unread.
        val target = openTarget(id, source, scope,
            id != null || uri != null || intent?.action == "com.harness.mobile.OPEN_TASK")
        if (target != null) {
            intent?.removeExtra("alert")
            intent?.data = null
            intent?.action = Intent.ACTION_MAIN
        }
        return JSObject().apply {
            put("enabled", enabled)
            put("allowed", allowed())
            put("count", unread.size)
            put("unread", org.json.JSONArray(unread))
            put("scope", scope)
            if (target != null) {
                put("target", target)
            }
        }
    }

    private fun clear(ids: Set<String>) {
        if (ids.isEmpty()) return
        ids.forEach { manager.cancel(it, JOB) }
        prefs.edit().putStringSet("unread", unread - ids).apply()
    }

    fun read(instance: String, id: String) {
        alertAction("read", id, instance, scope, unread, ::clear)
    }

    fun sync(meta: JSONObject) {
        val instance = meta.getString("instance_id")
        if (scope != instance) reset()
        val permissions = meta.getJSONArray("permissions")
        if (meta.optInt("protocol_major") != 1 || (0 until permissions.length()).none { permissions.optString(it) == "view" }) {
            reset()
            return
        }
        val rows = meta.optJSONArray("alerts") ?: return
        require(rows.length() <= ALERT_LIMIT)
        val ignored = mutableSetOf<String>()
        val current = (0 until rows.length()).mapNotNull { i ->
            val row = rows.getJSONArray(i)
            val id = row.getString(0)
            alertKey(id, row.getString(1), row.getString(2)).also { if (it == null) ignored.add(id) }
        }.toSet()
        val previous = prefs.getStringSet("seen", null)
        // An approval can temporarily displace an older result from the bounded meta response.
        val recent = prefs.getStringSet("recent", emptySet()).orEmpty()
        if (enabled && !allowed()) enable(false)
        val known = previous.orEmpty() + recent
        clear(unread - remainingAlerts(unread, current, known, rows.length(), ignored))
        val pending = unread.toMutableSet()
        for (event in newAlerts(if (previous == null) null else known, current, enabled)) {
            val (id, kind) = event.split('/')
            val intent = Intent(context, MainActivity::class.java)
                .setAction("com.harness.mobile.OPEN_TASK")
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
                .setData(Uri.parse("harness-task://$instance/$id"))
                .putExtra("alert", id).putExtra("scope", instance)
            val click = PendingIntent.getActivity(context, 0, intent,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
            val (title, body) = alertText(kind, meta.optJSONObject("alert_titles")?.optString(id),
                meta.optJSONObject("alert_bodies")?.optString(id))
            val notification = NotificationCompat.Builder(context, CHANNEL)
                .setSmallIcon(android.R.drawable.ic_dialog_info)
                .setContentTitle(title).setContentText(body)
                .setStyle(NotificationCompat.BigTextStyle().bigText(body))
                .setContentIntent(click)
                .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
                .setNumber(1).build()
            try {
                manager.notify(id, JOB, notification)
                pending.add(id)
            } catch (_: SecurityException) {
                clear(pending)
                enable(false)
                return
            }
        }
        val displaced = displacedAlerts(known, current, pending)
        prefs.edit().putString("scope", instance).putStringSet("seen", current).putStringSet("recent", displaced)
            .putStringSet("unread", pending).apply()
    }

    fun schedule() {
        if (!enabled || !allowed() || scope == null) return
        val job = JobInfo.Builder(JOB, ComponentName(context, AlertJob::class.java))
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY).setPeriodic(15 * 60_000L).build()
        scheduler.schedule(job)
    }

    fun cancelJob() = scheduler.cancel(JOB)
    fun shouldSync() = enabled && allowed() && scope != null
}

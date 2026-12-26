package com.harness.mobile

import java.net.URLEncoder

// Read paths and control paths are built separately.
internal fun taskRoute(id: String, batch: String, cursor: String, status: String, project: String, task: String): String {
    val key = Regex("[0-9a-f]{64}")
    require(id.isEmpty() || key.matches(id))
    require(batch.isEmpty() || (id.isNotEmpty() && batch == id))
    require(cursor.isEmpty() || key.matches(cursor) || cursor.matches(Regex("[0-9]{1,10}")))
    require(status.length <= 24 && project.length <= 96 && task.length <= 96)
    val path = when {
        id.isEmpty() -> "tasks"
        batch.isEmpty() -> "tasks/$id"
        else -> "tasks/$id/results"
    }
    val query = mapOf("batch" to batch, "cursor" to cursor, "status" to status, "project" to project, "task" to task)
        .filterValues { it.isNotEmpty() }
        .entries.joinToString("&") { (name, value) -> name + "=" + URLEncoder.encode(value, "UTF-8") }
    return if (query.isEmpty()) path else "$path?$query"
}

internal fun controlRoute(operation: String, id: String, key: String, revision: String): String {
    if (operation in listOf("catalog", "accounts", "models", "overview")) {
        require(id.isEmpty() && key.isEmpty() && revision.isEmpty())
        return operation
    }
    require(key.matches(Regex("[0-9a-f]{32}")))
    if (operation == "receipt") return "operations/$key"
    if (operation == "usage-refresh") {
        require(id.isEmpty() && revision.isEmpty())
        return "accounts/usage-refresh"
    }
    if (operation == "account-change" || operation == "model-change") {
        require(revision.matches(Regex("[0-9a-f]{64}")))
        if (operation == "model-change") {
            require(id in listOf("GPT", "Gemini", "DeepSeek"))
            return "models/$id"
        }
        require(id.matches(Regex("[0-9a-f]{64}")))
        return "accounts/codex/$id"
    }
    if (operation == "workspace" || operation == "dispatch") {
        require(id.isEmpty() && revision.isEmpty())
        return if (operation == "workspace") operation else "tasks"
    }
    require(operation in listOf("pause", "resume", "takeover", "message", "correct", "interrupt", "approval"))
    require(id.matches(Regex("[0-9a-f]{64}")) && revision.matches(Regex("[0-9a-f]{64}")))
    return "tasks/$id/$operation"
}

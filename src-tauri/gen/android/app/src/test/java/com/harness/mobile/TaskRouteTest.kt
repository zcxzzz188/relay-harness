package com.harness.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class TaskRouteTest {
    @org.junit.Test fun desktopOperationsUseTheSamePairedEndpoint() {
        org.junit.Assert.assertEquals("workspace", controlRoute("workspace","","a".repeat(32),""))
        checkRemoteBody("workspace", "q".repeat(320000))
    }
    private val id = "a".repeat(64)

    @Test fun listEncodesFilterValuesAndCursor() {
        assertEquals("tasks", taskRoute("", "", "", "", "", ""))
        assertEquals("tasks?cursor=$id&status=quota&project=A%26B+%23%2F&task=T%3F",
            taskRoute("", "", id, "quota", "A&B #/", "T?"))
    }

    @Test fun detailAndResultsRequireTheSameBatch() {
        assertEquals("tasks/$id", taskRoute(id, "", "", "", "", ""))
        assertEquals("tasks/$id/results?batch=$id&cursor=2", taskRoute(id, id, "2", "", "", ""))
        assertThrows(IllegalArgumentException::class.java) { taskRoute(id, "b".repeat(64), "", "", "", "") }
        assertThrows(IllegalArgumentException::class.java) { taskRoute("", id, "", "", "", "") }
    }

    @Test fun rejectOtherRoutesAndUnexpectedCursor() {
        for (invalid in listOf("../devices/self", "https://example.invalid", "$id?x", "$id/results")) {
            assertThrows(IllegalArgumentException::class.java) { taskRoute(invalid, "", "", "", "", "") }
            assertThrows(IllegalArgumentException::class.java) { taskRoute("", "", invalid, "", "", "") }
        }
    }

    @Test fun controlPathsAreBoundToKeysAndRevisions() {
        val key = "b".repeat(32)
        assertEquals("tasks", controlRoute("dispatch", "", key, ""))
        assertEquals("operations/$key", controlRoute("receipt", "", key, ""))
        assertEquals("catalog", controlRoute("catalog", "", "", ""))
        for (op in listOf("pause", "resume", "takeover", "message", "correct", "interrupt", "approval")) {
            assertEquals("tasks/$id/$op", controlRoute(op, id, key, id))
            assertThrows(IllegalArgumentException::class.java) { controlRoute(op, id, key, "") }
            assertThrows(IllegalArgumentException::class.java) { controlRoute(op, "../", key, id) }
        }
        assertThrows(IllegalArgumentException::class.java) { controlRoute("accounts", id, key, id) }
        assertThrows(IllegalArgumentException::class.java) { controlRoute("dispatch", "", "", "") }
    }

    @Test fun accountSettingsAreLimitedToApprovedPaths() {
        val key = "a".repeat(32)
        for (page in listOf("accounts", "models", "overview")) assertEquals(page, controlRoute(page,"","",""))
        assertEquals("accounts/usage-refresh",controlRoute("usage-refresh","",key,""))
        assertEquals("accounts/codex/$id",controlRoute("account-change",id,key,id))
        for (name in listOf("Gemini","GPT","DeepSeek")) {
            assertEquals("models/$name",controlRoute("model-change",name,key,id))
        }
        for (path in listOf("../devices","Gemini/login","GPT?x","codex","")) {
            assertThrows(IllegalArgumentException::class.java) { controlRoute("model-change",path,key,id) }
            assertThrows(IllegalArgumentException::class.java) { controlRoute("account-change",path,key,id) }
        }
        assertThrows(IllegalArgumentException::class.java) { controlRoute("model-change","GPT",key,"") }
        assertThrows(IllegalArgumentException::class.java) { controlRoute("account-change",id,"",id) }
        assertThrows(IllegalArgumentException::class.java) { controlRoute("usage-refresh","login",key,"") }
    }
}

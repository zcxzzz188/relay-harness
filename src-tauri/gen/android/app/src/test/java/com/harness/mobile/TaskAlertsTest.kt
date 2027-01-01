package com.harness.mobile

import org.junit.Assert.*
import org.junit.Test

class TaskAlertsTest {
    @Test fun desktopConnectionNoticeChangesOnLossAndReconnect() {
        DesktopConnectionService.update(true)
        assertEquals("已连接到桌面端", DesktopConnectionService.noticeTitle)
        DesktopConnectionService.update(false)
        assertEquals("请重新连接桌面端", DesktopConnectionService.noticeTitle)
        DesktopConnectionService.update(true)
        assertEquals("已连接到桌面端", DesktopConnectionService.noticeTitle)
        DesktopConnectionService.update(false)
    }

    @Test fun openRetainsRouteAfterReadAndHandlesMissingLegacyTarget() {
        assertNull(openTarget(null, null, "desk", false))
        assertEquals("id", openTarget("id", "desk", "desk", true))
        assertNull(clickTarget("id", "desk", "desk", emptySet()))
        assertEquals("legacy", openTarget(null, null, "desk", true))
        assertEquals("legacy", openTarget("id", "old", "desk", true))
    }

    @Test fun resultTextAndLegacyTitles() {
        val (title, body) = alertText("takeover", "整理账单", "权限不足，请接手")
        assertEquals("整理账单", title)
        assertEquals("权限不足，请接手", body)
        val legacy = alertText("completed", null, null)
        assertEquals("Harness", legacy.first)
        assertTrue(legacy.second.contains("已完成"))
    }

    @Test fun futureKindsDoNotDropKnownAlertsOrClearDisplacedUnread() {
        val ignored = "a".repeat(64)
        val completed = "b".repeat(64)
        val approval = "c".repeat(64)
        val rows = listOf(alertKey(completed, "completed", "1"), alertKey(ignored, "future", "2"),
            alertKey(approval, "approval", "3"))
        val current = rows.filterNotNull().toSet()
        assertEquals(listOf("$completed/completed/1", "$approval/approval/3"), newAlerts(emptySet(), current, true))
        val unread = setOf(ignored, "displaced")
        assertEquals(setOf(ignored), remainingAlerts(unread, current, rowCount = rows.size, ignored = setOf(ignored)))
        val full = current + (1..61).map { "$it/completed/0" }
        assertEquals(unread, remainingAlerts(unread, full, setOf("$ignored/approval/1"), 64, setOf(ignored)))
        assertThrows(IllegalArgumentException::class.java) { alertKey("bad", "completed", "1") }
        assertThrows(IllegalArgumentException::class.java) { alertKey(ignored, "future", "../") }
    }

    @Test fun mailNoticesPreserveV1KindAndDeduplicate() {
        val alert = setOf("a/rejected/f00")
        assertEquals(alert.toList(), newAlerts(null, alert, true))
        assertTrue(newAlerts(alert, alert, true).isEmpty())
        assertTrue(remainingAlerts(setOf("a"), emptySet(), alert).isEmpty())
    }

    @Test fun fullWindowRetainsDisplacedUnreadUntilReadOrCompleteSync() {
        val old = (1..64).map { "$it/completed/0" }.toSet()
        for (incoming in listOf("65/completed/0", "65/approval/1")) {
            val current = old - "1/completed/0" + incoming
            val kept = remainingAlerts(setOf("1"), current, old)
            val pending = kept + newAlerts(old, current, true).map { it.substringBefore('/') }
            assertEquals(setOf("1", "65"), pending)
            assertEquals("1", clickTarget("1", "s", "s", pending))
            val seen = current + displacedAlerts(old, current, pending)
            assertTrue(newAlerts(seen, old, true).isEmpty())
            assertEquals(setOf("65"), remainingAlerts(pending - "1", current))
            assertEquals(setOf("65"), remainingAlerts(pending, current - "2/completed/0"))
        }
    }

    @Test fun evenDisplacedApprovalsRemainDeduplicatedAcrossMultipleFullWindows() {
        val old = setOf("1/approval/1", "2/completed/0")
        val next = (3..66).map { "$it/approval/1" }.toSet()
        val last = (67..130).map { "$it/takeover/1" }.toSet()
        val unread = setOf("1", "2")
        assertEquals(unread, remainingAlerts(unread, next, old))
        val known = next + displacedAlerts(old, next, unread)
        val seen = last + displacedAlerts(known, last, unread)
        assertTrue(newAlerts(seen, old, true).isEmpty())
        assertEquals(listOf("1/approval/2"), newAlerts(seen, setOf("1/approval/2"), true))
        assertTrue(remainingAlerts(unread, emptySet()).isEmpty())
    }

    @Test fun fullWindowWithResultsClearsResolvedActionsButKeepsDisplacedResults() {
        val before = setOf("1/approval/1", "2/takeover/1", "3/failed/1")
        val current = (4..67).map { "$it/completed/0" }.toSet()
        assertEquals(setOf("3"), remainingAlerts(setOf("1", "2", "3"), current, before))
    }

    @Test fun offlineAndFailedOpensCanRetryUntilMatchingDetailIsRead() {
        val unread = mutableSetOf("1", "2")
        val cancelled = mutableListOf<String>()
        fun act(action: String, id: String?, source: String = "s") =
            alertAction(action, id, source, "s", unread) { ids ->
                cancelled.addAll(ids)
                unread.removeAll(ids)
            }
        repeat(2) {
            assertEquals("1", act("status", "1"))
            assertNull(act("status", null))
            assertEquals(setOf("1", "2"), unread)
            assertTrue(cancelled.isEmpty())
        }
        assertNull(act("read", "1", "other"))
        assertTrue(cancelled.isEmpty())
        assertEquals("1", act("status", "1"))
        assertNull(act("read", "1"))
        assertNull(act("read", "1"))
        assertNull(act("status", "1"))
        assertEquals(listOf("1"), cancelled)
        assertEquals(setOf("2"), unread)
    }

    @Test fun clickAndResolutionOnlyClearMatchingTask() {
        val current = setOf("a/approval/1", "b/completed/1")
        val unread = setOf("a", "b")
        assertNull(clickTarget("a", "old", "new", unread))
        assertNull(clickTarget("missing", "new", "new", unread))
        val id = clickTarget("b", "new", "new", unread)
        assertEquals("b", id)
        val remaining = remainingAlerts(unread - requireNotNull(id), current)
        assertEquals(setOf("a"), remaining)
        assertTrue(remainingAlerts(remaining, setOf("b/completed/1")).isEmpty())
    }

    @Test fun notificationPermissionAndChannel() {
        assertTrue(canNotify(24, false, true, false))
        assertTrue(canNotify(32, false, true, true))
        assertFalse(canNotify(33, false, true, true))
        assertFalse(canNotify(37, true, false, true))
        assertFalse(canNotify(37, true, true, false))
        assertTrue(canNotify(37, true, true, true))
    }

    @Test fun deduplicateAndRespectSwitch() {
        val old = setOf("a/completed/1")
        val current = old + "b/approval/2" + "c/takeover/1"
        assertEquals(2, newAlerts(null, current, true).size)
        assertEquals(2, newAlerts(old, current, true).size)
        assertTrue(newAlerts(current, current, true).isEmpty())
        assertTrue(newAlerts(old, current, false).isEmpty())
        assertEquals(1, newAlerts(current, current + "b/approval/3", true).size)
    }
}

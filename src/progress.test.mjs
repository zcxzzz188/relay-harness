import test from "node:test";
import assert from "node:assert/strict";
import { applyProgress } from "./progress.ts";

test("计时只更新目标运行，保留历史事件和审批", () => {
  const run = { run_id: "a", events: [{ id: "old" }], pending_approval: { request_id: "1" } };
  const other = { run_id: "b", events: [] };
  const next = applyProgress([run, other], ["a", { elapsed: 17 }]);
  assert.equal(next[0].elapsed_secs, 17);
  assert.equal(next[0].events, run.events);
  assert.equal(next[0].pending_approval, run.pending_approval);
  assert.equal(next[1], other);
});

test("事件追加和同 ID 更新保持顺序，不修改原数组", () => {
  const original = [{ run_id: "a", events: [{ id: "1", status: "Running" }] }];
  const added = applyProgress(original, ["a", { event: { id: "2" } }]);
  const updated = applyProgress(added, ["a", { event: { id: "1", status: "Done" } }]);
  assert.deepEqual(updated[0].events, [{ id: "1", status: "Done" }, { id: "2" }]);
  assert.equal(original[0].events.length, 1);
  assert.equal(added[0].events[0].status, "Running");
});

test("迟到的计时和事件不能恢复已完成的运行", () => {
  const runs = [{ run_id: "other", events: [] }];
  assert.equal(applyProgress(runs, ["done", { elapsed: 1 }]), runs);
  assert.equal(applyProgress(runs, ["done", { event: { id: "1" } }]), runs);
});

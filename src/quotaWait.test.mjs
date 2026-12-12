import test from "node:test";
import assert from "node:assert/strict";
import { quotaWaitLabel, quotaWaitDetail, remainingPausedSteps } from "./quotaWait.ts";

const wait = { account: "A", reset_at: 1800000000, next_check_at: 1800000030, checks: 0, checking: false };
const local = time => new Date(time * 1000).toLocaleString("zh-CN", { hour12: false });

test("并发等待卡片仅列出未完成的步骤", () => {
  const paused = {
    task: { steps: [{ index: 1 }, { index: 3 }, { index: 4 }] },
    failed_step_pos: 0, completed_outputs: [{ step_index: 3 }], quota_wait: wait,
  };
  assert.deepEqual(remainingPausedSteps(paused), [{ index: 1 }, { index: 4 }]);
});

test("已知重置时间并单独显示缓冲后的检测时间", () => {
  assert.equal(quotaWaitLabel(wait), "等待额度重置");
  assert.equal(quotaWaitDetail(wait), "账号 A · 预计重置 " + local(wait.reset_at) + " · 下次检测 " + local(wait.next_check_at));
});

test("未知时间只显示下次检测时间", () => {
  const detail = quotaWaitDetail({ ...wait, reset_at: null });
  assert.ok(detail.includes("预计重置 未知"));
  assert.ok(detail.includes("下次检测 " + local(wait.next_check_at)));
});

test("检查中与手动暂停状态可区分", () => {
  const checking = { ...wait, checking: true };
  assert.equal(quotaWaitLabel(checking), "正在检测额度");
  assert.ok(!quotaWaitDetail(checking).includes("下次检测"));
  assert.equal(quotaWaitLabel(null), "已暂停");
  assert.equal(quotaWaitLabel(), "已暂停");
});

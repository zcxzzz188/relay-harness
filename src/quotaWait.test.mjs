import test from "node:test";
import assert from "node:assert/strict";
import { quotaWaitLabel, quotaWaitDetail, remainingPausedSteps, usageGroupQuotaStatus } from "./quotaWait.ts";

const wait = { account: "A", reset_at: 1800000000, next_check_at: 1800000030, checks: 0, checking: false };
const geminiWait = {
  account: "Gemini 模型池",
  pool: "Gemini Models",
  reset_at: 1800000000,
  next_check_at: 1800000030,
  checks: 0,
  checking: false,
};
const local = time => new Date(time * 1000).toLocaleString("zh-CN", { hour12: false });

test("并发等待卡片仅列出未完成的步骤", () => {
  const paused = {
    task: { steps: [{ index: 1 }, { index: 3 }, { index: 4 }] },
    failed_step_pos: 0, completed_outputs: [{ step_index: 3 }], quota_wait: wait,
  };
  assert.deepEqual(remainingPausedSteps(paused), [{ index: 1 }, { index: 4 }]);
  assert.deepEqual(remainingPausedSteps({...paused,quota_wait:null}), [{ index: 1 }, { index: 4 }]);
});

test("GPT 与 Gemini 已知恢复时间均统一显示预计恢复与自动继续", () => {
  assert.equal(quotaWaitLabel(wait), "等待额度重置");
  assert.equal(
    quotaWaitDetail(wait),
    "账号 A · 预计恢复 " + local(wait.reset_at) + " · 下次检测 " + local(wait.next_check_at) + " · 恢复后自动继续",
  );
  assert.equal(quotaWaitLabel(geminiWait), "等待额度重置");
  assert.equal(
    quotaWaitDetail(geminiWait),
    "Gemini 模型池 · 预计恢复 " + local(geminiWait.reset_at) + " · 下次检测 " + local(geminiWait.next_check_at) + " · 恢复后自动继续",
  );
});

test("未知时间只显示预计恢复未知和下次检测时间", () => {
  const detail = quotaWaitDetail({ ...wait, reset_at: null });
  assert.ok(detail.includes("预计恢复 未知"));
  assert.ok(detail.includes("下次检测 " + local(wait.next_check_at)));
  assert.ok(detail.includes("恢复后自动继续"));
  const geminiDetail = quotaWaitDetail({ ...geminiWait, reset_at: null });
  assert.ok(geminiDetail.startsWith("Gemini 模型池 · 预计恢复 未知"));
});

test("检查中与手动暂停状态可区分", () => {
  const checking = { ...wait, checking: true };
  assert.equal(quotaWaitLabel(checking), "正在检测额度");
  assert.ok(!quotaWaitDetail(checking).includes("下次检测"));
  assert.equal(quotaWaitLabel(null), "已暂停");
  assert.equal(quotaWaitLabel(), "已暂停");
});

test("模型池额度状态准确区分可用、耗尽、多窗重置与未知", () => {
  const windows = [
    { group: "Gemini Models", used_percent: 100, resets_at: 1800001000, disabled: false },
    { group: "Gemini Models", used_percent: 100, resets_at: 1800005000, disabled: false },
    { group: "Claude and GPT models", used_percent: 12, resets_at: 1800002000, disabled: false },
  ];
  assert.deepEqual(usageGroupQuotaStatus(windows, "Gemini Models"), {
    status: "exhausted",
    resetAt: 1800005000,
  });
  assert.deepEqual(usageGroupQuotaStatus(windows, "Claude and GPT models"), {
    status: "available",
    resetAt: null,
  });
  assert.equal(usageGroupQuotaStatus(windows, "Gemini Models", true), null);
  assert.equal(
    usageGroupQuotaStatus([{ group: "Gemini Models", used: null, remaining: null, reset: null, disabled: false }], "Gemini Models"),
    null,
  );
  assert.deepEqual(
    usageGroupQuotaStatus([
      { group: "Gemini Models", used: 100, reset: null, disabled: false },
      { group: "Gemini Models", used: null, reset: null, disabled: true },
    ], "Gemini Models"),
    { status: "exhausted", resetAt: null },
  );
});

import assert from "node:assert/strict";
import test from "node:test";
import { missingCodexWindows } from "./usageWindows.ts";

test("Codex 无可展示窗口时两项均提示未知原因", () => {
  const expected = ["5 小时窗口：官方未返回该窗口，用量未知。", "周窗口：官方未返回该窗口，用量未知。"];
  assert.deepEqual(missingCodexWindows([]), expected);
  assert.deepEqual(missingCodexWindows([{ window: "其他" }]), expected);
});

test("Codex 只提示缺失的窗口，保留另一项及重置时间", () => {
  const five = { window: "5 小时", used: 5, reset: 1000 };
  const week = { window: "周", used: 0, reset: 2000 };
  assert.deepEqual(missingCodexWindows([five]), ["周窗口：官方未返回该窗口，用量未知。"]);
  assert.deepEqual(missingCodexWindows([week]), ["5 小时窗口：官方未返回该窗口，用量未知。"]);
  assert.deepEqual(missingCodexWindows([week, five]), []);
  assert.deepEqual(five, { window: "5 小时", used: 5, reset: 1000 });
})

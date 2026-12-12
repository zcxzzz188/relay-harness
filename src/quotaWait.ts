import type { PausedTaskState, QuotaWait } from "./types";

export function remainingPausedSteps(paused: PausedTaskState) {
  const steps = paused.task.steps.slice(paused.failed_step_pos);
  if (!paused.quota_wait) return steps;
  const done = new Set(paused.completed_outputs.map(output => output.step_index));
  return steps.filter(step => !done.has(step.index));
}

function localTime(seconds: number) {
  return new Date(seconds * 1000).toLocaleString("zh-CN", { hour12: false });
}

export function quotaWaitLabel(wait?: QuotaWait | null) {
  if (!wait) return "已暂停";
  return wait.checking ? "正在检测额度" : "等待额度重置";
}

export function quotaWaitDetail(wait: QuotaWait) {
  const reset = wait.reset_at ? localTime(wait.reset_at) : "未知";
  const next = wait.checking ? "正在核对官方用量或等待会话空闲" : "下次检测 " + localTime(wait.next_check_at);
  return "账号 " + wait.account + " · 预计重置 " + reset + " · " + next;
}

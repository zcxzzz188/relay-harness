import type { PausedTaskState, QuotaWait } from "./types";

export interface QuotaUsageWindowLike {
  group: string;
  used_percent?: number | null;
  used?: number | null;
  remaining_amount?: number | null;
  remaining?: number | null;
  resets_at?: number | null;
  reset?: number | null;
  disabled: boolean;
}

export interface GroupQuotaStatus {
  status: "available" | "exhausted";
  resetAt: number | null;
}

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
  const subject = wait.pool ? wait.account : "账号 " + wait.account;
  const reset = wait.reset_at ? localTime(wait.reset_at) : "未知";
  const next = wait.checking
    ? "正在核对官方用量或等待会话空闲"
    : "下次检测 " + localTime(wait.next_check_at) + " · 恢复后自动继续";
  return subject + " · 预计恢复 " + reset + " · " + next;
}

export function usageGroupQuotaStatus(
  windows: QuotaUsageWindowLike[] | null | undefined,
  group: string,
  hasError = false,
): GroupQuotaStatus | null {
  if (hasError || !windows?.length) return null;
  const target = group.toLowerCase();
  const active = windows.filter(w => w.group.toLowerCase() === target && !w.disabled);
  if (!active.length) return null;
  let exhausted = false;
  let resetAt: number | null = null;
  let allKnown = true;
  for (const w of active) {
    const used = w.used_percent !== undefined ? w.used_percent : (w.used ?? null);
    const remaining = w.remaining_amount !== undefined ? w.remaining_amount : (w.remaining ?? null);
    const reset = w.resets_at !== undefined ? w.resets_at : (w.reset ?? null);
    const empty = (used !== null && used >= 100) || (remaining !== null && remaining <= 0);
    if (empty) {
      exhausted = true;
      if (reset !== null && (resetAt === null || reset > resetAt)) {
        resetAt = reset;
      }
    } else if (used === null && !(remaining !== null && remaining > 0)) {
      allKnown = false;
    }
  }
  if (exhausted) return { status: "exhausted", resetAt };
  return allKnown ? { status: "available", resetAt: null } : null;
}

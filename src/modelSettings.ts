import type { AgentCapability, AgentKind, AgentModelSelection, SaveModelResult } from "./types";

type Selections = Record<string, AgentModelSelection>;

// Always advance the comparison base, but acknowledge only the submitted edit.
export async function saveModelDraft(
  edited: { current: symbol | null },
  submit: () => Promise<SaveModelResult>,
  updateBase: (revision: string, selections: Selections) => void,
  accept: (result: SaveModelResult) => void,
) {
  const submitted = edited.current;
  const result = await submit();
  if (edited.current !== submitted) {
    const { revision, capabilities, selections } = result.payload;
    updateBase(revision, buildEditableSelections(capabilities, selections));
    return;
  }
  edited.current = null;
  accept(result);
}

export const PROTOCOL_EFFORTS = ["low", "medium", "high", "xhigh", "max", "ultra"] as const;
export function friendlyModel(model: string) {
  return model.trim().replace(/^(?:gpt|gemini)-(?=\d)/i, "").split("-")
    .map(word => word.charAt(0).toUpperCase() + word.slice(1)).join(" ");
}

export function modelRows(models: string[], saved = "", chosen = "") {
  const rows = new Map<string, string>();
  for (const raw of [saved, chosen, ...models]) {
    const value = raw.trim();
    const key = friendlyModel(value).toLowerCase();
    if (key && !rows.has(key)) rows.set(key, value);
  }
  const current: string[] = [], legacy: string[] = [];
  for (const model of rows.values()) {
    const version = /^(gpt|gemini)-(\d+)\b/i.exec(model);
    const old = version && Number(version[2]) < (version[1].toLowerCase() === "gpt" ? 6 : 4);
    (old ? legacy : current).push(model);
  }
  return {current, legacy};
}

export function effortLabel(value: string) {
  const names: Record<string, string> = {
    none: "关闭", low: "低", medium: "中", high: "高", xhigh: "极高", max: "最高", ultra: "极限",
  };
  return names[value] || value || "自动";
}

export type TakeoverQueryStatus = "idle" | "loading" | "ready" | "error";

export function settingsEfforts(cap: AgentCapability, model: string): string[] {
  const name = model.trim();
  const table = cap.model_efforts ?? {};
  // Match the phone editor. A partial table does not grant levels to other models.
  if (Object.keys(table).length === 0 && cap.models.includes(name)) return cap.efforts;
  return Array.isArray(table[name]) ? table[name] : [];
}

export function takeoverLiveModels(cap: AgentCapability | undefined): string[] {
  if (!cap?.queried_live) return [];
  return Array.from(new Set(cap.models.map((m) => m.trim()).filter(Boolean)));
}

export function takeoverLiveEfforts(cap: AgentCapability | undefined, model: string): string[] {
  if (!cap?.queried_live) return [];
  const allowed: readonly string[] = cap.agent === "DeepSeek" ? ["none", ...PROTOCOL_EFFORTS] : PROTOCOL_EFFORTS;
  return settingsEfforts(cap, model).filter((e) => allowed.includes(e));
}

export function pickTakeoverDefaultEffort(cap: AgentCapability | undefined, model: string): string {
  const available = takeoverLiveEfforts(cap, model);
  if (!available.length) return "";
  const preferred = cap?.model_default_efforts?.[model.trim()];
  if (preferred && available.includes(preferred)) return preferred;
  return available.find((e) => e === "medium") || available[0] || "";
}

export function takeoverQueryNotice(
  agentLabel: string,
  cap: AgentCapability | undefined,
  status: TakeoverQueryStatus,
  error: string | null,
): { kind: "info" | "error"; text: string } | null {
  if (status === "loading") {
    return { kind: "info", text: "正在实时查询 GPT 与 Gemini 实际可用模型与推理强度…" };
  }
  if (status === "error") {
    return {
      kind: "error",
      text: `实时查询模型失败：${error || "请检查桌面与网络状态"}。可点击“刷新模型”重试。`,
    };
  }
  if (status === "ready") {
    if (!cap || !cap.queried_live || takeoverLiveModels(cap).length === 0) {
      const reason = cap?.note?.trim();
      return {
        kind: "error",
        text: reason
          ? `未能实时查询到 ${agentLabel} 可用模型：${reason}。请点击“刷新模型”重试。`
          : `未能实时查询到 ${agentLabel} 可用模型，请点击“刷新模型”重试。`,
      };
    }
  }
  return null;
}

export function takeoverOtherAgentsNotice(
  allowedAgents: AgentKind[],
  currentAgent: AgentKind,
  caps: AgentCapability[],
  status: TakeoverQueryStatus,
): string | null {
  if (status !== "ready") return null;
  const missing: string[] = [];
  for (const agent of allowedAgents) {
    if (agent === currentAgent || (agent !== "Gpt" && agent !== "Gemini")) continue;
    const cap = caps.find((c) => c.agent === agent);
    if (!cap || !cap.queried_live || takeoverLiveModels(cap).length === 0) {
      missing.push(agent === "Gpt" ? "GPT" : "Gemini");
    }
  }
  if (!missing.length) return null;
  return `提示：${missing.join("、")} 暂未实时查到可用模型，切换后可查看原因并点击“刷新模型”重试。`;
}

export function buildEditableSelections(caps: AgentCapability[], stored: Selections): Selections {
  const next: Selections = {};
  for (const cap of caps) {
    const existing = stored[cap.name];
    const model = existing?.model?.trim() || cap.models[0] || "";
    const available = settingsEfforts(cap, model);
    let effort = existing?.effort?.trim().toLowerCase() || "";
    if (!effort || (available.length && !available.includes(effort))) {
      effort = available.find((e) => e === "medium" || e === "high") || available[0] || "high";
    }
    next[cap.name] = { model, effort, available_efforts: available,
      ...(existing?.role_defaults && {role_defaults: existing.role_defaults}) };
  }
  return next;
}

// Compare with the form as loaded, so inferred defaults never count as edits.
export function changedModelSelections(caps: AgentCapability[], initial: Selections, draft: Selections): Selections {
  const edits: Selections = {};
  for (const cap of caps) {
    const before = initial[cap.name];
    const after = draft[cap.name];
    if (!after) continue;
    const model = after.model.trim();
    const effort = after.effort.trim();
    const rolesEdited = JSON.stringify(before?.role_defaults) !== JSON.stringify(after.role_defaults);
    if (model === before?.model && effort === before.effort && !rolesEdited) continue;
    edits[cap.name] = { model, effort, available_efforts: settingsEfforts(cap, model),
      ...(rolesEdited && {role_defaults: after.role_defaults}) };
  }
  return edits;
}

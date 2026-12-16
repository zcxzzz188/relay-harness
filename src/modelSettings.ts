import type { AgentCapability, AgentModelSelection } from "./types";

type Selections = Record<string, AgentModelSelection>;

export function settingsEfforts(cap: AgentCapability, model: string): string[] {
  const name = model.trim();
  const table = cap.model_efforts ?? {};
  // Match the phone editor. A partial table does not grant levels to other models.
  if (Object.keys(table).length === 0 && cap.models.includes(name)) return cap.efforts;
  return Array.isArray(table[name]) ? table[name] : [];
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
    next[cap.name] = { model, effort, available_efforts: available };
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
    if (model === before?.model && effort === before.effort) continue;
    edits[cap.name] = { model, effort, available_efforts: settingsEfforts(cap, model) };
  }
  return edits;
}

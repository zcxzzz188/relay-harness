import { useState } from "react";
import { PROTOCOL_EFFORTS, settingsEfforts } from "../modelSettings";
import type { AgentKind, AgentCapability, AgentModelSelection, ModelChoice, RoleChoices, StepRole } from "../types";
import { type Phone } from "./ChatChrome";

export const phoneAgents: AgentKind[] = ["Gpt", "Gemini"];
export type ChatMode = "Serial" | "ReverseSerial" | "Parallel" | "Collab" | "Loop";
export type Overrides = Partial<Record<AgentKind, {model?: string; effort?: string}>>;
const label = (agent: AgentKind) => agent === "Gpt" ? "GPT" : agent;

export function MessageModels({agents, capabilities, defaults, overrides, change, loading, error, reload}: {
  agents: AgentKind[]; capabilities: AgentCapability[]; defaults: Record<string, AgentModelSelection>;
  overrides: Overrides; change: (next: Overrides) => void;
  loading: boolean; error: string | null; reload: () => void;
}) {
  return <>
    <div className="phone-model-caption">模型与推理强度
      <button disabled={loading} onClick={reload}>{loading?"读取中…":"刷新模型"}</button>
    </div>
    {error && <small role="alert">{error}</small>}
    {agents.map(a=>{
      const cap=capabilities.find(c=>c.agent===a);
      if(!cap) return null;
      const saved=defaults[cap.name];
      const model=overrides[a]?.model || saved?.model || cap.models[0] || "";
      const efforts=settingsEfforts(cap,model).filter(e=>["low","medium","high","xhigh","max","ultra"].includes(e));
      const update=(value?: Overrides[AgentKind])=>change({...overrides,[a]:value});
      return <div className="phone-model" key={a}>
        <span>{label(a)}</span>
        <select aria-label={label(a)+" 模型"} value={overrides[a]?.model ?? ""}
          onChange={e=>update(e.target.value ? {model:e.target.value} : undefined)}>
          <option value="">默认 · {saved?.model || "跟随电脑"}</option>
          {Array.from(new Set([model,...cap.models])).filter(Boolean).map(m=><option key={m}>{m}</option>)}
        </select>
        <select aria-label={label(a)+" 推理强度"} value={overrides[a]?.effort || ""} disabled={!efforts.length}
          onChange={e=>update(e.target.value || overrides[a]?.model
            ? {model:overrides[a]?.model,effort:e.target.value || undefined} : undefined)}>
          <option value="">默认</option>
          {efforts.map(e=><option key={e}>{e}</option>)}
        </select>
      </div>;
    })}
  </>;
}

export function GrantHelp({phone, close}: {phone: Phone; close: () => void}) {
  const [state,setState] = useState<"idle"|"checking"|"waiting">("idle");
  async function refresh() {
    setState("checking");
    if (await phone.refresh()) close();
    else setState("waiting");
  }
  return <div className="phone-grant">
    <p>草稿已保留。只需在电脑上授权一次。</p>
    {phone.grantOnDesktop ? <ol>
      <li>在电脑打开 Harness 的「设置 → 手机访问」。</li>
      <li>在「已配对手机」找到这部手机，点「授予任务控制」。</li>
    </ol> : <p>请重新配对，在电脑上勾选「任务控制」并批准。</p>}
    <p role="status">{state==="waiting" ? "暂未读到授权，正在自动重试。" : "授权后回到对话，点发送即可。"}</p>
    <button disabled={state==="checking"} onClick={refresh}>{state==="checking"?"正在刷新…":"已授权，刷新"}</button>
  </div>;
}

const roleNames = { execute:"执行", review:"审查" };

export function RolePicker({role, agents, choice, defaults, capabilities, change, setting=false}: {
  role: StepRole; agents: AgentKind[]; choice: ModelChoice & {agent:AgentKind};
  defaults: Record<string, AgentModelSelection>; capabilities: AgentCapability[];
  change: (choice: RoleChoices[StepRole]) => void; setting?: boolean;
}) {
  const preset = defaults[label(choice.agent)];
  const saved = setting ? null : preset?.role_defaults?.[role];
  const name = roleNames[role];
  const picks = agents.flatMap(agent=>{
    const base = defaults[label(agent)];
    const cap = capabilities.find(c=>c.agent===agent);
    const model = (!setting && base?.role_defaults?.[role]?.model) || base?.model || cap?.models[0];
    const options = [...new Set([...(cap?.models || []), model, choice.agent===agent && choice.model])];
    return [{agent, model:"", text: label(agent) + (model ? " · " + model : "") + "（默认）"},
      ...options.flatMap(m=>m ? [{agent, model:m, text:label(agent)+" · "+m}] : [])];
  });
  return <div className="ag-role-picker">
    <span>{name}</span>
    <select aria-label={name+"模型"} value={picks.findIndex(p=>p.agent===choice.agent && p.model===(choice.model || ""))}
      onChange={e=>{
        const p=picks[Number(e.target.value)];
        change({agent:p.agent,model:p.model || undefined, effort:p.agent===choice.agent ? choice.effort : undefined});
      }}>
      {picks.map((p,i)=><option key={i} value={i}>{p.text}</option>)}
    </select>
    <select aria-label={name+"推理强度"} value={choice.effort || ""}
      onChange={e=>change({...choice,effort:e.target.value || undefined})}>
      <option value="">{saved?.effort ? "默认 · "+saved.effort : "自动"}</option>
      {PROTOCOL_EFFORTS.map(e=><option key={e}>{e}</option>)}
    </select>
  </div>;
}

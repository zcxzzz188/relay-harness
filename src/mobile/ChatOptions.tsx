import { ModelPicker } from "../ui/ModelPicker";
import { Select } from "../ui/primitives";
import { useState } from "react";
import { PROTOCOL_EFFORTS, settingsEfforts } from "../modelSettings";
import type { AgentKind, AgentCapability, AgentModelSelection, ModelChoice, RoleChoices, StepChoice, StepRole } from "../types";
import { Plus, X } from "lucide-react";
import { type Phone } from "./ChatChrome";

export const phoneAgents: AgentKind[] = ["Gpt", "Gemini"];
export type ChatMode = "Parallel" | "Collab" | "Loop" | "Custom";
export type Overrides = Partial<Record<AgentKind, {model?: string; effort?: string}>>;
const label = (agent: AgentKind) => agent === "Gpt" ? "GPT" : agent;

export function CustomSteps({agents, steps, change, capabilities, defaults}: {
  agents: AgentKind[]; steps: StepChoice[]; change: (steps: StepChoice[]) => void;
  capabilities: AgentCapability[]; defaults: Record<string, AgentModelSelection>;
}) {
  return <>
    {steps.map((step, index) => {
      const name = "第 " + (index + 1) + " 步";
      const saved = defaults[label(step.agent)];
      const cap = capabilities.find(c => c.agent === step.agent);
      const update = (next: StepChoice) => change(steps.map((s, i) => i === index ? next : s));
      return <div key={index} role="group" aria-label={name}
        style={{gridColumn:"1 / -1", display:"grid", alignItems:"center", gap:"var(--space-1)",
          gridTemplateColumns:"auto auto minmax(var(--target-size), 1fr) auto",
          borderBottom:"1px solid var(--border-subtle)"}}>
        <span style={{fontVariantNumeric:"tabular-nums"}}>{index + 1}.</span>
        <Select label={name+"成员"} value={step.agent} items={agents.map(a => ({value:a, label:label(a)}))}
          onValueChange={agent => { if (agent) update({agent}); }}/>
        <ModelPicker label={name+"模型"} models={cap?.models ?? []} defaultModel={saved?.model || cap?.models[0] || ""}
          model={step.model ?? ""} effort={step.effort ?? ""} efforts={() => PROTOCOL_EFFORTS}
          onChange={(model,effort) => update({...step, model:model || undefined, effort:effort || undefined})}/>
        <button type="button" aria-label={"删除"+name} title={"删除"+name} disabled={steps.length === 1}
          onClick={() => change(steps.filter((_, i) => i !== index))}><X size={16}/></button>
      </div>;
    })}
    <div className="phone-model-caption">
      <span>每一步都接着上一步做。</span>
      <button type="button" style={{color:"var(--accent)"}} onClick={() => change([...steps, {agent:agents[0]}])}>
        <Plus size={16} aria-hidden/>添加步骤
      </button>
    </div>
  </>;
}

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
      return <div className="phone-model" key={a}>
        <span>{label(a)}</span>
        <ModelPicker label={label(a)+" 模型"} models={cap.models} defaultModel={saved?.model || cap.models[0] || ""}
          defaultEffort={saved?.effort} model={overrides[a]?.model} effort={overrides[a]?.effort}
          efforts={model => settingsEfforts(cap,model).filter(e => PROTOCOL_EFFORTS.some(v => v === e))}
          onChange={(model,effort) => change({...overrides,
            [a]: model || effort ? {model:model || undefined, effort:effort || undefined} : undefined})}/>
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
  const cap = capabilities.find(c => c.agent === choice.agent);
  return <div className="ag-role-picker">
    <span>{name}</span>
    {agents.length > 1 && <Select label={name+"成员"} value={choice.agent}
      items={agents.map(a => ({value:a,label:label(a)}))}
      onValueChange={agent => { if (agent && agent !== choice.agent) change({agent}); }}/>}
    <ModelPicker label={name+"模型"} models={cap?.models ?? []}
      defaultModel={saved?.model || preset?.model || cap?.models[0] || ""}
      defaultEffort={saved?.effort ?? ""} model={choice.model ?? ""} effort={choice.effort ?? ""} efforts={() => PROTOCOL_EFFORTS}
      onChange={(model,effort) => change({agent:choice.agent,model:model || undefined,effort:effort || undefined})}/>
  </div>;
}

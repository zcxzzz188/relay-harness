import { useState } from "react";
import { settingsEfforts } from "../modelSettings";
import type { AgentKind, AgentCapability, AgentModelSelection, DispatchTarget } from "../types";
import { Icon, type Phone } from "./ChatChrome";
import { collaborationSelected } from "./protocol";

export const phoneAgents: AgentKind[] = ["Gpt", "Gemini"];
export type ChatMode = "Serial" | "ReverseSerial" | "Parallel";
export type Overrides = Partial<Record<AgentKind, {model?: string; effort?: string}>>;
const label = (agent: AgentKind) => agent === "Gpt" ? "GPT" : agent;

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

export function ChatOptions({phone, close, allowed, target, mode, select, supported,
  capabilities, defaults, overrides, change, loading, error, reload}: {
  phone: Phone; close: () => void; allowed: AgentKind[];
  target: DispatchTarget | null; mode: ChatMode | null;
  select: (agent: DispatchTarget | null, mode: ChatMode | null) => void;
  supported: boolean; capabilities: AgentCapability[]; defaults: Record<string, AgentModelSelection>;
  overrides: Overrides; change: (next: Overrides) => void;
  loading: boolean; error: string | null; reload: () => void;
}) {
  const both = phoneAgents.every(a=>allowed.includes(a));
  const agents = mode==="ReverseSerial" ? [...phoneAgents].reverse() : mode ? phoneAgents : target==="Auto" ? allowed : target ? [target] : [];
  return <div className="phone-options">
    <div className="phone-sheet-title">
      <strong>{phone.tasks ? "派发设置" : "开启任务控制"}</strong>
      <button aria-label="完成" onClick={close}><Icon name="close"/></button>
    </div>
    {!phone.tasks ? <GrantHelp phone={phone} close={close}/> : <>
      <label>派发给
        <select value={mode ?? target ?? ""} onChange={e=>{
          const value=e.target.value;
          if(value==="Serial" || value==="ReverseSerial" || value==="Parallel") select("Auto",value);
          else select((value||null) as DispatchTarget|null,null);
        }}>
          {!!allowed.length && <option value="Auto">自动选择</option>}
          {allowed.map(a=><option key={a} value={a}>{label(a)}</option>)}
          {supported && both && <>
            <option value="Serial">串行 · GPT → Gemini</option>
            {phone.reverseSerial && <option value="ReverseSerial">串行 · Gemini → GPT</option>}
            <option value="Parallel">并发 · GPT + Gemini</option>
          </>}
          {phone.canAct("message") ? <option value="">仅记录，不派发</option> :
            target===null && <option value="" disabled>仅记录不可用，请重新选择</option>}
        </select>
      </label>
      {supported && both && <div className="phone-mode">
        <span>双人协作</span>
        {(["Serial","Parallel"] as const).map(m=>{
          const active=collaborationSelected(mode,m);
          return <button key={m} aria-pressed={active} onClick={()=>select("Auto",active?null:m)}>{m==="Serial"?"串行":"并发"}</button>;
        })}
      </div>}
      {mode && <small>{mode==="ReverseSerial"?"Gemini 先执行，GPT 接着处理同一要求。":mode==="Serial"?"GPT 先执行，Gemini 接着处理同一要求。":"GPT 和 Gemini 同时执行同一要求。"}</small>}
      {mode==="Serial" && !phone.reverseSerial && <small>当前桌面只支持 GPT 先执行。如需 Gemini 先执行，请在多步骤派发中按顺序添加步骤。</small>}
      {supported && !!agents.length && <>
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
      </>}
      {!supported && <small>当前连接沿用电脑的模型与执行方式。也可在菜单中使用多步骤派发。</small>}
    </>}
  </div>;
}

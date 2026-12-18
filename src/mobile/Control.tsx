import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { messages, type Connection } from "./main";

type Model = {agent:string;model:string;preferred:boolean;efforts:Record<string,string>};
type Catalog = {projects:{id:string;name:string}[];sessions:{id:string;name:string;project:string;allowed:string[]}[];models:Model[]};
type Receipt = {state:string;reason:string;id:string;task:string};
type Line = {agent:string;model:string;effort:string;instruction:string};
export type StepConfig = Partial<Line> & {pending?:boolean;requested?:string;supplement?:boolean};
type Target = {id:string;task:string;status:string;expected?:number;revision?:string;allowed?:string[];original?:StepConfig;actions?:string[]};
type Query = {operation:string;id?:string;key?:string;revision?:string;payload?:string};
const names:Record<string,string> = {Gpt:"GPT",Gemini:"Gemini",DeepSeek:"DeepSeek"};
const verbs:Record<string,string> = {dispatch:"派发",pause:"暂停",resume:"按原配置继续",takeover:"接手"};
const levels=["low","medium","high","xhigh","max","ultra"];
const empty:Line={agent:"Gpt",model:"",effort:"",instruction:""};

function choose(models:Model[],agent:string,model?:string) {
  const options=models.filter(m=>m.agent===agent);
  return options.find(m=>m.model===model) || options.find(m=>m.preferred) || options[0];
}
async function send<T>(query:Query) {
  return invoke<Connection & {page?:{data:T}}>("connection",{action:"tasks",query});
}

export function Control({instance,scope,enabled,target,dispatch,open,refresh,disconnect}:{
  instance:string;scope?:string;enabled:boolean;target?:Target;dispatch:boolean;open:(id:string)=>void;refresh:()=>void;disconnect:(c:Connection)=>void;
}) {
  const storage="operations."+instance+(scope?"."+scope:"");
  const originals=useRef(new Map<string,Query>());
  // A stored target alone does not prove that a queued operation was accepted.
  const [accepted,setAccepted]=useState<string[]>([]);
  const [pending,setPending]=useState<Record<string,string>>(()=>JSON.parse(localStorage.getItem(storage)||"{}"));
  const [missing,setMissing]=useState<string[]>([]);
  const [verb,setVerb]=useState("");
  const [catalog,setCatalog]=useState<Catalog>();
  const [preview,setPreview]=useState<Query>();
  const [info,setInfo]=useState("");
  const [busy,setBusy]=useState(false);
  const lock=useRef(false);
  const [project,setProject]=useState("");
  const [session,setSession]=useState("");
  const [allowed,setAllowed]=useState<string[]>([]);
  const [title,setTitle]=useState("");
  const [requirements,setRequirements]=useState("");
  const [files,setFiles]=useState("");
  const [lines,setLines]=useState<Line[]>([empty]);
  const current=dispatch?"dispatch":verb;
  const existing=catalog?.sessions.find(s=>s.id===session);
  const agents=dispatch?(existing?.allowed||allowed):target?.allowed||[];
  const latest=useRef({open,refresh,disconnect});
  latest.current={open,refresh,disconnect};
  const delay=useRef(0);
  const identity=dispatch?"dispatch":target?.id;
  useEffect(()=>{setPreview(undefined);setVerb("");setLines([empty]);setCatalog(undefined)},[identity]);
  useEffect(()=>{
    if(!enabled){
      setPreview(undefined);
      if(scope){setCatalog(undefined);setInfo("");setAccepted([])}
    }
  },[enabled,scope]);
  function remember(key:string,id?:string){
    const next:Record<string,string>=JSON.parse(localStorage.getItem(storage)||"{}");
    if(id===undefined){delete next[key];originals.current.delete(key)}else next[key]=id;
    setMissing(keys=>keys.filter(k=>k!==key));
    localStorage.setItem(storage,JSON.stringify(next));
    setPending(next);
  }
  function handle(key:string,r:Receipt,submitted:boolean){
    setInfo((r.task?r.task+" · ":"")+r.reason);
    originals.current.delete(key);
    if(scope&&r.state==="rejected"){setCatalog(undefined);setPreview(undefined)}
    if(scope)setAccepted(keys=>r.state==="accepted" ?
      (keys.includes(key)?keys:[...keys,key]) : keys.filter(k=>k!==key));
    if(r.state!=="accepted")remember(key);
    else if(submitted || pending[key]==="")remember(key,r.id);
    if(!submitted && pending[key]==="" && r.id && ["done","accepted"].includes(r.state)){
      setTitle("");setRequirements("");setFiles("");setLines([empty]);
      latest.current.open(r.id);
    }
    if(submitted){
      setPreview(undefined);setVerb("");
      if(r.state==="accepted" || r.state==="done"){
        setTitle("");setRequirements("");setFiles("");setLines([empty]);
        latest.current.open(r.id);
      }
      latest.current.refresh();
    }else if(r.state!=="accepted")latest.current.refresh();
  }
  function error(link:Connection){
    if(["revoked","unpaired","incompatible"].includes(link.state)||scope&&link.state!=="oversize")latest.current.disconnect(link);
    if(link.state==="limited")delay.current=Date.now()+(link.retry_after||60)*1000;
    setInfo(link.state==="oversize"?"内容过长，请缩短后重新确认。":messages[link.state]||"连接失败，请检查桌面状态。");
  }

  useEffect(()=>{
    if(!enabled)return;
    let ended=false, timer:number;
    async function sync(){
      if(ended)return;
      if(!document.hidden&&!lock.current&&Date.now()>=delay.current){
        try{
          for(const key of Object.keys(pending)){
            if(ended||document.hidden||lock.current)return;
            const reply=await send<Receipt>({operation:"receipt",key});
            if(ended||document.hidden)return;
            if(reply.page){
              setMissing(keys=>keys.filter(k=>k!==key));
              handle(key,reply.page.data,false);
            }
            else if(reply.state==="missing"){
              // A delayed POST can still arrive after this lookup. A manual
              // retry for this target must compete under the original key.
              setMissing(keys=>keys.includes(key)?keys:[...keys,key]);
              setInfo(scope&&!originals.current.has(key)?"暂未查到回执。请在桌面核实，原请求内容已不在手机内存中。":"暂未查到回执。请先核对任务。再次确认同一操作将沿用原请求键。");
            }else {
              if(reply.state!=="busy"){
                error(reply);
                if(scope)return;
              }
              break;
            }
          }
          if(!ended&&!document.hidden&&!lock.current&&!catalog&&(dispatch||verb==="takeover")){
            const reply=await send<Catalog>({operation:"catalog"});
            if(ended||document.hidden)return;
            if(reply.page)setCatalog(reply.page.data);
            else if(reply.state!=="busy")error(reply);
          }
        }catch{if(!ended){
          if(scope)error({state:"interrupted",paired:true});
          else setInfo("连接中断，恢复后仅查询回执。");
        }}
      }
      if(!ended) timer=window.setTimeout(sync,Math.max(3000,Object.keys(pending).length*2000));
    }
    void sync();
    return ()=>{ended=true;clearTimeout(timer)};
  },[pending,enabled,catalog,dispatch,verb,storage]);

  const modelFor=(line:Line)=>choose(catalog?.models||[],line.agent,line.model||
    (!dispatch&&line.agent===target?.original?.agent?target.original.model:undefined));
  const waiting=Object.keys(pending).filter(k=>pending[k]===(dispatch?"":target?.id));
  const retryKey=waiting.find(k=>missing.includes(k));
  function review(){
    if(!enabled)return;
    const id=dispatch?"":target?.id||"";
    let body:object;
    if(dispatch){
      if(!project||!agents.length||!title.trim()||!requirements.trim())return setInfo("请选择项目、会话准入并填写标题和要求。");
      const steps=lines.map(line=>({...line,model:modelFor(line)?.model}));
      const invalid=steps.findIndex((s,i)=>!agents.includes(s.agent)||!s.model||!modelFor(lines[i])?.efforts[s.effort]||!s.instruction.trim());
      if(invalid>=0)return setInfo("请检查第 "+(invalid+1)+" 步的准入、模型、档位和指令。");
      body={project,session:session||undefined,allowed:session?undefined:agents,title,requirements,steps,
        files:files.trim()?files.trim().split(/\r?\n/).map(v=>v.trim()):[]};
    }else{
      if(!target?.actions?.includes(current)||!target.revision)return setInfo("任务已变化，请刷新。");
      const line=lines[0];
      if(current==="takeover"&&!agents.includes(line.agent))return setInfo("请选择已准入的接手 Agent。");
      body={batch:id,expected:target.expected,kind:current==="pause"?target.status:undefined,
        ...(current==="takeover"?{agent:line.agent,model:line.model||undefined,effort:line.effort||undefined,extra:line.instruction}: {})};
    }
    setInfo("");
    setPreview({operation:current,id,revision:dispatch?"":target?.revision||"",payload:JSON.stringify(body)});
  }
  async function confirm(){
    if(!preview||blocked||lock.current||document.hidden||Date.now()<delay.current)return;
    if(!dispatch && (preview.id!==target?.id||preview.revision!==target?.revision)){
      setInfo("任务已变化，请重新确认。");setPreview(undefined);return;
    }
    if(scope && retryKey) {
      const prior=originals.current.get(retryKey);
      if(!prior||prior.operation!==preview.operation||prior.id!==preview.id||prior.revision!==preview.revision||prior.payload!==preview.payload){
        setPreview(undefined);setInfo("原请求仍待核实，只能用原内容和修订重试。");return;
      }
    }
    lock.current=true;setBusy(true);
    const key=retryKey||Array.from(crypto.getRandomValues(new Uint8Array(16)),x=>x.toString(16).padStart(2,"0")).join("");
    try{
      if(scope)originals.current.set(key,preview);
      remember(key,preview.id||"");
      const reply=await send<Receipt>({...preview,key});
      if(reply.page)handle(key,reply.page.data,true);
      else if(["busy","forbidden","revoked","limited","oversize","unpaired"].includes(reply.state)||scope&&reply.state==="unauthorized"){
        if(!retryKey)remember(key);
        if(reply.state==="busy")setInfo("正在刷新，本次未提交，请稍后重新确认。");
        else error(reply);
        latest.current.refresh();
      }else if(scope)error(reply);
      else setInfo("未收到回执，将查询桌面，请勿重复提交。");
    }catch{
      if(scope)error({state:"interrupted",paired:true});
      else setInfo("未能确认提交结果，请核对桌面任务。");
    }
    finally{lock.current=false;setBusy(false);setPreview(undefined)}
  }

  const blocked=busy||!enabled||!!(scope&&retryKey&&!originals.current.has(retryKey))||
    (!retryKey&&waiting.length>0&&(dispatch||target?.status!=="queued"||!!scope&&waiting.some(k=>!accepted.includes(k))));
  const update=(i:number,line:Line)=>setLines(lines.map((v,j)=>j===i?line:v));
  const show=dispatch||!!target;
  const label=(v:string)=>v==="resume"&&target?.original?.pending?"继续接手":verbs[v];
  return <section className="control">
    {info&&<div role="status">{info}</div>}
    {Object.keys(pending).length>0&&<p>正在核对 {Object.keys(pending).length} 条回执，不会自动重新提交。</p>}
    {show&&enabled&&!current&&target?.actions?.map(v=><button key={v} disabled={blocked} onClick={()=>{
      setVerb(v);setInfo("");setLines([{...empty,agent:target.original?.agent||target.allowed?.[0]||"Gpt"}]);
    }}>{v==="pause"&&target.status==="quota"?"暂停自动恢复":label(v)}</button>)}
    {target&&enabled&&!target.actions?.length&&["queued","running","paused","quota"].includes(target.status)&&
      <p>此批次当前没有可安全执行的操作，请在桌面核对项目、队列或检查点。</p>}
    {show&&enabled&&current&&<article>
      <h2>{label(current)}{target?" · "+target.task+" 第 "+target.expected+" 步":""}</h2>
      {(dispatch||verb==="takeover")&&!catalog?<p>正在读取可用项目与模型…</p>:<>
        <fieldset disabled={!!preview||busy}>
          {dispatch&&catalog&&<>
            {!catalog.projects.length&&<p>暂无可派发的项目，请在桌面核对项目目录。Harness 自身项目不开放手机派发。</p>}
            <label>项目<select value={project} onChange={e=>{setProject(e.target.value);setSession("");setAllowed([])}}>
              <option value="">选择桌面已有项目</option>
              {catalog.projects.map(p=><option key={p.id} value={p.id}>{p.name}</option>)}
            </select></label>
            <label>会话<select value={session} onChange={e=>setSession(e.target.value)}><option value="">新建会话</option>
              {catalog.sessions.filter(s=>s.project===project).map(s=><option key={s.id} value={s.id}>{s.name} · {s.id.slice(-6)}</option>)}
            </select></label>
            <div>准入{existing?"（沿用会话）":""}</div>
            <div className="choices">{Object.entries(names).map(([a,name])=><label key={a}>
              <input type="checkbox" disabled={!!existing} checked={agents.includes(a)} onChange={e=>setAllowed(e.target.checked?[...allowed,a]:allowed.filter(v=>v!==a))}/>{name}
            </label>)}</div>
            <label>标题<input value={title} maxLength={120} onChange={e=>setTitle(e.target.value)}/></label>
            <label>任务要求<textarea rows={3} value={requirements} onChange={e=>setRequirements(e.target.value)}/></label>
          </>}
          {(dispatch||verb==="takeover")&&catalog&&lines.map((line,i)=>{
            const model=modelFor(line);
            return <div key={i} className="step-edit">
              <strong>{dispatch?"第 "+(i+1)+" 步":"接手配置"}</strong>
              <select aria-label="执行 Agent" value={agents.includes(line.agent)?line.agent:""} onChange={e=>update(i,{...line,agent:e.target.value,model:"",effort:""})}>
                <option value="" disabled>选择 Agent</option>{agents.map(a=><option key={a} value={a}>{names[a]}</option>)}
              </select>
              <select aria-label="模型" value={dispatch?model?.model||"":line.model} onChange={e=>update(i,{...line,model:e.target.value,effort:""})}>
                {!dispatch&&<option value="">沿用原模型或新 Agent 默认值</option>}
                {catalog.models.filter(m=>m.agent===line.agent).map(m=><option key={m.model}>{m.model}</option>)}
              </select>
              <select aria-label="推理档位" value={line.effort} onChange={e=>update(i,{...line,effort:e.target.value})}>
                <option value="">{dispatch?"按本步难度选择推理档位":"沿用原档位或默认值"}</option>
                {levels.filter(e=>model?.efforts[e]).map(e=><option key={e} value={e}>{e}{model?.efforts[e]!==e?" → "+model?.efforts[e]:""}</option>)}
              </select>
              <textarea aria-label="指令" rows={3} placeholder={dispatch?"步骤指令":"补充指令（可选）"} value={line.instruction} onChange={e=>update(i,{...line,instruction:e.target.value})}/>
              {!preview&&lines.length>1&&<button className="back" onClick={()=>setLines(lines.filter((_,j)=>i!==j))}>删除本步</button>}
            </div>
          })}
          {dispatch&&<>
            {!preview&&<button onClick={()=>setLines([...lines,{...empty,agent:agents[0]||"Gpt"}])}>添加串行步骤</button>}
            <label>返回文件（可选）<textarea value={files} rows={2} placeholder="每行一个项目内桌面绝对路径" onChange={e=>setFiles(e.target.value)}/></label>
          </>}
        </fieldset>
        {current==="pause"&&<p>{target?.status==="running"?"当前步骤继续执行。若已是末步，将按实际结果结束。":target?.status==="quota"?"停止自动恢复，保留原步骤。":"停止排队，继续时重新入队。"}</p>}
        {target&&current!=="pause"&&<p>{target.original?.pending?"待接手配置":"原配置"} · {names[target.original?.agent||""]} {target.original?.model} {target.original?.requested&&target.original.requested+" → "}{target.original?.effort}{target.original?.supplement&&" · 含补充指令"}。{target.original?.pending&&current==="takeover"&&"重新接手将替换这份配置和补充指令。"}请先核对已产生的操作，重试可能重复产生影响。</p>}
        {preview?<><p>请核对以上内容，确认后将由桌面执行。</p>
          {dispatch&&<pre>{[title,requirements,...lines.map((l,i)=>(i+1)+". "+names[l.agent]+" · "+modelFor(l)?.model+" · "+l.effort+" → "+modelFor(l)?.efforts[l.effort]+"\n"+l.instruction),files].join("\n")}</pre>}
          <button disabled={blocked} onClick={confirm}>确认{label(current)}</button>
          <button className="back" disabled={busy} onClick={()=>setPreview(undefined)}>返回修改</button></>:
          <button disabled={blocked} onClick={review}>预览{label(current)}</button>}
        {!dispatch&&!busy&&<button className="back" onClick={()=>{setVerb("");setPreview(undefined)}}>取消</button>}
      </>}
    </article>}
  </section>;
}


import { useLayoutEffect, useState, type ReactNode } from "react";
import type { ActiveLoop, ChatMessage, LiveStepRun } from "./types";
import type { TaskAlert } from "./taskAlerts";

type Meta = NonNullable<ChatMessage["turn_meta"]>;
const states = { completed:"已回复", running:"进行中", paused:"已暂停", failed:"失败", stopped:"已停止" };

export function TurnDetails({meta}: {meta: Meta}) {
  const result = meta.review;
  return <div className="ag-turn-details">
    <div>
      {meta.superseded && <span>已作废 · </span>}
      {meta.mode==="Collab" || meta.mode==="Loop" ? meta.role==="review" ? "审查" : "执行" : "并行"}
      {meta.loop_attempt && meta.loop_attempt.phase_attempt_id>1 && " · 第 "+meta.loop_attempt.phase_attempt_id+" 次"}
      {result ? <>
        <strong className={!meta.superseded && result.verdict==="通过" ? "ag-pass" : "ag-revise"}>{result.verdict}</strong>
        {result.independence}
      </> : meta.status && " · "+states[meta.status]}
    </div>
    {result && <div className="ag-review-reason">{result.reason}</div>}
    <details>
      <summary>模型与推理强度</summary>
      <div>请求 {meta.model || "默认"} · {meta.requested}</div>
      <div>映射档位 {meta.mapped || "执行端未提供"}</div>
      <div>实际模型 {meta.reported_model || "执行端未提供"} · 实际档位 {meta.reported_effort || "执行端未提供"}</div>
    </details>
  </div>;
}

type Row = {node:ReactNode; name:string; meta?:Meta; focus:boolean};
type Group = Map<number,Row[]>;

function ParallelRows({group,mobile}: {group:Group; mobile:boolean}) {
  const entries = [...group.entries()].sort(([a],[b])=>a-b);
  const [selected,select] = useState<number>();
  const focus = entries.find(([,rows])=>rows.some(r=>r.focus))?.[0];
  useLayoutEffect(()=>{if (focus!=null) select(focus)},[focus]);
  const current = focus ?? (selected && group.has(selected) ? selected : entries[0][0]);
  return <section className="ag-parallel" aria-label="并行回复">
    {mobile && <div className="ag-branch-tabs" role="group" aria-label="切换并行成员">
      {entries.map(([id,rows])=>{
        const last=rows[rows.length-1];
        const status=last.meta?.status;
        return <button key={id} type="button" aria-pressed={id===current} onClick={()=>select(id)}>
          {last.name}{status && " · "+states[status]}
        </button>;
      })}
    </div>}
    {entries.map(([id,rows])=><div className="ag-branch" key={id} hidden={mobile && id!==current}>
      {rows.map(r=>r.node)}
    </div>)}
  </section>;
}

function LoopRound({rows,current}: {rows:Row[];current:boolean}) {
  const attempt = rows[0].meta!.loop_attempt!;
  const focus = rows.some(row=>row.focus);
  const last = [...rows].reverse().find(row=>!row.meta?.superseded)?.meta;
  const [open, setOpen] = useState(current || focus);
  useLayoutEffect(()=>setOpen(current),[current]);
  useLayoutEffect(()=>{ if (focus) setOpen(true); },[focus]);
  return <details open={open} onToggle={e=>setOpen(e.currentTarget.open)} className="ag-loop-round">
    <summary>第 {attempt.round} / {attempt.max_rounds} 轮
      {last && <> · {last.review?.verdict ?? (last.role==="review"?"审查":"执行") + (last.status ? " · "+states[last.status] : "")}</>}
    </summary>
    {rows.map(row=>row.node)}
  </details>;
}

// A branch keeps its original position even if the other member replies first or changes model.
export function TurnStream({messages,history,runs,live,mobile,jump,loop}: {
  messages: ChatMessage[]; history: ReactNode[]; runs: LiveStepRun[]; live: ReactNode[];
  mobile: boolean; jump: TaskAlert|null; loop?: ActiveLoop;
}) {
  const groups = new Map<string,Group>();
  const rounds = new Map<string, Row[]>();
  const output: ReactNode[] = [];
  const add = (row: Row)=>{
    const meta=row.meta;
    const attempt=meta?.loop_attempt;
    if (attempt && meta.mode==="Loop") {
      const key=attempt.batch_id+"-"+attempt.round;
      let rows=rounds.get(key);
      if (!rows) {
        rows=[];
        rounds.set(key,rows);
        output.push(<LoopRound key={key} rows={rows}
          current={loop?.target.batch===attempt.batch_id && loop.current_round===attempt.round}/>);
      }
      rows.push(row);
      return;
    }
    if (meta?.mode!=="Parallel" || !meta.group) {
      output.push(row.node);
      return;
    }
    let group=groups.get(meta.group);
    if (!group) {
      group = new Map();
      groups.set(meta.group,group);
      output.push(<ParallelRows key={meta.group+"-parallel"} group={group} mobile={mobile}/>);
    }
    const branch = group.get(meta.step) || [];
    branch.push(row);
    group.set(meta.step,branch);
  };
  messages.forEach((m,i)=>add({node:history[i], name:m.sender==="Gpt"?"GPT":m.sender, meta:m.turn_meta,
    focus:jump?.message===m.id}));
  runs.forEach((r,i)=>add({node:live[i], name:r.agent==="Gpt"?"GPT":r.agent, meta:r.turn_meta,
    focus:!!jump?.request && jump.request===r.pending_approval?.request_id}));
  return <>{output}</>;
}

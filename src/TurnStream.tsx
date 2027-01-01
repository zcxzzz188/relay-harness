import { useLayoutEffect, useState, type ReactNode } from "react";
import type { ActiveLoop, ChatMessage, LiveStepRun } from "./types";
import type { TaskAlert } from "./taskAlerts";
import { cleanReply } from "./progress";
import { Collapsible, Tabs } from "./ui/primitives";

type Meta = NonNullable<ChatMessage["turn_meta"]>;
const states = { completed:"已回复", running:"进行中", paused:"已暂停", failed:"失败", stopped:"已停止" };

export function TurnDetails({meta}: {meta: Meta}) {
  const result = meta.review;
  if (!result && !meta.superseded && meta.mode !== "Custom") return null;
  return <div className="ag-turn-details">
    {meta.superseded && <span>已作废</span>}
    {result ? <>
      <span>审查 <strong className={!meta.superseded && result.verdict==="通过" ? "ag-pass" : "ag-revise"}>{result.verdict}</strong></span>
      <div className="ag-review-reason">{cleanReply(result.reason)}</div>
    </> : meta.mode === "Custom" && <span>第 {meta.step} / {meta.total_steps} 步</span>}
  </div>;
}

type Row = {node:ReactNode; name:string; meta?:Meta; focus:boolean};
type Group = Map<number,Row[]>;
type BranchSelection = {
  selectedBranches: Record<string,number>;
  selectBranch: (group: string, step: number) => void;
};

function ParallelRows({group,mobile,groupId,selectedBranches,selectBranch}: BranchSelection & {
  group:Group; mobile:boolean; groupId:string;
}) {
  const entries = [...group.entries()].sort(([a],[b])=>a-b);
  const selected = selectedBranches[groupId];
  const select = (step:number) => selectBranch(groupId, step);
  const focus = entries.find(([,rows])=>rows.some(r=>r.focus))?.[0];
  useLayoutEffect(()=>{if (focus!=null) select(focus)},[focus]);
  const current = focus ?? (selected != null && group.has(selected) ? selected : entries[0][0]);
  const branches = entries.map(([id, rows]) => {
    const last = rows[rows.length - 1];
    const status = last.meta?.status;
    return {
      value: id,
      label: last.name + (status ? " · " + states[status] : ""),
      content: <div className="ag-branch" key={id} onClick={mobile ? undefined : event => {
        if ((event.target as Element).closest(".ag-msg-head,.ag-live-head")) select(id);
      }}>
        {rows.map(row => row.node)}
      </div>,
    };
  });
  return <section className="ag-parallel" aria-label="并行回复">
    {mobile
      ? <Tabs label="切换并行成员" items={branches} value={current}
          onValueChange={value => { if (typeof value === "number") select(value); }} />
      : branches.map(branch => branch.content)}
  </section>;
}

function LoopRound({rows,current}: {rows:Row[];current:boolean}) {
  const attempt = rows[0].meta!.loop_attempt!;
  const focus = rows.some(row=>row.focus);
  const last = [...rows].reverse().find(row=>!row.meta?.superseded)?.meta;
  const [open, setOpen] = useState(current || focus);
  useLayoutEffect(() => setOpen(current || focus), [current]);
  useLayoutEffect(() => { if (focus) setOpen(true); }, [focus]);
  return <Collapsible className="ag-loop-round" open={open || focus} onOpenChange={setOpen}
    trigger={<span>第 {attempt.round} / {attempt.max_rounds} 轮
      {last && <> · {last.review?.verdict ?? (last.role==="review"?"审查":"执行") + (last.status ? " · "+states[last.status] : "")}</>}
    </span>}>
    {rows.map(row => row.node)}
  </Collapsible>;
}

// A branch keeps its original position even if the other member replies first or changes model.
export function TurnStream({messages,history,runs,live,mobile,jump,loop,selectedBranches,selectBranch}: BranchSelection & {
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
      output.push(<ParallelRows key={meta.group+"-parallel"} group={group} mobile={mobile}
        groupId={meta.group} selectedBranches={selectedBranches} selectBranch={selectBranch}/>);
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

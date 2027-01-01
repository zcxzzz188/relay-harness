import { useState } from "react";
import { Check, ChevronDown } from "lucide-react";
import { Dialog, Sheet } from "./primitives";
import { effortLabel, friendlyModel, modelRows, PROTOCOL_EFFORTS } from "../modelSettings";
import "./model-picker.css";

type Props = {
  label: string;
  models: string[];
  model?: string;
  effort?: string;
  defaultModel?: string;
  defaultEffort?: string;
  efforts?: (model: string) => readonly string[];
  mapped?: (model: string, effort: string) => string | undefined;
  onChange: (model: string, effort: string) => void;
  custom?: boolean;
  disabled?: boolean;
  required?: boolean;
};

export function ModelPicker({label, models, model = "", effort = "", defaultModel, defaultEffort,
  efforts, mapped, onChange, custom, disabled, required}: Props) {
  const [open, setOpen] = useState(false);
  const [draft, setDraft] = useState({model, effort});
  const [expanded, setExpanded] = useState(false);
  const [typing, setTyping] = useState(false);
  const selected = model || defaultModel || "";
  const active = draft.model || defaultModel || "";
  const {current, legacy} = modelRows(models, defaultModel, model);
  const levels = [...new Set(efforts?.(active) ?? [])];
  const order: readonly string[] = ["none", ...PROTOCOL_EFFORTS];
  levels.sort((a,b) => order.indexOf(a) - order.indexOf(b));
  const inherited = active === defaultModel ? defaultEffort : "";
  const level = draft.effort || inherited || "";
  const index = levels.indexOf(level);
  const actual = mapped?.(active, level);
  const title = friendlyModel(selected) || (defaultModel !== undefined ? "默认模型" : "选择模型");
  const caption = effortLabel(effort || (selected === defaultModel && defaultEffort) || "");
  const Popup = document.documentElement.hasAttribute("data-mobile") ? Sheet : Dialog;

  function toggle(next: boolean) {
    if (next) {
      setDraft({model, effort});
      setExpanded(legacy.includes(selected) || !current.length);
      setTyping(false);
    }
    setOpen(next);
  }

  function choose(value: string) {
    setTyping(false);
    if (value === active) return;
    const available = efforts?.(value) ?? [];
    const next = required ? (available.includes(draft.effort) ? draft.effort :
      available.find(e => e === "medium" || e === "high") || available[0] || "") : "";
    setDraft({model: value === defaultModel ? "" : value, effort: next});
  }

  function row(value: string) {
    const checked = friendlyModel(value).toLowerCase() === friendlyModel(active).toLowerCase();
    return <button key={value} className="model-option" type="button" aria-pressed={checked}
      onClick={() => choose(value)}>
      {friendlyModel(value)}
      {checked && <Check size={19} strokeWidth={2.4} aria-hidden/>}
    </button>;
  }

  return <Popup title="选择模型" open={open} onOpenChange={toggle} disabled={disabled}
    triggerLabel={[label, title, efforts && caption].filter(Boolean).join(" ")}
    trigger={<><span className="model-title">{title}</span>
      {efforts && <span className="model-level">{caption}</span>}<ChevronDown size={15} aria-hidden/></>}>
    <div className="model-options">
      {current.map(row)}
      {!!legacy.length && <>
        <button className="model-option model-legacy" type="button" aria-expanded={expanded}
          onClick={() => setExpanded(!expanded)}>旧版模型<ChevronDown size={17} aria-hidden/></button>
        {expanded && legacy.map(row)}
      </>}
      {custom && (typing
        ? <input autoFocus aria-label="自定义模型名" value={draft.model} placeholder="输入模型名"
            onChange={e => setDraft({model:e.target.value, effort:""})}/>
        : <button className="model-option model-legacy" type="button" onClick={() => setTyping(true)}>手动输入模型名</button>)}
      {!custom && !current.length && !legacy.length && <p>暂无可用模型，请刷新模型</p>}
    </div>
    {efforts && <div className="model-reasoning">
      <div><strong>推理强度</strong>
        <span>{effortLabel(level)}{actual && actual !== level && " → " + effortLabel(actual)}</span>
        {!required && draft.effort && <button type="button" onClick={() => setDraft({...draft,effort:""})}>自动</button>}
      </div>
      {levels.length > 0 && <div className="model-slider">
        <div className="model-track" aria-hidden>
          <i style={{width: (100 * Math.max(index,0) / Math.max(1, levels.length-1))+"%"}}/>
          {levels.map((e,i) => <span key={e} data-filled={i <= index} data-current={i === index}/>)}
        </div>
        <input type="range" aria-label={label+"推理强度"} min={0} max={Math.max(1,levels.length-1)}
          value={Math.max(index,0)} aria-valuetext={effortLabel(level)}
          onChange={e => setDraft({...draft,effort:levels[Number(e.target.value)] || levels[0]})}
          onClick={e => setDraft({...draft,effort:levels[Number(e.currentTarget.value)] || levels[0]})}/>
        <div className="model-ticks">{levels.map(e =>
          <button type="button" key={e} aria-pressed={e===level}
            onClick={() => setDraft({...draft,effort:e})}>{effortLabel(e)}</button>)}</div>
      </div>}
    </div>}
    <div className="model-actions">
      {defaultModel !== undefined && <button type="button" onClick={() => {
        setDraft({model:"", effort:""}); setTyping(false); setExpanded(legacy.includes(defaultModel));
      }}>恢复默认</button>}
      <button type="button" className="model-done" disabled={disabled || (typing && !draft.model.trim())
        || (defaultModel === undefined && !active.trim()) || (required && !!levels.length && index < 0)}
        onClick={() => {onChange(draft.model.trim(),draft.effort); toggle(false);}}>完成</button>
    </div>
  </Popup>;
}

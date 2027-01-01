import { contextDisplay, type ContextEntry } from "../progress";
import { Popover } from "./primitives";

function ContextRing({entries}: {entries: ContextEntry[]}) {
  return <svg className="ag-context-ring" aria-hidden viewBox="0 0 24 24" fill="none" strokeWidth="3">
    {entries.map(entry => {
      const {percent} = contextDisplay(entry);
      const arc = entries.length === 1 ? "M12 3a9 9 0 1 1 0 18a9 9 0 1 1 0 -18"
        : entry.agent === "Gpt" ? "M11 3.06A9 9 0 0 0 11 20.94" : "M13 3.06A9 9 0 0 1 13 20.94";
      return <g key={entry.agent} data-member={entry.agent}>
        <path d={arc} stroke="var(--border-strong)" />
        {percent != null && <path d={arc} pathLength="100" stroke="currentColor"
          strokeDasharray={Math.min(100,percent)+" 100"} />}
      </g>;
    })}
  </svg>;
}

export function ContextMeter({view, open, onOpenChange}: {
  view: ContextEntry[];
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
}) {
  if (!view.length) return null;
  return <Popover label="上下文用量" above trigger={<ContextRing entries={view} />} open={open} onOpenChange={onOpenChange}>
    {view.map(entry => <div className="ag-usage-line" key={entry.agent}>
      <strong>{entry.agent === "Gpt" ? "GPT" : "Gemini"}</strong><ContextRing entries={[entry]}/>
      <span>{contextDisplay(entry).detail}</span>
    </div>)}
  </Popover>;
}

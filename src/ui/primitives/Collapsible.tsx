import { Collapsible as Base } from "@base-ui/react/collapsible";
import { ChevronRight } from "lucide-react";
import type { ReactNode } from "react";

type CollapsibleProps = Base.Root.Props & { trigger: ReactNode };

export function Collapsible({ trigger, children, ...props }: CollapsibleProps) {
  return (
    <Base.Root {...props}>
      <Base.Trigger className="ui-control ui-fold">
        <ChevronRight size={14} strokeWidth={1.75} aria-hidden />
        {trigger}
      </Base.Trigger>
      <Base.Panel className="ui-fold-panel">{children}</Base.Panel>
    </Base.Root>
  );
}

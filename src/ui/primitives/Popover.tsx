import { Popover as Base } from "@base-ui/react/popover";
import type { ReactNode } from "react";

type PopoverProps = Pick<Base.Root.Props, "open" | "defaultOpen" | "onOpenChange"> & {
  trigger: ReactNode;
  label: string;
  disabled?: boolean;
  above?: boolean;
  children: ReactNode;
};

export function Popover({ trigger, label, disabled, above, children, ...props }: PopoverProps) {
  return (
    <Base.Root {...props}>
      <Base.Trigger className="ui-control" disabled={disabled} aria-label={label}>{trigger}</Base.Trigger>
      <Base.Portal className="ui-portal">
        <Base.Positioner positionMethod="fixed" sideOffset={8} align="start"
          side={above ? "top" : "bottom"} collisionAvoidance={above ? {side:"none", align:"shift"} : undefined}>
          <Base.Popup className="ui-popup ui-popover" aria-label={label}>{children}</Base.Popup>
        </Base.Positioner>
      </Base.Portal>
    </Base.Root>
  );
}

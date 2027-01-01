import { Dialog as Base } from "@base-ui/react/dialog";
import { X } from "lucide-react";
import type { ReactNode } from "react";

export type DialogProps = Pick<Base.Root.Props, "open" | "defaultOpen" | "onOpenChange"> & {
  trigger?: ReactNode;
  triggerLabel?: string;
  disabled?: boolean;
  title: string;
  description?: string;
  children: ReactNode;
};

export function DialogFrame({
  trigger, triggerLabel, disabled, title, description, children, sheet, ...props
}: DialogProps & { sheet?: boolean }) {
  return (
    <Base.Root {...props}>
      {trigger != null && (
        <Base.Trigger className="ui-control" aria-label={triggerLabel} disabled={disabled}>{trigger}</Base.Trigger>
      )}
      <Base.Portal className="ui-portal">
        <Base.Backdrop className="ui-backdrop" />
        <Base.Popup className={sheet ? "ui-popup ui-sheet" : "ui-popup ui-dialog"}>
          <div className="ui-dialog-heading">
            <Base.Title className="ui-dialog-title">{title}</Base.Title>
            <Base.Close className="ui-control ui-close" aria-label="关闭">
              <X size={18} strokeWidth={1.75} aria-hidden />
            </Base.Close>
          </div>
          {description && <Base.Description className="ui-description">{description}</Base.Description>}
          {children}
        </Base.Popup>
      </Base.Portal>
    </Base.Root>
  );
}

export function Dialog(props: DialogProps) {
  return <DialogFrame {...props} />;
}

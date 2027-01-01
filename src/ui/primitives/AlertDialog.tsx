import { AlertDialog as Base } from "@base-ui/react/alert-dialog";
import type { DialogProps } from "./Dialog";

type AlertDialogProps = Omit<DialogProps, "children" | "onOpenChange"> & {
  onOpenChange?: Base.Root.Props["onOpenChange"];
  confirmLabel: string;
  cancelLabel?: string;
  onConfirm: () => void;
};

export function AlertDialog({
  trigger, triggerLabel, disabled, title, description, confirmLabel, cancelLabel = "取消", onConfirm, ...props
}: AlertDialogProps) {
  return (
    <Base.Root {...props}>
      {trigger != null && (
        <Base.Trigger className="ui-control" aria-label={triggerLabel} disabled={disabled}>{trigger}</Base.Trigger>
      )}
      <Base.Portal className="ui-portal">
        <Base.Backdrop className="ui-backdrop" />
        <Base.Popup className="ui-popup ui-dialog">
          <Base.Title className="ui-dialog-title">{title}</Base.Title>
          {description && <Base.Description className="ui-description">{description}</Base.Description>}
          <div className="ui-dialog-actions">
            <Base.Close className="ui-control">{cancelLabel}</Base.Close>
            <Base.Close className="ui-control ui-confirm" onClick={onConfirm}>{confirmLabel}</Base.Close>
          </div>
        </Base.Popup>
      </Base.Portal>
    </Base.Root>
  );
}

import { DialogFrame, type DialogProps } from "./Dialog";

type SheetProps = Omit<DialogProps, "defaultOpen"> & Required<Pick<DialogProps, "open" | "onOpenChange">>;

// The caller owns the open state, including changes initiated by back navigation.
export function Sheet(props: SheetProps) {
  return <DialogFrame {...props} sheet />;
}

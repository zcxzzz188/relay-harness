import { Select as Base } from "@base-ui/react/select";
import { Check, ChevronDown } from "lucide-react";

type SelectProps<T extends string | number> = Omit<Base.Root.Props<T>, "items" | "children" | "multiple"> & {
  label: string;
  items: readonly { value: T; label: string; disabled?: boolean }[];
  placeholder?: string;
};

export function Select<T extends string | number>({ label, items, placeholder, ...props }: SelectProps<T>) {
  return (
    <Base.Root<T> items={items} {...props}>
      <Base.Trigger className="ui-control ui-select" aria-label={label}>
        <Base.Value className="ui-select-value" placeholder={placeholder} />
        <Base.Icon><ChevronDown size={16} strokeWidth={1.75} aria-hidden /></Base.Icon>
      </Base.Trigger>
      <Base.Portal className="ui-portal">
        <Base.Positioner positionMethod="fixed" sideOffset={4} align="start" alignItemWithTrigger={false}>
          <Base.Popup className="ui-popup ui-menu" aria-label={label}>
            {items.map(item => (
              <Base.Item key={item.value} value={item.value} disabled={item.disabled} className="ui-control ui-option">
                <Base.ItemText>{item.label}</Base.ItemText>
                <Base.ItemIndicator><Check size={16} strokeWidth={1.75} aria-hidden /></Base.ItemIndicator>
              </Base.Item>
            ))}
          </Base.Popup>
        </Base.Positioner>
      </Base.Portal>
    </Base.Root>
  );
}

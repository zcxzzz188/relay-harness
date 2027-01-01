import { Tabs as Base } from "@base-ui/react/tabs";
import type { ReactNode } from "react";

type TabsProps = Pick<Base.Root.Props, "value" | "defaultValue" | "onValueChange"> & {
  label: string;
  items: readonly { value: string | number; label: ReactNode; disabled?: boolean; content: ReactNode }[];
};

export function Tabs({ items, label, ...props }: TabsProps) {
  return (
    <Base.Root {...props}>
      <Base.List className="ui-tab-list" aria-label={label}>
        {items.map(item => (
          <Base.Tab key={item.value} value={item.value} disabled={item.disabled} className="ui-control ui-tab">
            {item.label}
          </Base.Tab>
        ))}
      </Base.List>
      {items.map(item => (
        <Base.Panel key={item.value} value={item.value} className="ui-tab-panel">{item.content}</Base.Panel>
      ))}
    </Base.Root>
  );
}

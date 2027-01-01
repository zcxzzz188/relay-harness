import { Switch as Base } from "@base-ui/react/switch";

type SwitchProps = Omit<Base.Root.Props, "children" | "className"> & { label: string };

export function Switch({ label, ...props }: SwitchProps) {
  return (
    <Base.Root aria-label={label} {...props} className="ui-control ui-switch">
      <span className="ui-switch-track">
        <Base.Thumb className="ui-switch-thumb" />
      </span>
    </Base.Root>
  );
}

import { Progress as Base } from "@base-ui/react/progress";

type ProgressProps = Pick<Base.Root.Props, "value" | "min" | "max" | "aria-valuetext"> & { label: string };

export function Progress({ label, ...props }: ProgressProps) {
  return (
    <Base.Root aria-label={label} {...props}>
      <Base.Track className="ui-progress-track">
        <Base.Indicator className="ui-progress-fill" />
      </Base.Track>
    </Base.Root>
  );
}

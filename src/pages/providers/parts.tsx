import { CircleCheck, CircleX, LoaderCircle, TriangleAlert } from "lucide-react";
import { type ReactNode } from "react";
import { type Outcome } from "./helpers";

export function Spinner({ size = 12 }: { size?: number }) {
  return <LoaderCircle className="pv-spin" size={size} aria-hidden="true" />;
}

/** Result of an action, or a warning, shown next to the control it concerns. */
export function OutcomeLine({ outcome, id }: { outcome: Outcome; id?: string }) {
  const Icon = { ok: CircleCheck, warn: TriangleAlert, err: CircleX }[outcome.tone];
  return (
    <div id={id} className={`pv-outcome ${outcome.tone}`} role={outcome.tone === "err" ? "alert" : "status"}>
      <Icon size={13} aria-hidden="true" />
      <div>
        {outcome.text}
        {outcome.docsUrl && (
          <div className="pv-outcome-more">
            Create a suitable key at <span className="pv-url">{outcome.docsUrl}</span>
          </div>
        )}
      </div>
    </div>
  );
}

export function SwitchRow({
  id,
  title,
  detail,
  checked,
  disabled,
  onChange,
}: {
  id: string;
  title: string;
  detail: ReactNode;
  checked: boolean;
  disabled?: boolean;
  onChange: (next: boolean) => void;
}) {
  return (
    <div className="pv-switchrow">
      <div className="pv-grow">
        <div className="pv-strong" id={`${id}-t`}>{title}</div>
        <div className="pv-sub" id={`${id}-d`}>{detail}</div>
      </div>
      <button
        type="button"
        role="switch"
        className="pv-switch"
        aria-checked={checked}
        aria-labelledby={`${id}-t`}
        aria-describedby={`${id}-d`}
        disabled={disabled}
        onClick={() => onChange(!checked)}
      />
    </div>
  );
}

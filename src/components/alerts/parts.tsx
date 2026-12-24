import { OctagonAlert, TriangleAlert } from "lucide-react";
import type { AlertSeverity } from "../../lib/alerts";
import type { Tone } from "./format";
import "./alerts.css";

/** Severity as shape and text; color only repeats it. */
export function SeverityIcon({ severity, size = 15 }: { severity: AlertSeverity; size?: number }) {
  const Icon = severity === "critical" ? OctagonAlert : TriangleAlert;
  return (
    <span className={`al-sev ${severity}`}>
      <Icon size={size} aria-hidden="true" />
      <span className="al-hidden">{severity === "critical" ? "Critical: " : "Warning: "}</span>
    </span>
  );
}

/** Spend against a budget. The figures must also be shown as text next to it. */
export function Meter({
  label,
  valueText,
  percentUsed,
  tone,
  color,
  markerFraction,
}: {
  label: string;
  valueText: string;
  percentUsed: number;
  tone: Tone;
  /** Fill color while spend is below the alert level. */
  color: string;
  /** Where to draw the time marker, 0–1. */
  markerFraction?: number;
}) {
  const value = Math.min(Math.max(percentUsed, 0), 100);
  const fill = tone === "ok" ? color : `var(--mm-${tone})`;
  return (
    <div
      className="al-meter"
      role="meter"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(value)}
      aria-valuetext={valueText}
    >
      <div className="al-meter-track">
        <div style={{ width: `${value}%`, background: fill }} />
      </div>
      {markerFraction !== undefined && (
        <div className="al-meter-mark" style={{ left: `${Math.min(Math.max(markerFraction, 0), 1) * 100}%` }} />
      )}
    </div>
  );
}

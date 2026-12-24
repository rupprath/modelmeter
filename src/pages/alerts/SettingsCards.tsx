import { useState, type ReactNode } from "react";
import { Check } from "lucide-react";
import type { AlertSettings } from "../../lib/alerts";
import type { Patch } from "./useAlertSettings";

/** What became of the latest change to a setting, shown on its row. */
export interface Outcome {
  row: string;
  tone: "ok" | "err";
  text: string;
}

export function Switch({
  checked,
  onChange,
  ...labels
}: {
  checked: boolean;
  onChange: (next: boolean) => void;
  "aria-labelledby": string;
  "aria-describedby"?: string;
}) {
  return (
    <button
      type="button"
      role="switch"
      className="al-switch"
      aria-checked={checked}
      onClick={() => onChange(!checked)}
      {...labels}
    />
  );
}

export function Saved() {
  return <span className="al-saved"><Check size={12} aria-hidden="true" /> Saved</span>;
}

/** A number inside a sentence. Saved on Enter or when leaving the field. */
function NumberField({
  label,
  value,
  min,
  max = 100,
  whole = true,
  describedBy,
  onCommit,
  onInvalid,
}: {
  label: string;
  value: number;
  min: number;
  max?: number;
  whole?: boolean;
  describedBy?: string;
  onCommit: (value: number) => void;
  onInvalid: (message: string) => void;
}) {
  const [draft, setDraft] = useState<string | null>(null);

  const commit = () => {
    if (draft === null) return;
    setDraft(null);
    const next = /^\d*\.?\d+$/.test(draft.trim()) ? Number(draft) : NaN;
    if (next === value) return;
    if (next >= min && next <= max && (!whole || Number.isInteger(next))) onCommit(next);
    else onInvalid(`Not saved: enter a ${whole ? "whole " : ""}number from ${min} to ${max}. Kept at ${value}.`);
  };

  return (
    <input
      className="mm-input"
      inputMode={whole ? "numeric" : "decimal"}
      autoComplete="off"
      aria-label={label}
      aria-describedby={describedBy}
      value={draft ?? String(value)}
      onFocus={(e) => e.target.select()}
      onChange={(e) => setDraft(e.target.value)}
      onBlur={commit}
      onKeyDown={(e) => {
        if (e.key === "Enter") commit();
        else if (e.key === "Escape") setDraft(null);
      }}
    />
  );
}

/** Both times are saved together, once focus leaves the pair. */
function QuietTimes({
  start,
  end,
  describedBy,
  onCommit,
  onInvalid,
}: {
  start: string;
  end: string;
  describedBy?: string;
  onCommit: (start: string, end: string) => void;
  onInvalid: (message: string) => void;
}) {
  const [draft, setDraft] = useState<{ start: string; end: string } | null>(null);
  const shown = draft ?? { start, end };

  const commit = () => {
    if (!draft) return;
    setDraft(null);
    if (!draft.start || !draft.end) onInvalid("Not saved: enter both a start and an end time.");
    else if (draft.start !== start || draft.end !== end) onCommit(draft.start, draft.end);
  };

  const field = (key: "start" | "end", label: string) => (
    <input
      type="time"
      className="mm-input"
      aria-label={label}
      aria-describedby={describedBy}
      value={shown[key]}
      onChange={(e) => setDraft({ ...shown, [key]: e.target.value })}
      onKeyDown={(e) => {
        if (e.key === "Enter") commit();
        else if (e.key === "Escape") setDraft(null);
      }}
    />
  );

  return (
    <span
      className="al-times"
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget)) commit();
      }}
    >
      {field("start", "Quiet hours start")} and {field("end", "Quiet hours end")}
      {shown.end < shown.start && shown.end !== "" && " the next day"}
    </span>
  );
}

function Row({
  id,
  title,
  detail,
  checked,
  outcome,
  onToggle,
}: {
  id: string;
  title: string;
  detail: ReactNode;
  checked: boolean;
  outcome: Outcome | null;
  onToggle: (next: boolean) => void;
}) {
  const mine = outcome?.row === id ? outcome : null;
  return (
    <div className="al-row al-rule">
      <div className="al-grow">
        <h3 className="al-strong" style={{ fontSize: "inherit" }} id={`al-${id}-t`}>{title}</h3>
        <div className="al-rule-detail" id={`al-${id}-d`}>{detail}</div>
        {mine?.tone === "err" && <div className="al-err" id={`al-${id}-err`} role="alert">{mine.text}</div>}
      </div>
      {mine?.tone === "ok" && <Saved />}
      <Switch
        checked={checked}
        onChange={onToggle}
        aria-labelledby={`al-${id}-t`}
        aria-describedby={`al-${id}-d`}
      />
    </div>
  );
}

export function SettingsCards({
  settings: s,
  outcome,
  onChange,
  onInvalid,
}: {
  settings: AlertSettings;
  outcome: Outcome | null;
  /** Saves a change; `what` names it for the confirmation. */
  onChange: (row: string, what: string, patch: Patch) => void;
  onInvalid: (row: string, message: string) => void;
}) {
  const errorId = (row: string) =>
    outcome?.row === row && outcome.tone === "err" ? `al-${row}-err` : undefined;
  const onOff = (on: boolean) => (on ? "on" : "off");

  return (
    <>
      <section className="al-card" aria-labelledby="al-rules-title">
        <h2 id="al-rules-title">Rules</h2>
        <Row
          id="threshold"
          title="Budget threshold"
          detail="When this month’s spend reaches a budget’s alert level. That level is set on each budget, above."
          checked={s.budget_threshold.enabled}
          outcome={outcome}
          onToggle={(enabled) =>
            onChange("threshold", `Budget threshold ${onOff(enabled)}`, (c) => ({ ...c, budget_threshold: { enabled } }))
          }
        />
        <Row
          id="overrun"
          title="Projected overrun"
          detail="When the month-end projection passes a budget, from the 4th of the month on."
          checked={s.projected_overrun.enabled}
          outcome={outcome}
          onToggle={(enabled) =>
            onChange("overrun", `Projected overrun ${onOff(enabled)}`, (c) => ({ ...c, projected_overrun: { enabled } }))
          }
        />
        <Row
          id="spike"
          title="Daily spike"
          detail={
            <>
              When a day costs more than
              <NumberField
                label="Daily spike: times the average"
                value={s.daily_spike.multiplier}
                min={1.1}
                whole={false}
                describedBy={errorId("spike")}
                onCommit={(multiplier) =>
                  onChange("spike", `Daily spike at ${multiplier} times the average`, (c) => ({
                    ...c,
                    daily_spike: { ...c.daily_spike, multiplier },
                  }))
                }
                onInvalid={(m) => onInvalid("spike", m)}
              />
              × the average of the 14 days before it, and at least $1
            </>
          }
          checked={s.daily_spike.enabled}
          outcome={outcome}
          onToggle={(enabled) =>
            onChange("spike", `Daily spike ${onOff(enabled)}`, (c) => ({ ...c, daily_spike: { ...c.daily_spike, enabled } }))
          }
        />
        <Row
          id="plan"
          title="Plan limits"
          detail={
            <>
              When Claude session or weekly usage reaches
              <NumberField
                label="Plan limits: percent used"
                value={s.plan_limits.alert_percent}
                min={1}
                describedBy={errorId("plan")}
                onCommit={(alert_percent) =>
                  onChange("plan", `Plan limits at ${alert_percent}%`, (c) => ({
                    ...c,
                    plan_limits: { ...c.plan_limits, alert_percent },
                  }))
                }
                onInvalid={(m) => onInvalid("plan", m)}
              />
              %
            </>
          }
          checked={s.plan_limits.enabled}
          outcome={outcome}
          onToggle={(enabled) =>
            onChange("plan", `Plan limits ${onOff(enabled)}`, (c) => ({ ...c, plan_limits: { ...c.plan_limits, enabled } }))
          }
        />
        <Row
          id="elevenlabs"
          title="ElevenLabs credits"
          detail={
            <>
              When
              <NumberField
                label="ElevenLabs credits: percent used"
                value={s.elevenlabs_credits.alert_percent}
                min={1}
                describedBy={errorId("elevenlabs")}
                onCommit={(alert_percent) =>
                  onChange("elevenlabs", `ElevenLabs credits at ${alert_percent}%`, (c) => ({
                    ...c,
                    elevenlabs_credits: { ...c.elevenlabs_credits, alert_percent },
                  }))
                }
                onInvalid={(m) => onInvalid("elevenlabs", m)}
              />
              % of the period’s credits are used
            </>
          }
          checked={s.elevenlabs_credits.enabled}
          outcome={outcome}
          onToggle={(enabled) =>
            onChange("elevenlabs", `ElevenLabs credits ${onOff(enabled)}`, (c) => ({
              ...c,
              elevenlabs_credits: { ...c.elevenlabs_credits, enabled },
            }))
          }
        />
        <Row
          id="sync"
          title="Sync failing"
          detail={
            <>
              After
              <NumberField
                label="Sync failing: failed syncs in a row"
                value={s.sync_failing.failures}
                min={1}
                describedBy={errorId("sync")}
                onCommit={(failures) =>
                  onChange("sync", `Sync failing after ${failures}`, (c) => ({
                    ...c,
                    sync_failing: { ...c.sync_failing, failures },
                  }))
                }
                onInvalid={(m) => onInvalid("sync", m)}
              />
              failed syncs in a row for one account over at least 30 minutes, unless paused; one alert for all
              subscriptions if Claude Code itself fails
            </>
          }
          checked={s.sync_failing.enabled}
          outcome={outcome}
          onToggle={(enabled) =>
            onChange("sync", `Sync failing ${onOff(enabled)}`, (c) => ({ ...c, sync_failing: { ...c.sync_failing, enabled } }))
          }
        />
      </section>

      <section className="al-card" aria-labelledby="al-delivery-title">
        <h2 id="al-delivery-title">How you’re told</h2>
        <Row
          id="notifications"
          title="System notification"
          detail="One for each new alert, and again when a snoozed alert returns."
          checked={s.notifications}
          outcome={outcome}
          onToggle={(notifications) =>
            onChange("notifications", `System notification ${onOff(notifications)}`, (c) => ({ ...c, notifications }))
          }
        />
        <Row
          id="tray"
          title="Tray badge"
          detail="Marks the ModelMeter tray icon while any alert is active."
          checked={s.tray_badge}
          outcome={outcome}
          onToggle={(tray_badge) => onChange("tray", `Tray badge ${onOff(tray_badge)}`, (c) => ({ ...c, tray_badge }))}
        />
        <Row
          id="quiet"
          title="Quiet hours"
          detail={
            <>
              Hold notifications between
              <QuietTimes
                start={s.quiet_hours.start}
                end={s.quiet_hours.end}
                describedBy={errorId("quiet")}
                onCommit={(start, end) =>
                  onChange("quiet", `Quiet hours ${start} to ${end}`, (c) => ({
                    ...c,
                    quiet_hours: { ...c.quiet_hours, start, end },
                  }))
                }
                onInvalid={(m) => onInvalid("quiet", m)}
              />
              <div>Notifications held back are sent afterwards if they still apply.</div>
            </>
          }
          checked={s.quiet_hours.enabled}
          outcome={outcome}
          onToggle={(enabled) =>
            onChange("quiet", `Quiet hours ${onOff(enabled)}`, (c) => ({ ...c, quiet_hours: { ...c.quiet_hours, enabled } }))
          }
        />
      </section>
    </>
  );
}

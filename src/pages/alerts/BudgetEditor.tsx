import { useEffect, useId, useRef, useState } from "react";
import { deleteBudget, setBudget, type Budget, type BudgetOverview } from "../../lib/alerts";
import { usd } from "../../components/alerts/format";
import { errorText } from "../providers/helpers";

const DEFAULT_ALERT_PERCENT = 80;
const MAX_LIMIT_USD = 1_000_000_000;

/** Dollars from text such as "350", "$1,250.50"; null if it is not an amount. */
export function parseUsd(text: string): number | null {
  const t = text.trim().replace(/^\$\s*/, "");
  return /^(\d+|\d{1,3}(,\d{3})+)?(\.\d*)?$/.test(t) && /\d/.test(t) ? Number(t.replace(/,/g, "")) : null;
}

function limitProblem(limit: number | null): string | null {
  if (limit === null) return "Enter an amount in dollars, such as 350 or 1,250.50.";
  if (Math.round(limit * 100) < 1) return "Enter a monthly budget greater than $0.";
  if (limit > MAX_LIMIT_USD) return `Enter a budget of at most ${usd(MAX_LIMIT_USD)}.`;
  return null;
}

export function BudgetEditor({
  scope,
  name,
  budget,
  onChanged,
  onClose,
}: {
  scope: number | null;
  name: string;
  budget: Budget | null;
  onChanged: (overview: BudgetOverview, message: string) => void;
  /** Called only while this editor is open: a late reply must not close another one. */
  onClose: () => void;
}) {
  const uid = useId();
  const [limit, setLimit] = useState(budget ? String(budget.limit_usd) : "");
  const [alertAt, setAlertAt] = useState(String(budget?.alert_percent ?? DEFAULT_ALERT_PERCENT));
  const [limitError, setLimitError] = useState<string | null>(null);
  const [alertError, setAlertError] = useState<string | null>(null);
  const [refused, setRefused] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const limitRef = useRef<HTMLInputElement>(null);
  const alertRef = useRef<HTMLInputElement>(null);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  useEffect(() => {
    limitRef.current?.focus();
    limitRef.current?.select();
  }, []);

  const run = async (command: () => Promise<BudgetOverview>, message: string) => {
    if (busy) return;
    setBusy(true);
    setRefused(null);
    try {
      const overview = await command();
      if (mounted.current) onClose();
      onChanged(overview, message);
    } catch (e) {
      setRefused(errorText(e));
      setBusy(false);
    }
  };

  const save = () => {
    const amount = parseUsd(limit);
    const percent = /^\s*\d+\s*%?\s*$/.test(alertAt) ? parseInt(alertAt, 10) : NaN;
    const badLimit = limitProblem(amount);
    const badAlert = percent >= 1 && percent <= 100 ? null : "Enter a whole number from 1 to 100.";
    setLimitError(badLimit);
    setAlertError(badAlert);
    if (badLimit) return limitRef.current?.focus();
    if (badAlert) return alertRef.current?.focus();
    void run(
      () => setBudget(scope, amount!, percent),
      `Budget saved for ${name}: ${usd(amount!)} a month, alert at ${percent}%`,
    );
  };

  return (
    <form
      className="al-editor"
      aria-label={`${budget ? "Edit" : "Add"} budget for ${name}`}
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        save();
      }}
      onKeyDown={(e) => {
        if (e.key === "Escape" && !busy) onClose();
      }}
    >
      <div className="al-fields">
        <div className="al-field">
          <label htmlFor={`${uid}-limit`}>Monthly limit (USD)</label>
          <span className="al-affix pre">
            <span aria-hidden="true">$</span>
            <input
              ref={limitRef}
              id={`${uid}-limit`}
              className="mm-input"
              inputMode="decimal"
              autoComplete="off"
              value={limit}
              aria-invalid={limitError ? true : undefined}
              aria-describedby={limitError ? `${uid}-limit-err` : undefined}
              onChange={(e) => {
                setLimit(e.target.value);
                setLimitError(null);
              }}
            />
          </span>
          {limitError && <div className="al-err" id={`${uid}-limit-err`} role="alert">{limitError}</div>}
        </div>
        <div className="al-field">
          <label htmlFor={`${uid}-alert`}>Alert at (% of the limit)</label>
          <span className="al-affix post">
            <input
              ref={alertRef}
              id={`${uid}-alert`}
              className="mm-input"
              inputMode="numeric"
              autoComplete="off"
              value={alertAt}
              aria-invalid={alertError ? true : undefined}
              aria-describedby={alertError ? `${uid}-alert-err` : undefined}
              onChange={(e) => {
                setAlertAt(e.target.value);
                setAlertError(null);
              }}
            />
            <span aria-hidden="true">%</span>
          </span>
          {alertError && <div className="al-err" id={`${uid}-alert-err`} role="alert">{alertError}</div>}
        </div>
      </div>
      {refused && <div className="al-err al-foot" role="alert">Not saved. {refused}</div>}
      <div className="al-editor-foot">
        {budget && (
          <button
            type="button"
            className="mm-btn ghost al-remove"
            aria-disabled={busy}
            onClick={() => void run(() => deleteBudget(scope), `Budget removed for ${name}`)}
          >
            Remove budget
          </button>
        )}
        <button type="button" className="mm-btn" disabled={busy} onClick={onClose}>Cancel</button>
        <button type="submit" className="mm-btn primary" aria-disabled={busy}>
          {busy ? "Saving…" : "Save budget"}
        </button>
      </div>
    </form>
  );
}

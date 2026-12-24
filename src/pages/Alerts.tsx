import { useEffect, useState } from "react";
import { useLocation } from "react-router-dom";
import { Pause } from "lucide-react";
import type { Provider } from "../lib/types";
import { useAlerts } from "../components/alerts/AlertsContext";
import { useBudgetOverview } from "../components/alerts/useBudgetOverview";
import { AlertsCard } from "./alerts/AlertsCard";
import { BudgetsCard } from "./alerts/BudgetsCard";
import { Saved, SettingsCards, Switch, type Outcome } from "./alerts/SettingsCards";
import { useAlertSettings, type Patch } from "./alerts/useAlertSettings";
import { errorText } from "./providers/helpers";
import "../components/alerts/alerts.css";

function LoadCard({ title, error, onRetry }: { title: string; error: string | null; onRetry: () => void }) {
  return (
    <section className="al-card">
      <h2>{title}</h2>
      {error ? (
        <div className="al-row">
          <span className="al-err al-grow" role="alert">Could not load this. {error}</span>
          <button type="button" className="mm-btn" onClick={onRetry}>Try again</button>
        </div>
      ) : (
        <p className="al-sub">Loading…</p>
      )}
    </section>
  );
}

/** Route element for `/alerts`. */
export function Alerts({ providers }: { providers: Provider[] }) {
  const alerts = useAlerts();
  const budgets = useBudgetOverview();
  const { settings, loadError, load, save } = useAlertSettings(() => void alerts.reload());
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  const [announcement, setAnnouncement] = useState("");
  const location = useLocation();
  // The dashboard's "Set a budget" link opens the overall budget's editor.
  const startEditing = (location.state as { edit?: string } | null)?.edit === "overall" ? "overall" : null;

  // "Saved" is a passing note; an error stays until the next change.
  useEffect(() => {
    if (outcome?.tone !== "ok") return;
    const id = setTimeout(() => setOutcome(null), 5000);
    return () => clearTimeout(id);
  }, [outcome]);

  const change = async (row: string, what: string, patch: Patch) => {
    setOutcome(null);
    try {
      await save(patch);
      setOutcome({ row, tone: "ok", text: "Saved" });
      setAnnouncement(`Saved: ${what}`);
    } catch (e) {
      setOutcome({ row, tone: "err", text: `Not saved, so the previous setting was kept. ${errorText(e)}` });
    }
  };

  const list = alerts.data;
  const paused = settings?.paused ?? list?.paused ?? false;
  const active = list?.active.length ?? 0;
  const pauseOutcome = outcome?.row === "pause" ? outcome : null;

  return (
    <div className="sv-feed al-page">
      <header className="al-head">
        <div className="al-grow">
          <h1>Alerts</h1>
          <div className="al-sub">
            {paused ? "Paused" : "Checked after every sync"}
            {list && ` · ${active} ${paused ? "still open" : "active"}`}
          </div>
        </div>
        {settings && (
          <div className="al-pause">
            {pauseOutcome?.tone === "ok" && <Saved />}
            <span id="al-pause-label">Pause all alerts</span>
            <Switch
              checked={settings.paused}
              onChange={(next) =>
                void change("pause", next ? "all alerts paused" : "alerts resumed", (c) => ({ ...c, paused: next }))
              }
              aria-labelledby="al-pause-label"
            />
          </div>
        )}
      </header>
      {pauseOutcome?.tone === "err" && <div className="al-err" role="alert">{pauseOutcome.text}</div>}
      {paused && (
        <div className="al-paused-note">
          <Pause size={14} aria-hidden="true" />
          <div>
            <div className="al-strong">Alerts are paused</div>
            Nothing new is raised and no notifications are sent.
            {active > 0 && " Alerts that were already open stay listed and still clear on their own."}
          </div>
        </div>
      )}

      {list ? (
        <AlertsCard list={list} overview={budgets.data} providers={providers} announce={setAnnouncement} />
      ) : (
        <LoadCard title="Active now" error={alerts.error} onRetry={() => void alerts.reload()} />
      )}

      {budgets.data ? (
        <BudgetsCard
          overview={budgets.data}
          startEditing={startEditing}
          onChanged={(overview, message) => {
            budgets.apply(overview);
            setAnnouncement(message);
            void alerts.reload();
          }}
        />
      ) : (
        <LoadCard title="Monthly budgets" error={budgets.error} onRetry={() => void budgets.reload()} />
      )}

      {settings ? (
        <SettingsCards
          settings={settings}
          outcome={outcome}
          onChange={(row, what, patch) => void change(row, what, patch)}
          onInvalid={(row, text) => setOutcome({ row, tone: "err", text })}
        />
      ) : (
        <LoadCard title="Rules" error={loadError} onRetry={load} />
      )}

      <div className="al-hidden" role="status" aria-live="polite">{announcement}</div>
    </div>
  );
}

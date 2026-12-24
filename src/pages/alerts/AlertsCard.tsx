import { useLayoutEffect, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { BellOff, ChevronRight, CircleCheck } from "lucide-react";
import { dismissAlert, snoozeAlert, type Alert, type AlertList, type BudgetOverview } from "../../lib/alerts";
import type { Provider } from "../../lib/types";
import { dayAndTime, passesText } from "../../components/alerts/format";
import { SeverityIcon } from "../../components/alerts/parts";
import { useAlerts } from "../../components/alerts/AlertsContext";
import { errorText } from "../providers/helpers";

/** Where an alert leads, if a screen of the app shows what it is about. */
function alertTarget(alert: Alert, providers: Provider[]): string | null {
  if (alert.data.rule === "sync_failing") return "/providers";
  const provider = providers.find((p) => p.id === alert.provider_id);
  if (!provider || provider.provider_type === "claude_code" || provider.provider_type === "elevenlabs") {
    return null;
  }
  return `/provider/${provider.id}`;
}

/** True statement for when nothing is active. */
function emptyState(list: AlertList, overview: BudgetOverview | null): { ok: boolean; text: string } {
  if (list.paused) return { ok: false, text: "No open alerts. New ones are not raised while alerts are paused." };
  const budgeted = overview ? [overview.overall, ...overview.providers].filter((s) => s.budget) : [];
  if (budgeted.some((s) => s.over_alert_threshold || s.projected_over_budget)) {
    return { ok: false, text: "No active alerts, but a budget below is past its alert level or projected to go over." };
  }
  if (list.snoozed.length > 0) return { ok: false, text: "No active alerts. Snoozed ones return if they still apply." };
  if (budgeted.length > 0) return { ok: true, text: "No alerts. You’re within every budget." };
  return overview
    ? { ok: true, text: "No alerts. No budget is set yet; add one below to be warned before you spend more than you planned." }
    : { ok: true, text: "No active alerts." };
}

export function AlertsCard({
  list,
  overview,
  providers,
  announce,
}: {
  list: AlertList;
  overview: BudgetOverview | null;
  providers: Provider[];
  announce: (text: string) => void;
}) {
  const { apply, reload } = useAlerts();
  const [busy, setBusy] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const focusNext = useRef<string | null>(null);

  useLayoutEffect(() => {
    if (!focusNext.current) return;
    const el = document.getElementById(focusNext.current);
    focusNext.current = null;
    el?.focus();
  });

  const act = async (alert: Alert, action: "snooze" | "dismiss") => {
    if (busy !== null) return;
    setBusy(alert.id);
    setError(null);
    try {
      const next = await (action === "snooze" ? snoozeAlert(alert.id) : dismissAlert(alert.id));
      // The row disappears: keep keyboard users in the list.
      if (document.activeElement?.id === `al-${action}-${alert.id}`) {
        const at = list.active.findIndex((a) => a.id === alert.id);
        const nearby = [...list.active.slice(at + 1), ...list.active.slice(0, at).reverse()];
        const neighbor = nearby.find((a) => next.active.some((n) => n.id === a.id));
        focusNext.current = neighbor ? `al-${action}-${neighbor.id}` : "al-active-title";
      }
      apply(next);
      const until = next.snoozed.find((a) => a.id === alert.id)?.snoozed_until;
      announce(
        action === "dismiss"
          ? `Dismissed: ${alert.title}`
          : `Snoozed${until ? ` until ${dayAndTime(until)}` : ""}: ${alert.title}`,
      );
    } catch (e) {
      setError(errorText(e));
      void reload();
    } finally {
      setBusy(null);
    }
  };

  const empty = emptyState(list, overview);
  const EmptyIcon = empty.ok ? CircleCheck : BellOff;

  return (
    <section className="al-card" aria-labelledby="al-active-title">
      <h2 id="al-active-title" tabIndex={-1}>Active now</h2>
      {error && <div className="al-err" role="alert">{error}</div>}

      {list.active.length === 0 ? (
        <div className="al-empty">
          <EmptyIcon className={empty.ok ? "ok" : undefined} size={15} aria-hidden="true" />
          <span>{empty.text}</span>
        </div>
      ) : (
        <>
          <ul className="al-list" aria-labelledby="al-active-title">
            {list.active.map((alert) => {
              const to = alertTarget(alert, providers);
              const passes = passesText(alert);
              return (
                <li key={alert.id}>
                  <div className="al-row al-alert">
                    <SeverityIcon severity={alert.severity} />
                    <div className="al-grow">
                      <div className="al-strong">
                        {alert.severity === "critical" && (
                          <span className="al-chip" aria-hidden="true">Critical</span>
                        )}
                        {to ? (
                          <Link className="al-title-link" to={to}>
                            {alert.title}
                            <ChevronRight size={13} aria-hidden="true" />
                          </Link>
                        ) : (
                          alert.title
                        )}
                      </div>
                      <div className="al-sub">
                        Raised {dayAndTime(alert.raised_at)} · {alert.detail}
                        {passes && ` ${passes}`}
                      </div>
                    </div>
                    <div className="al-alert-actions">
                      <button
                        type="button"
                        id={`al-snooze-${alert.id}`}
                        className="mm-btn"
                        aria-label={`Snooze 24h: ${alert.title}`}
                        aria-disabled={busy !== null}
                        onClick={() => void act(alert, "snooze")}
                      >
                        Snooze 24h
                      </button>
                      <button
                        type="button"
                        id={`al-dismiss-${alert.id}`}
                        className="mm-btn ghost"
                        aria-label={`Dismiss: ${alert.title}`}
                        aria-disabled={busy !== null}
                        onClick={() => void act(alert, "dismiss")}
                      >
                        Dismiss
                      </button>
                    </div>
                  </div>
                </li>
              );
            })}
          </ul>
          <p className="al-sub al-foot">
            A dismissed alert stays hidden for the rest of that month, day, reset window or run of failed syncs.
          </p>
        </>
      )}

      {list.snoozed.length > 0 && (
        <details className="al-more">
          <summary>Snoozed ({list.snoozed.length})</summary>
          <ul>
            {list.snoozed.map((a) => (
              <li key={a.id}>
                {a.title}
                {a.snoozed_until !== null && (
                  <div className="al-sub">Returns {dayAndTime(a.snoozed_until)} if it still applies</div>
                )}
              </li>
            ))}
          </ul>
        </details>
      )}
      {list.recent.length > 0 && (
        <details className="al-more">
          <summary>Recently closed ({list.recent.length})</summary>
          <ul>
            {list.recent.map((a) => {
              const dismissed = a.state === "dismissed";
              const at = dismissed ? a.dismissed_at : a.resolved_at;
              return (
                <li key={a.id}>
                  {a.title}
                  <div className="al-sub">
                    {dismissed ? "Dismissed" : "Resolved"}
                    {at !== null && ` ${dayAndTime(at)}`}
                  </div>
                </li>
              );
            })}
          </ul>
        </details>
      )}
    </section>
  );
}

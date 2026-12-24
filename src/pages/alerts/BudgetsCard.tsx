import { Fragment, useLayoutEffect, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { Pencil, Plus, TriangleAlert } from "lucide-react";
import type { BudgetOverview, BudgetStatus, ProviderBudgetStatus } from "../../lib/alerts";
import { Money } from "../../components/ui/Money";
import {
  accountName,
  lastDay,
  monthName,
  noProjectionText,
  percent,
  projectionMeaning,
  usageTone,
  usd,
  usdEstimate,
  utcDay,
} from "../../components/alerts/format";
import { Meter } from "../../components/alerts/parts";
import { BudgetEditor } from "./BudgetEditor";

type Scope = "overall" | number;

export function BudgetsCard({
  overview,
  onChanged,
  startEditing,
}: {
  overview: BudgetOverview;
  onChanged: (overview: BudgetOverview, message: string) => void;
  /** Scope whose editor is open when the page opens. */
  startEditing: Scope | null;
}) {
  const [editing, setEditing] = useState<Scope | null>(startEditing);
  const focusNext = useRef<string | null>(null);

  useLayoutEffect(() => {
    if (!focusNext.current) return;
    const el = document.getElementById(focusNext.current);
    focusNext.current = null;
    el?.focus();
  });

  const close = (scope: Scope) => {
    focusNext.current = `al-budget-${scope}`;
    setEditing(null);
  };

  const { overall, providers } = overview;
  const month = monthName(overview.month_start, "short");

  const row = (scope: Scope, name: string, status: BudgetStatus, account?: ProviderBudgetStatus) => {
    const { budget, projected_usd: projected } = status;
    const meaning = projectionMeaning(status);
    const tone = usageTone(status);
    const used = percent(status.percent_used ?? 0);
    const open = editing === scope;
    return (
      <Fragment key={scope}>
        <tr>
          <th scope="row">
            <div className="al-account">
              {account && (
                <span className={`mm-prov-mark ${account.provider_type}`} aria-hidden="true">
                  {account.provider_type[0]?.toUpperCase()}
                </span>
              )}
              <div className="al-grow">
                <div className="al-account-name">{name}</div>
                {account && !account.include_in_totals && <div className="al-sub">Not in the overall budget</div>}
              </div>
            </div>
          </th>
          <td>
            <button
              type="button"
              id={`al-budget-${scope}`}
              className="mm-btn al-pill"
              aria-expanded={open}
              aria-label={budget ? `${usd(budget.limit_usd)}, edit budget for ${name}` : `Add budget for ${name}`}
              onClick={() => (open ? close(scope) : setEditing(scope))}
            >
              {budget ? (
                <>{usd(budget.limit_usd)} <Pencil size={11} aria-hidden="true" /></>
              ) : (
                <><Plus size={11} aria-hidden="true" /> Add budget</>
              )}
            </button>
            {budget && <div className="al-sub">alert at {budget.alert_percent}%</div>}
          </td>
          <td className="al-num">
            <Money value={status.spent_usd} />
            {budget && (
              <>
                <div className="al-cellmeter">
                  <Meter
                    label={`${name}: budget used`}
                    valueText={`${used} of ${usd(budget.limit_usd)}`}
                    percentUsed={status.percent_used ?? 0}
                    tone={tone}
                    color="var(--al-primary)"
                  />
                </div>
                <div className={`al-sub al-tone al-used ${tone}`}>
                  {tone !== "ok" && <TriangleAlert size={11} aria-hidden="true" />}
                  {status.over_budget ? `${used} · ${usd(status.spent_usd - budget.limit_usd)} over` : `${used} used`}
                </div>
              </>
            )}
          </td>
          <td className="al-num">
            {projected === null ? (
              <span className="al-sub">{noProjectionText(status, overview.as_of)}</span>
            ) : (
              <>
                <div className={meaning ? `al-tone ${meaning.tone}` : undefined}>{usdEstimate(projected)}</div>
                {meaning && (
                  <div className="al-sub">
                    {meaning.text}
                    {status.passes_budget_on !== null && `, passes the budget around ${utcDay(status.passes_budget_on)}`}
                  </div>
                )}
              </>
            )}
          </td>
        </tr>
        {open && (
          <tr className="al-edit-row">
            <td colSpan={4}>
              <BudgetEditor
                scope={scope === "overall" ? null : scope}
                name={name}
                budget={budget}
                onClose={() => close(scope)}
                onChanged={onChanged}
              />
            </td>
          </tr>
        )}
      </Fragment>
    );
  };

  return (
    <section className="al-card" aria-labelledby="al-budgets-title">
      <h2 id="al-budgets-title">Monthly budgets</h2>
      <p className="al-sub">
        Soft limits. ModelMeter only warns you; it can’t stop spending at the provider. Months run on UTC time.
      </p>
      {providers.length === 0 && !overall.budget ? (
        <div className="al-empty">
          <span>
            Budgets need an account that reports its cost in dollars.{" "}
            <Link className="al-link" to="/providers">Add a provider</Link>
          </span>
        </div>
      ) : (
        <>
          <table className="al-table" aria-labelledby="al-budgets-title">
            <colgroup>
              <col className="name" />
              <col className="budget" />
              <col className="spent" />
              <col />
            </colgroup>
            <thead>
              <tr>
                <th scope="col">Provider</th>
                <th scope="col">Budget</th>
                <th scope="col" className="al-num">Spent in {month}</th>
                <th scope="col" className="al-num">Projected <span className="al-nowrap">{lastDay(overview)}</span></th>
              </tr>
            </thead>
            <tbody>
              {row("overall", "All API providers", overall)}
              {providers.map((p) => row(p.provider_id, accountName(p), p, p))}
            </tbody>
          </table>
          <p className="al-sub al-foot">
            The “All API providers” budget counts only accounts with “Count in totals and budgets” on. Change that on
            the <Link className="al-link" to="/providers">Providers page</Link>.
          </p>
        </>
      )}
    </section>
  );
}

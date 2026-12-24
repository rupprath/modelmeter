import type { BudgetOverview, BudgetStatus } from "../../lib/alerts";
import { Money } from "../ui/Money";
import {
  lastDay,
  monthName,
  noProjectionText,
  percent,
  projectionMeaning,
  usageTone,
  usd,
  usdEstimate,
} from "./format";
import { Meter } from "./parts";

/** Budget block of a dashboard card. Renders nothing for a scope without a budget. */
export function BudgetMeter({
  overview,
  status,
  scope,
  color,
  labelSuffix = "",
}: {
  overview: BudgetOverview;
  status: BudgetStatus;
  /** Whose budget this is, for screen readers. */
  scope: string;
  color: string;
  labelSuffix?: string;
}) {
  if (!status.budget) return null;
  const month = monthName(overview.month_start, "long");
  const limit = usd(status.budget.limit_usd);
  const used = percent(status.percent_used ?? 0);
  const meaning = projectionMeaning(status);

  return (
    <div className="al-budget">
      <div className="al-spread">
        <span className="sv-stat-label">{month} budget{labelSuffix}</span>
        <span className="al-budget-used">
          <Money value={status.spent_usd} /> of {limit} · {used}
        </span>
      </div>
      <Meter
        label={`${scope}: ${month} budget`}
        valueText={`${usd(status.spent_usd)} of ${limit} spent, ${used}`}
        percentUsed={status.percent_used ?? 0}
        tone={usageTone(status)}
        color={color}
        markerFraction={overview.month_fraction_elapsed}
      />
      <div className="al-spread al-sub">
        <span>Marker: {Math.round(overview.month_fraction_elapsed * 100)}% of {month} gone</span>
        {status.projected_usd !== null && meaning ? (
          <span className={`al-tone ${meaning.tone}`}>
            Projected {usdEstimate(status.projected_usd)} by {lastDay(overview)} · {meaning.text}
          </span>
        ) : (
          <span>{noProjectionText(status, overview.as_of)}</span>
        )}
      </div>
    </div>
  );
}

// Text for budgets and alerts. Amounts and percentages are rounded the same
// way as in the alert texts the backend writes, so the two never disagree.

import type { Alert, BudgetOverview, BudgetStatus } from "../../lib/alerts";

const DAY = 86400;

/** "$1,234" for whole dollars, "$1,234.50" otherwise. */
export function usd(amount: number): string {
  const digits = Math.round(amount * 100) % 100 === 0 ? 0 : 2;
  return new Intl.NumberFormat(undefined, {
    style: "currency",
    currency: "USD",
    minimumFractionDigits: digits,
    maximumFractionDigits: digits,
  }).format(amount);
}

/** Like `usd`, without false precision: whole dollars from $10 up. */
export function usdEstimate(amount: number): string {
  return usd(Math.abs(amount) >= 10 ? Math.round(amount) : amount);
}

/** Whole percent. Never rounds up to 100% before 100% is reached. */
export function percent(value: number): string {
  const whole = Math.round(value);
  return `${value < 100 ? Math.min(whole, 99) : whole}%`;
}

/** Name of the UTC month `ts` is in. */
export function monthName(ts: number, style: "long" | "short"): string {
  return new Date(ts * 1000).toLocaleDateString(undefined, { month: style, timeZone: "UTC" });
}

/** "Dec 27", for UTC day boundaries. */
export function utcDay(ts: number): string {
  return new Date(ts * 1000).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    timeZone: "UTC",
  });
}

/** "Dec 31": the last day of the overview's month. */
export const lastDay = (o: BudgetOverview): string => utcDay(o.month_end - 1);

/** An instant in local time: "today 9:14 AM", "yesterday 9:14 AM", "Dec 19, 9:14 AM". */
export function dayAndTime(ts: number): string {
  const date = new Date(ts * 1000);
  const time = date.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
  const midnight = (d: Date) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const days = Math.round((midnight(date) - midnight(new Date())) / (DAY * 1000));
  if (days === 0) return `today ${time}`;
  if (days === -1) return `yesterday ${time}`;
  if (days === 1) return `tomorrow ${time}`;
  const day = date.toLocaleDateString(undefined, { month: "short", day: "numeric" });
  return `${day}, ${time}`;
}

/** "OpenAI · Work": unambiguous when several accounts share a name. */
export const accountName = (p: { display_name: string; account_label: string | null }): string =>
  p.account_label ? `${p.display_name} · ${p.account_label}` : p.display_name;

/** The day a budget is expected to run out, which the alert's own text leaves out. */
export function passesText({ data }: Alert): string | null {
  const day = "passes_budget_on" in data ? data.passes_budget_on : null;
  return day === null ? null : `On pace to pass the budget around ${utcDay(day)}.`;
}

export type Tone = "ok" | "warn" | "err";

/** Where spend stands now, for the colour of a meter. */
export function usageTone(s: BudgetStatus): Tone {
  if (s.over_budget || (s.percent_used ?? 0) >= 100) return "err";
  return s.over_alert_threshold ? "warn" : "ok";
}

/** Why there is no projection. */
export function noProjectionText(s: BudgetStatus, asOf: number): string {
  return s.data_through !== null && asOf - s.data_through > 3 * DAY
    ? "No recent sync to project from"
    : "Not enough data yet to project";
}

/** What the projection means for the budget. Null without a budget or projection. */
export function projectionMeaning(s: BudgetStatus): { tone: Tone; text: string } | null {
  if (!s.budget || s.projected_usd === null) return null;
  return s.projected_over_budget
    ? { tone: "warn", text: `${usdEstimate(s.projected_usd - s.budget.limit_usd)} over` }
    : { tone: "ok", text: "within budget" };
}

// Formatting and series helpers for the provider detail screen.

import type { DetailGranularity, DetailMetric, ModelDetail } from "../../lib/types";

export const DAY = 86400;

/** Most models drawn with their own colour; the rest are folded into one. */
export const MAX_CHART_MODELS = 5;

export const METRIC_LABEL: Record<DetailMetric, string> = {
  cost: "Cost",
  tokens: "Tokens",
  requests: "Requests",
};

const fixed = (value: number, digits: number) =>
  new Intl.NumberFormat(undefined, {
    minimumFractionDigits: digits,
    maximumFractionDigits: digits,
  }).format(value);

export function formatCount(value: number): string {
  return new Intl.NumberFormat(undefined, { maximumFractionDigits: 0 }).format(value);
}

/** Compact token count: 1.20B, 60.6M, 12.8K, 950. */
export function formatTokens(value: number): string {
  if (value >= 999_950_000) return `${fixed(value / 1e9, 2)}B`;
  if (value >= 999_950) return `${fixed(value / 1e6, 1)}M`;
  if (value >= 1_000) return `${fixed(value / 1e3, value >= 100_000 ? 0 : 1)}K`;
  return formatCount(value);
}

export function formatMoney(value: number): string {
  return new Intl.NumberFormat(undefined, {
    style: "currency",
    currency: "USD",
    minimumFractionDigits: 2,
    maximumFractionDigits: 2,
  }).format(value);
}

export function formatMetric(metric: DetailMetric, value: number): string {
  if (metric === "cost") return formatMoney(value);
  if (metric === "tokens") return `${formatTokens(value)} tokens`;
  return `${formatCount(value)} requests`;
}

/** A day bucket is a UTC day, so it is named by its UTC date. */
export function formatUtcDay(ts: number): string {
  return new Date(ts * 1000).toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    timeZone: "UTC",
  });
}

/** An instant, in the user's own time zone. */
export function formatLocalTime(ts: number): string {
  const date = new Date(ts * 1000);
  return date.toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "numeric",
    ...(date.getMinutes() !== 0 ? { minute: "2-digit" as const } : {}),
  });
}

export function formatBucket(ts: number, granularity: DetailGranularity): string {
  return granularity === "day" ? formatUtcDay(ts) : formatLocalTime(ts);
}

export function formatMonthYear(ts: number): string {
  return new Date(ts * 1000).toLocaleDateString(undefined, {
    month: "short",
    year: "numeric",
    timeZone: "UTC",
  });
}

export function modelLabel(model: string): string {
  return model === "" ? "Unattributed usage" : model;
}

export interface ChartSeries {
  key: string;
  label: string;
  /** CSS colour. */
  color: string;
  values: number[];
}

export const OTHER_COLOR = "var(--pd-other)";
const slotColor = (slot: number) => `var(--pd-s${slot})`;

function metricValues(m: ModelDetail, metric: DetailMetric): number[] {
  if (metric === "cost") return m.series.cost_usd;
  if (metric === "tokens") return m.series.tokens;
  return m.series.requests;
}

const sum = (values: number[]) => values.reduce((s, v) => s + v, 0);

/**
 * The stacked series for one metric (largest first, the rest folded into one),
 * plus the colour of every model so the table and the chart agree.
 *
 * A model among the first few in `models` (cost order) keeps the same colour
 * across metrics; a model that only ranks highly on another metric takes a
 * free colour.
 */
export function buildChart(
  models: ModelDetail[],
  metric: DetailMetric,
): { series: ChartSeries[]; colors: Map<string, string> } {
  const ranked = models
    .map((m, index) => ({ m, index, values: metricValues(m, metric) }))
    .map((r) => ({ ...r, total: sum(r.values) }))
    .filter((r) => r.total > 0)
    .sort((a, b) => b.total - a.total || a.index - b.index);
  const top = ranked.slice(0, MAX_CHART_MODELS);
  const rest = ranked.slice(MAX_CHART_MODELS);

  const slots = new Map<string, number>();
  const taken = new Set<number>();
  const give = (model: string, slot: number) => {
    slots.set(model, slot);
    taken.add(slot);
  };
  for (const r of top) if (r.index < MAX_CHART_MODELS) give(r.m.model, r.index);
  for (const r of top) {
    if (slots.has(r.m.model)) continue;
    let slot = 0;
    while (taken.has(slot)) slot++;
    give(r.m.model, slot);
  }
  const shown = new Set(ranked.map((r) => r.m.model));
  models.slice(0, MAX_CHART_MODELS).forEach((m, index) => {
    if (!shown.has(m.model) && !taken.has(index)) give(m.model, index);
  });

  const colors = new Map<string, string>();
  for (const m of models) {
    const slot = slots.get(m.model);
    colors.set(m.model, slot === undefined ? OTHER_COLOR : slotColor(slot));
  }

  const series: ChartSeries[] = top.map((r) => ({
    key: `model:${r.m.model}`,
    label: modelLabel(r.m.model),
    color: colors.get(r.m.model) ?? OTHER_COLOR,
    values: r.values,
  }));
  if (rest.length > 0) {
    series.push({
      key: "rest",
      label: `${rest.length} other model${rest.length === 1 ? "" : "s"}`,
      color: OTHER_COLOR,
      values: rest[0].values.map((_, i) => rest.reduce((s, r) => s + r.values[i], 0)),
    });
  }
  return { series, colors };
}

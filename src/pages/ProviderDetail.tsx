import { useEffect, useState, type ReactNode } from "react";
import { Navigate, useNavigate, useParams } from "react-router-dom";
import { ChevronLeft, RefreshCw } from "lucide-react";

import type {
  DetailGranularity,
  DetailMetric,
  Provider,
  ProviderDetail as Detail,
  SyncStatus,
} from "../lib/types";
import {
  getProviderDetail,
  getSyncStatus,
  onProviderSyncComplete,
  triggerSyncProvider,
} from "../lib/tauri";
import { relativeTime, timeUntil } from "../lib/time";
import { isRunning, isWaitingToRetry, SYNC_POLL_MS } from "./providers/helpers";
import { Money } from "../components/ui/Money";
import { StackedBars } from "../components/detail/StackedBars";
import { Figure, ModelTable } from "../components/detail/ModelTable";
import {
  buildChart,
  DAY,
  formatCount,
  formatLocalTime,
  formatMonthYear,
  formatTokens,
  formatUtcDay,
  METRIC_LABEL,
} from "../components/detail/format";
import "./ProviderDetail.css";

type Period = 7 | 14 | 30 | 90;
const PERIODS: Period[] = [7, 14, 30, 90];
const METRICS: DetailMetric[] = ["cost", "tokens", "requests"];

interface Props {
  providers: Provider[];
  syncStatus: SyncStatus | null;
}

/** Route element for `/provider/:id`. */
export function ProviderDetail({ providers, syncStatus }: Props) {
  const { id } = useParams();
  const provider = providers.find((p) => String(p.id) === id);
  if (!provider) return <Navigate to="/" replace />;
  return <DetailScreen key={provider.id} provider={provider} syncStatus={syncStatus} />;
}

function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  const message = (e as { message?: unknown } | null)?.message;
  return typeof message === "string" ? message : "Unknown error";
}

/** `period` whole UTC days ending with today, so hourly and daily totals agree. */
function rangeFor(period: Period): { since: number; until: number } {
  const until = (Math.floor(Date.now() / 1000 / DAY) + 1) * DAY;
  return { since: until - period * DAY, until };
}

// ── Data ──────────────────────────────────────────────────────────────────

function useDetail(providerId: number, period: Period, granularity: DetailGranularity) {
  const [data, setData] = useState<Detail | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [reloadKey, setReloadKey] = useState(0);

  useEffect(() => {
    let stale = false;
    const { since, until } = rangeFor(period);
    setLoading(true);
    setError(null);
    getProviderDetail(providerId, since, until, granularity)
      .then((d) => {
        if (stale) return;
        setData(d);
        setLoading(false);
      })
      .catch((e) => {
        if (stale) return;
        setError(errorText(e));
        setLoading(false);
      });
    return () => {
      stale = true;
    };
  }, [providerId, period, granularity, reloadKey]);

  return { data, error, loading, reload: () => setReloadKey((k) => k + 1) };
}

/** Sync state for one provider, and the action that starts a sync. */
function useProviderSync(provider: Provider, syncStatus: SyncStatus | null, onSynced: () => void) {
  const [status, setStatus] = useState(syncStatus);
  const [requested, setRequested] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => setStatus(syncStatus), [syncStatus]);

  useEffect(() => {
    let gone = false;
    const refresh = () =>
      getSyncStatus()
        .then((s) => {
          if (!gone && s) setStatus(s);
        })
        .catch(() => {});
    refresh();
    const unlisten = onProviderSyncComplete((event) => {
      if (event.provider_id === provider.id) {
        setRequested(false);
        setError(null);
        onSynced();
      }
      refresh();
    });
    return () => {
      gone = true;
      unlisten.then((fn) => fn()).catch(() => {});
    };
  }, [provider.id]); // eslint-disable-line react-hooks/exhaustive-deps

  const pausedReason = status?.paused
    ? "Syncing is paused for all providers"
    : provider.sync_paused
      ? "Syncing is paused for this provider"
      : null;
  const running = requested || isRunning(status, provider.id);
  const waiting = !running && !provider.sync_paused && isWaitingToRetry(status, provider.id);

  // No event says that a sync has begun to wait for its retry, or is retrying.
  const follow = waiting || isRunning(status, provider.id);
  useEffect(() => {
    if (!follow) return;
    let gone = false;
    const timer = setInterval(() => {
      getSyncStatus()
        .then((s) => {
          if (!gone && s) setStatus(s);
        })
        .catch(() => {});
    }, SYNC_POLL_MS);
    return () => {
      gone = true;
      clearInterval(timer);
    };
  }, [follow]);

  const start = () => {
    if (pausedReason || running) return;
    setRequested(true);
    setError(null);
    triggerSyncProvider(provider.id)
      .then(async () => {
        // From here on the sync state tells more than the request does. If it
        // cannot be read, the completion event ends the request.
        const s = await getSyncStatus().catch(() => null);
        if (!s) return;
        setStatus(s);
        setRequested(false);
      })
      .catch((e) => {
        setRequested(false);
        setError(errorText(e));
      });
  };

  return { status, running, waiting, pausedReason, error, start };
}

// ── Pieces ────────────────────────────────────────────────────────────────

function Segmented<T extends string | number>({
  label,
  options,
  value,
  onChange,
}: {
  label: string;
  options: { value: T; label: string; disabledReason?: string }[];
  value: T;
  onChange: (v: T) => void;
}) {
  return (
    <div className="sv-period-tabs" role="group" aria-label={label}>
      {options.map((o) => (
        <button
          key={o.value}
          type="button"
          className={`sv-period-tab${o.value === value ? " active" : ""}`}
          aria-pressed={o.value === value}
          aria-disabled={o.disabledReason ? true : undefined}
          title={o.disabledReason}
          onClick={() => {
            if (!o.disabledReason) onChange(o.value);
          }}
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}

function Stat({ label, title, children }: { label: string; title?: string; children: ReactNode }) {
  return (
    <div className="pd-stat" title={title}>
      <div className="pd-label">{label}</div>
      <div className="pd-value">{children}</div>
    </div>
  );
}

function ChangeStat({ data }: { data: Detail }) {
  const current = data.totals.cost_usd;
  const prior = data.prior.cost_usd;
  if (current === null || !prior) return null;
  const change = (current - prior) / prior;
  const rounded = Math.round(change * 100);
  const partial = data.earliest_data_at !== null && data.earliest_data_at > data.prior.since;
  const tone = rounded > 0 ? " pd-up" : rounded < 0 ? " pd-down" : "";
  return (
    <Stat
      label={`vs. prior ${Math.round(data.days)} days`}
      title={partial ? "Stored history does not cover the whole prior period" : undefined}
    >
      <span className={`pd-change${tone}`}>
        {new Intl.NumberFormat(undefined, {
          style: "percent",
          maximumFractionDigits: 0,
          signDisplay: "exceptZero",
        }).format(change)}
      </span>
      {partial && <span className="pd-partial"> partial history</span>}
    </Stat>
  );
}

function Stats({ data, providerType }: { data: Detail; providerType: string }) {
  const { totals } = data;
  return (
    <section className="pd-card pd-stats" aria-label="Summary">
      <div className="pd-stat">
        <div className="pd-label">Spend, last {Math.round(data.days)} days</div>
        <div className="pd-big">
          {totals.cost_usd === null ? <Figure value={null} format={formatCount} /> : <Money value={totals.cost_usd} />}
        </div>
      </div>
      <Stat label="Avg / day">
        {data.avg_cost_per_day_usd === null
          ? <Figure value={null} format={formatCount} />
          : <Money value={data.avg_cost_per_day_usd} />}
      </Stat>
      <Stat label="Requests">
        <Figure value={totals.requests} format={formatCount} />
      </Stat>
      <Stat
        label="Input tokens"
        title={providerType === "anthropic" ? "Uncached input only; cache reads and writes are not included" : undefined}
      >
        <Figure value={totals.input_tokens} format={formatTokens} />
      </Stat>
      <Stat label="Output tokens">
        <Figure value={totals.output_tokens} format={formatTokens} />
      </Stat>
      <ChangeStat data={data} />
    </section>
  );
}

function hourlyNote(data: Detail): string | null {
  const missing = data.available_metrics.filter((m) => !data.hourly_metrics.includes(m));
  if (missing.length === 0) return null;
  return missing
    .map((m) =>
      m === "cost"
        ? "Cost is reported per day, so it can't be shown hourly."
        : `${METRIC_LABEL[m]} are reported per day, so they can't be shown hourly.`,
    )
    .join(" ");
}

function ChartAndTable({
  data,
  granularity,
  onGranularity,
  metricChoice,
  onMetric,
}: {
  data: Detail;
  granularity: DetailGranularity;
  onGranularity: (g: DetailGranularity) => void;
  metricChoice: DetailMetric;
  onMetric: (m: DetailMetric) => void;
}) {
  const hourly = granularity === "hour";
  const allowed = (m: DetailMetric) =>
    data.available_metrics.includes(m) && (!hourly || data.hourly_metrics.includes(m));
  const metric = allowed(metricChoice) ? metricChoice : METRICS.find(allowed) ?? "cost";
  const { series, colors } = buildChart(data.models, metric);
  const note = hourly ? hourlyNote(data) : null;
  const noun = metric === "cost" ? "spend" : metric;
  const title = `${data.granularity === "hour" ? "Hourly" : "Daily"} ${noun} by model`;
  const peak = Math.max(
    0,
    ...data.buckets.map((_, i) => series.reduce((s, x) => s + Math.max(x.values[i], 0), 0)),
  );
  const unit = data.granularity === "hour" ? "hour" : "day";

  return (
    <>
      <section className="pd-card" aria-labelledby="pd-chart-title">
        <div className="pd-card-head">
          <h2 id="pd-chart-title" className="pd-title">{title}</h2>
          <div className="pd-controls">
            <Segmented
              label="Metric"
              value={metric}
              onChange={onMetric}
              options={METRICS.filter((m) => data.available_metrics.includes(m)).map((m) => ({
                value: m,
                label: METRIC_LABEL[m],
                disabledReason:
                  hourly && !data.hourly_metrics.includes(m)
                    ? `${METRIC_LABEL[m]} ${m === "cost" ? "is" : "are"} only reported per day`
                    : undefined,
              }))}
            />
            {data.hourly_metrics.length > 0 && (
              <Segmented<DetailGranularity>
                label="Bar width"
                value={granularity}
                onChange={onGranularity}
                options={[
                  { value: "day", label: "Daily" },
                  { value: "hour", label: "Hourly" },
                ]}
              />
            )}
          </div>
        </div>
        {note && <p className="pd-note">{note}</p>}

        {series.length === 0 ? (
          <div className="pd-chart-empty">
            No {data.granularity === "hour" ? "hourly " : ""}{metric} data in this period.
          </div>
        ) : (
          <>
            <StackedBars
              buckets={data.buckets}
              series={series}
              metric={metric}
              granularity={data.granularity}
              label={title}
            />
            <div className="pd-legend-row">
              <ul className="pd-legend" aria-label="Legend">
                {series.map((s) => (
                  <li key={s.key}>
                    <span className="pd-swatch" style={{ background: s.color }} aria-hidden="true" />
                    {s.label}
                  </li>
                ))}
              </ul>
              <span className="pd-peak">
                Peak {unit}{" "}
                {metric === "cost" ? <Money value={peak} /> : metric === "tokens" ? formatTokens(peak) : formatCount(peak)}
              </span>
            </div>
          </>
        )}
      </section>

      <section className="pd-card" aria-labelledby="pd-by-model">
        <h2 id="pd-by-model" className="pd-title">By model</h2>
        <ModelTable models={data.models} totals={data.totals} colors={colors} />
      </section>
    </>
  );
}

function SyncCard({
  provider,
  data,
  status,
  waiting,
}: {
  provider: Provider;
  data: Detail | null;
  status: SyncStatus | null;
  /** A sync is about to be retried. */
  waiting: boolean;
}) {
  const attempted = provider.last_sync_attempted_at;
  const failed = provider.last_sync_status === "failed";

  let next = "–";
  if (waiting) next = "retrying shortly";
  else if (status?.paused) next = "paused";
  else if (provider.sync_paused) next = "paused for this provider";
  else if (status?.next_sync_at != null) {
    next = status.next_sync_at * 1000 <= Date.now() ? "due now" : `in ${timeUntil(status.next_sync_at)}`;
  }

  const costThrough = data?.cost_data_through ?? null;
  const usageThrough = data?.usage_data_through ?? null;
  const earliest = data?.earliest_data_at ?? null;

  return (
    <section className="pd-card" aria-labelledby="pd-sync-title">
      <h2 id="pd-sync-title" className="pd-title">Sync</h2>
      <div className="pd-sync-grid">
        <Stat label="Last sync">
          {attempted === null ? (
            "never"
          ) : (
            <span className={failed ? "pd-failed" : provider.last_sync_status === "ok" ? "pd-ok" : undefined}>
              {relativeTime(attempted)}
              {provider.last_sync_status === "never" ? "" : failed ? " · Failed" : " · OK"}
            </span>
          )}
        </Stat>
        <Stat label="Next sync">{next}</Stat>
        <Stat label="Cost data through">
          {costThrough === null
            ? "–"
            : costThrough % DAY === 0
              ? `${formatUtcDay(costThrough - 1)} (UTC day)`
              : formatLocalTime(costThrough)}
        </Stat>
        <Stat label="Usage data through">{usageThrough === null ? "–" : formatLocalTime(usageThrough)}</Stat>
        <Stat label="History kept">{earliest === null ? "–" : `since ${formatMonthYear(earliest)}`}</Stat>
      </div>
      {failed && provider.last_error_message && (
        <p className="pd-sync-error">{provider.last_error_message}</p>
      )}
    </section>
  );
}

function Skeleton() {
  return (
    <div role="status" aria-label="Loading usage">
      {[68, 232, 196].map((height) => (
        <div key={height} className="pd-card pd-skeleton" style={{ height }} />
      ))}
    </div>
  );
}

// ── Screen ────────────────────────────────────────────────────────────────

function DetailScreen({ provider, syncStatus }: { provider: Provider; syncStatus: SyncStatus | null }) {
  const navigate = useNavigate();
  const [period, setPeriod] = useState<Period>(30);
  const [granularity, setGranularity] = useState<DetailGranularity>("day");
  const [metricChoice, setMetricChoice] = useState<DetailMetric>("cost");
  const { data, error, loading, reload } = useDetail(provider.id, period, granularity);
  const sync = useProviderSync(provider, syncStatus, reload);

  // Keep relative times ("synced 2m ago") current.
  const [, setTick] = useState(0);
  useEffect(() => {
    const timer = setInterval(() => setTick((t) => t + 1), 60_000);
    return () => clearInterval(timer);
  }, []);

  // Data for the previous selection stays up (dimmed) while the next loads,
  // but is not shown as the answer to a selection that failed.
  const matches = data !== null && Math.round(data.days) === period && data.granularity === granularity;
  const shown = data !== null && (!error || matches) ? data : null;

  const keyName = provider.provider_type === "openai" || provider.provider_type === "anthropic" ? "Admin key" : "Key";
  const syncedAt = provider.last_sync_succeeded_at;
  const failed = provider.last_sync_status === "failed";

  const syncButton = (label: string) => (
    <button
      type="button"
      className="mm-btn pd-sync-btn"
      onClick={sync.start}
      aria-disabled={sync.pausedReason || sync.running ? true : undefined}
      title={sync.pausedReason ?? `Sync ${provider.display_name} now`}
    >
      <RefreshCw size={12} aria-hidden="true" className={sync.running ? "pd-spin" : undefined} />
      {sync.running ? "Syncing…" : label}
    </button>
  );

  return (
    <div className="sv-feed pd-root">
      <header className="pd-header">
        <button type="button" className="mm-btn ghost pd-back" onClick={() => navigate("/")}>
          <ChevronLeft size={14} aria-hidden="true" />
          Overview
        </button>
        <span className={`mm-prov-mark pd-mark ${provider.provider_type}`} aria-hidden="true">
          {provider.provider_type[0]?.toUpperCase() ?? "?"}
        </span>
        <div className="pd-heading">
          <h1>{provider.display_name}</h1>
          <div className="pd-sub">
            {provider.account_label && <span>{provider.account_label} · </span>}
            {provider.key_hint && <span>{keyName} ••••{provider.key_hint} · </span>}
            <span className={`pd-dot ${failed ? "err" : syncedAt && !sync.waiting ? "ok" : "none"}`} aria-hidden="true" />
            {failed && "last sync failed · "}
            {syncedAt ? `synced ${relativeTime(syncedAt)}` : "never synced"}
          </div>
        </div>
        <div className="pd-actions">
          <Segmented
            label="Period"
            value={period}
            onChange={setPeriod}
            options={PERIODS.map((p) => ({ value: p, label: `${p}d` }))}
          />
          {syncButton("Sync")}
        </div>
      </header>

      {sync.pausedReason && <p className="pd-banner">{sync.pausedReason}.</p>}
      {sync.waiting && (
        <p className="pd-banner" role="status">
          Temporary problem, retrying shortly.{!sync.pausedReason && " You can also sync now."}
        </p>
      )}
      {sync.error && (
        <p className="pd-banner err" role="alert">
          Couldn't start a sync. {sync.error}
        </p>
      )}

      {error && (
        <div className="pd-card pd-error" role="alert">
          <div>
            <div className="pd-title">Couldn't load usage for this provider.</div>
            <div className="pd-error-detail">{error}</div>
          </div>
          <button type="button" className="mm-btn" onClick={reload}>
            Retry
          </button>
        </div>
      )}

      {shown === null ? (
        !error && <Skeleton />
      ) : (
        <div className={loading ? "pd-content pd-busy" : "pd-content"} aria-busy={loading}>
          {shown.models.length === 0 ? (
            <section className="pd-card pd-empty">
              <div className="pd-title">No usage data for the last {Math.round(shown.days)} days</div>
              <p>Sync to fetch this provider's usage, or choose a longer period.</p>
              {syncButton("Sync now")}
            </section>
          ) : (
            <>
              <Stats data={shown} providerType={provider.provider_type} />
              <ChartAndTable
                data={shown}
                granularity={granularity}
                onGranularity={setGranularity}
                metricChoice={metricChoice}
                onMetric={setMetricChoice}
              />
            </>
          )}
        </div>
      )}

      <SyncCard provider={provider} data={shown} status={sync.status} waiting={sync.waiting} />
    </div>
  );
}

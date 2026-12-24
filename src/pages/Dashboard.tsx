import { useEffect, useMemo, useState } from "react";
import { Link, useNavigate } from "react-router-dom";
import { KeyRound } from "lucide-react";
import { type Provider, type SyncStatus, type Balance, type ElevenLabsState } from "../lib/types";
import { getLatestBalance, getProviderDetail, getElevenLabsState } from "../lib/tauri";
import { relativeTime } from "../lib/time";
import { Money } from "../components/ui/Money";
import { DailyBars } from "../components/ui/DailyBars";
import { type BudgetOverview } from "../lib/alerts";
import { AlertBanner } from "../components/alerts/AlertBanner";
import { BudgetMeter } from "../components/alerts/BudgetMeter";
import { useBudgetOverview } from "../components/alerts/useBudgetOverview";
import { SubscriptionsSection } from "../components/subscriptions/SubscriptionsSection";
import { errorText } from "./providers/helpers";
import "./ProviderDetail.css";

// ── Types ─────────────────────────────────────────────────────────────────

type Period = 7 | 14 | 30 | 90;

interface ProviderData {
  provider: Provider;
  daily: number[];   // oldest → newest, one per UTC day, length = max period (90)
  balance: number | null;
  error: string | null; // set when the spend could not be loaded; `daily` is then empty
}

// Integer formatter shared by the ElevenLabs card's credit readouts.
// Defined once at module scope so the formatter object is reused across renders.
const CREDIT_INT_FORMAT = new Intl.NumberFormat();

// ── Helpers ───────────────────────────────────────────────────────────────

function nowSec() {
  return Math.floor(Date.now() / 1000);
}

function syncStatusOf(provider: Provider): "ok" | "warn" | "failed" | "paused" {
  if (provider.sync_paused) return "paused";
  if (provider.last_sync_status === "ok") return "ok";
  if (provider.last_sync_status === "failed") return "failed";
  return "warn";
}

// ── Sub-components ────────────────────────────────────────────────────────

/** Tells accounts of the same provider apart. */
function AccountLabel({ provider }: { provider: Provider }) {
  return provider.account_label ? <span className="cs-account"> · {provider.account_label}</span> : null;
}

function PeriodTabs({ period, onChange }: { period: Period; onChange: (p: Period) => void }) {
  const options: Period[] = [7, 14, 30, 90];
  return (
    <div className="sv-period-tabs">
      {options.map((p) => (
        <button
          key={p}
          className={`sv-period-tab${p === period ? " active" : ""}`}
          onClick={() => onChange(p)}
        >
          {p}d
        </button>
      ))}
    </div>
  );
}

function SyncStatusPill({ provider }: { provider: Provider }) {
  const status = syncStatusOf(provider);
  const color =
    status === "paused" ? "var(--mm-text-3)" :
    status === "ok" ? "var(--mm-ok)" :
    status === "warn" ? "var(--mm-warn)" :
    "var(--mm-err)";
  const label = status === "paused" ? "paused" : status === "ok" ? "synced" : status === "warn" ? "stale" : "failed";
  return (
    <div className="sv-status">
      <span className="dot" style={{ background: color }} />
      {label}
    </div>
  );
}

function AggregateCard({
  series,
  period,
  budgets,
  counted,
  failed,
}: {
  series: number[];
  period: Period;
  budgets: BudgetOverview | null;
  counted: number; // providers included in totals
  failed: number;  // how many of those could not be loaded
}) {
  const data = series.slice(-period);
  const total = data.reduce((s, v) => s + v, 0);
  const allFailed = failed > 0 && failed === counted;

  return (
    <div className="sv-agg">
      <div className="sv-agg-head">
        <div>
          <div className="sv-agg-title">All API Providers</div>
          <div className="sv-agg-sub">total daily spend</div>
        </div>
        {!allFailed && (
          <div className="sv-head-totals">
            <div className="sv-totals-amount">
              <Money value={total} />
            </div>
            <div className="sv-totals-period">{period}d total</div>
          </div>
        )}
      </div>
      {allFailed ? (
        <div style={{ fontSize: 10.5, color: "var(--mm-warn)", marginTop: 6 }}>
          Could not load spend for any provider.
        </div>
      ) : (
        <DailyBars data={data} color="var(--mm-text)" height={90} />
      )}
      {!allFailed && failed > 0 && (
        <div style={{ fontSize: 10.5, color: "var(--mm-warn)", marginTop: 6 }}>
          Not including {failed} provider{failed !== 1 ? "s" : ""} whose spend could not be loaded.
        </div>
      )}
      {budgets?.overall.budget && (
        <BudgetMeter
          overview={budgets}
          status={budgets.overall}
          scope="All API providers"
          color="var(--mm-accent)"
          labelSuffix=" · overall"
        />
      )}
      {budgets && !budgets.overall.budget && (
        <div className="al-set-budget">
          <Link className="al-link" to="/alerts" state={{ edit: "overall" }}>Set a budget</Link>
        </div>
      )}
    </div>
  );
}

function ProviderCard({
  pd,
  period,
  budgets,
  onOpen,
}: {
  pd: ProviderData;
  period: Period;
  budgets: BudgetOverview | null;
  onOpen: () => void;
}) {
  const { provider, daily, balance, error } = pd;
  const short = provider.provider_type[0]?.toUpperCase() ?? "?";
  const data = daily.slice(-period);
  const total = data.reduce((s, v) => s + v, 0);
  const avgDay = total / period;
  const last24h = data[data.length - 1] ?? 0;
  const tint = `var(--mm-prov-${provider.provider_type})`;
  const budgetStatus = budgets?.providers.find((s) => s.provider_id === provider.id);

  return (
    // The whole card is clickable; the button inside is the keyboard and
    // screen-reader way in, and its clicks bubble up to this handler.
    <div className="sv-card pd-clickable" onClick={onOpen}>
      <div className="sv-card-head">
        <span
          className={`mm-prov-mark ${provider.provider_type}`}
          style={{ width: 18, height: 18, fontSize: 10, borderRadius: 4 }}
        >
          {short}
        </span>
        <div style={{ minWidth: 0 }}>
          <div className="sv-card-name">
            <button
              type="button"
              className="pd-card-link"
              aria-label={`${provider.display_name}${provider.account_label ? ` (${provider.account_label})` : ""}: open details`}
            >
              {provider.display_name}
            </button>
            <AccountLabel provider={provider} />
          </div>
          <div className="sv-card-sub">last {period} days</div>
        </div>
        {!error && (
          <div className="sv-head-totals">
            <div className="sv-totals-amount">
              <Money value={total} />
            </div>
            <div className="sv-totals-period">{period}d total</div>
          </div>
        )}
      </div>

      {error ? (
        <div style={{ fontSize: 10.5, color: "var(--mm-warn)", marginTop: 6 }}>
          Could not load spend. {error}
        </div>
      ) : (
        <DailyBars data={data} color={tint} height={84} />
      )}

      {budgets && budgetStatus && (
        <BudgetMeter
          overview={budgets}
          status={budgetStatus}
          scope={`${provider.display_name}${provider.account_label ? ` (${provider.account_label})` : ""}`}
          color={tint}
        />
      )}

      {!error && balance != null && showsBalance(provider) && (
        <div className="sv-balance">
          <span className="sv-balance-label">Remaining balance</span>
          <span className="sv-balance-val"><Money value={balance} /></span>
        </div>
      )}

      <div className="sv-card-foot">
        {!error && (
          <>
            <div className="sv-stat">
              <div className="sv-stat-label">Avg / day</div>
              <div className="sv-stat-val"><Money value={avgDay} /></div>
            </div>
            <div className="sv-stat">
              <div className="sv-stat-label">Last 24 h</div>
              <div className="sv-stat-val"><Money value={last24h} /></div>
            </div>
          </>
        )}
        <SyncStatusPill provider={provider} />
      </div>
    </div>
  );
}

// ── ElevenLabs card (credit-denominated, plan-based) ──────────────────────
//
// ElevenLabs reports usage in credits, not dollars. Their fiat conversion
// varies 2.5x across plans and is undocumented in the API, so the card stays
// in native credits to avoid misrepresenting cost. See the
// `feedback-native-unit-over-dollars` memory for the rationale.
//
// Sync flow: live-fetch /v1/user/subscription each render (cheap) and read
// daily credits from the local DB over the period. A paused account is left alone.
// Zero days are not stored, so we zero-fill across the period for the chart.

function ElevenLabsCard({
  provider,
  period,
  syncLastTickAt,
}: {
  provider: Provider;
  period: Period;
  syncLastTickAt: number | null;
}) {
  const [state, setState] = useState<ElevenLabsState | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const paused = provider.sync_paused;

  useEffect(() => {
    if (paused) {
      setState(null);
      setError(null);
      return;
    }
    let stale = false;
    const now = nowSec();
    const since = now - period * 86400;
    setLoading(true);
    getElevenLabsState(provider.id, since, now)
      .then((s) => { if (!stale) { setState(s); setError(null); } })
      .catch((e) => { if (!stale) setError(errorText(e)); })
      .finally(() => { if (!stale) setLoading(false); });
    return () => { stale = true; };
  }, [provider.id, period, syncLastTickAt, paused]);

  // Zero-fill daily credits across the period for the chart.
  const dailySeries = useMemo<number[]>(() => {
    const series = Array(period).fill(0) as number[];
    if (!state) return series;
    const now = nowSec();
    const todayStart = Math.floor(now / 86400) * 86400;
    for (const d of state.daily_credits) {
      const dayStart = Math.floor(d.bucket_start / 86400) * 86400;
      const daysAgo = Math.floor((todayStart - dayStart) / 86400);
      const idx = period - 1 - daysAgo;
      if (idx >= 0 && idx < period) series[idx] += d.credits;
    }
    return series;
  }, [state, period]);

  const total = dailySeries.reduce((s, v) => s + v, 0);
  const avgDay = total / period;
  const last24h = dailySeries[dailySeries.length - 1] ?? 0;
  const remaining = state ? Math.max(0, state.character_limit - state.character_count) : 0;
  const tint = `var(--mm-prov-${provider.provider_type})`;
  const tierLabel = state?.tier ? state.tier.toUpperCase() : null;

  return (
    <div className="sv-card">
      <div className="sv-card-head">
        <span
          className={`mm-prov-mark ${provider.provider_type}`}
          style={{ width: 18, height: 18, fontSize: 10, borderRadius: 4 }}
        >
          E
        </span>
        <div style={{ minWidth: 0 }}>
          <div className="sv-card-name">
            {provider.display_name}
            <AccountLabel provider={provider} />
          </div>
          <div className="sv-card-sub">
            credit usage · last {period} days
            {tierLabel && <span style={{ marginLeft: 6, color: "var(--mm-text-4)" }}>· {tierLabel}</span>}
          </div>
        </div>
        {!paused && (
          <div className="sv-head-totals">
            <div className="sv-totals-amount mm-num">
              {CREDIT_INT_FORMAT.format(Math.round(total))}
            </div>
            <div className="sv-totals-period">{period}d credits</div>
          </div>
        )}
      </div>

      {paused ? (
        <div className="cs-sub">Paused, so ElevenLabs is not asked for current figures. Resume it on the Providers page.</div>
      ) : loading && !state ? (
        <div style={{ height: 84, animation: "mm-pulse 1.2s ease-in-out infinite", background: "var(--mm-surface-2)", borderRadius: 6 }} />
      ) : (
        <DailyBars data={dailySeries} color={tint} height={84} unit="credits" />
      )}

      <div className="sv-card-foot">
        {!paused && (
          <>
            <div className="sv-stat">
              <div className="sv-stat-label">Remaining</div>
              <div className="sv-stat-val mm-num">{CREDIT_INT_FORMAT.format(remaining)} cr</div>
            </div>
            <div className="sv-stat">
              <div className="sv-stat-label">Avg / day</div>
              <div className="sv-stat-val mm-num">{CREDIT_INT_FORMAT.format(Math.round(avgDay))} cr</div>
            </div>
            <div className="sv-stat">
              <div className="sv-stat-label">Last 24 h</div>
              <div className="sv-stat-val mm-num">{CREDIT_INT_FORMAT.format(last24h)} cr</div>
            </div>
          </>
        )}
        {state && state.current_overage_usd > 0 && (
          <div className="sv-stat">
            <div className="sv-stat-label">Overage</div>
            <div className="sv-stat-val mm-num"><Money value={state.current_overage_usd} /></div>
          </div>
        )}
        <SyncStatusPill provider={provider} />
      </div>

      {error && (
        <div style={{ fontSize: 10.5, color: "var(--mm-warn)", marginTop: 6 }}>
          {error}
        </div>
      )}
    </div>
  );
}

// ── Data fetching ─────────────────────────────────────────────────────────

const MAX_DAYS = 90;
const DAY = 86400;

/** OpenAI and Anthropic report no prepaid balance, so none is shown for them. */
function showsBalance(provider: Provider): boolean {
  return provider.provider_type !== "anthropic" && provider.provider_type !== "openai";
}

/** Cost per day for the `MAX_DAYS` UTC days from `since`, summed over all models. */
async function fetchDailyCost(providerId: number, since: number): Promise<number[]> {
  const detail = await getProviderDetail(providerId, since, since + MAX_DAYS * DAY, "day");
  const daily = Array(MAX_DAYS).fill(0) as number[];
  // Placed by bucket timestamp, so the answer's length cannot shift days.
  detail.buckets.forEach((bucket, i) => {
    const day = (bucket - since) / DAY;
    if (day >= 0 && day < MAX_DAYS) {
      daily[day] = detail.models.reduce((sum, m) => sum + (m.series.cost_usd[i] ?? 0), 0);
    }
  });
  return daily;
}

/** Never rejects: one provider's failure must not blank the others. */
async function fetchProviderData(provider: Provider, since: number): Promise<ProviderData> {
  const balanceRequest: Promise<Balance | null> = showsBalance(provider)
    ? getLatestBalance(provider.id).catch(() => null)
    : Promise.resolve(null);
  try {
    const [daily, balance] = await Promise.all([fetchDailyCost(provider.id, since), balanceRequest]);
    return { provider, daily, balance: balance?.amount_usd ?? null, error: null };
  } catch (e) {
    return { provider, daily: [], balance: null, error: errorText(e) };
  }
}

// ── Summary View header sync label ────────────────────────────────────────

/** Nothing is synced: paused for all providers, or for each one of them. */
const isAllPaused = (providers: Provider[], syncStatus: SyncStatus | null): boolean =>
  !!syncStatus?.paused || (providers.length > 0 && providers.every((p) => p.sync_paused));

function globalSyncLabel(providers: Provider[], syncStatus: SyncStatus | null): string {
  const maxTs = providers.reduce<number>((max, p) => Math.max(max, p.last_sync_succeeded_at ?? 0), 0);
  if (isAllPaused(providers, syncStatus)) {
    return `syncing is paused${maxTs ? ` · last synced ${relativeTime(maxTs)}` : ""}`;
  }
  if (!syncStatus || syncStatus.indicator === "spinner") return "syncing…";
  if (syncStatus.indicator === "amber") return maxTs ? `stale · synced ${relativeTime(maxTs)}` : "stale";
  if (!maxTs) return "never synced";
  return `synced ${relativeTime(maxTs)}`;
}

// ── Dashboard (Summary View) ──────────────────────────────────────────────

interface Props {
  providers: Provider[];
  syncStatus: SyncStatus | null;
}

export function Dashboard({ providers, syncStatus }: Props) {
  const navigate = useNavigate();
  const [period, setPeriod] = useState<Period>(30);
  const [providerData, setProviderData] = useState<ProviderData[]>([]);
  const [loading, setLoading] = useState(true);
  const { data: budgets } = useBudgetOverview();
  const [, setTimeTick] = useState(0);
  useEffect(() => {
    const id = setInterval(() => setTimeTick((t) => t + 1), 60_000);
    return () => clearInterval(id);
  }, []);
  // Split: Claude subscriptions have their own section and ElevenLabs its own
  // cards; everything else uses the regular data pipeline. The first two do
  // not contribute to the aggregate $ chart because their native unit isn't USD.
  const subscriptionCount = providers.filter((p) => p.provider_type === "claude_code").length;
  // ElevenLabs can have several accounts; each gets its own card.
  const elevenlabsProviders = providers.filter((p) => p.provider_type === "elevenlabs");
  const apiProviders = providers.filter(
    (p) => p.provider_type !== "claude_code" && p.provider_type !== "elevenlabs",
  );
  // Changes with every sync of an API provider, but not with the checks of
  // Claude subscriptions, which would needlessly reload all the charts.
  const apiKey = JSON.stringify(apiProviders);

  useEffect(() => {
    if (apiProviders.length === 0) {
      setProviderData([]);
      setLoading(false);
      return;
    }

    let stale = false;
    // The last of the MAX_DAYS buckets is today (UTC).
    const since = (Math.floor(nowSec() / DAY) - (MAX_DAYS - 1)) * DAY;
    setLoading(true);
    Promise.all(apiProviders.map((p) => fetchProviderData(p, since)))
      .then((data) => {
        if (stale) return;
        setProviderData(data);
        setLoading(false);
      });
    return () => { stale = true; };
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [apiKey, syncStatus?.last_tick_at]);

  const aggregateSeries = useMemo(() => {
    // Accounts the user excluded from totals keep their own card but do not
    // count toward the aggregate, and neither do ones that failed to load.
    const counted = providerData.filter((pd) => pd.provider.include_in_totals && !pd.error);
    if (counted.length === 0) {
      return Array(MAX_DAYS).fill(0) as number[];
    }
    return Array.from({ length: MAX_DAYS }, (_, i) =>
      counted.reduce((sum, pd) => sum + (pd.daily[i] ?? 0), 0),
    );
  }, [providerData]);

  const countedData = providerData.filter((pd) => pd.provider.include_in_totals);
  const failedCount = countedData.filter((pd) => pd.error).length;

  const syncLabel = globalSyncLabel(providers, syncStatus);
  const dotColor = (!syncStatus || syncStatus.indicator === "spinner" || isAllPaused(providers, syncStatus))
    ? "var(--mm-text-3)"
    : syncStatus.indicator === "amber"
      ? "var(--mm-warn)"
      : "var(--mm-ok)";
  const providerCount = providers.length;
  const apiProviderCount = apiProviders.length;

  // ── Empty state ───────────────────────────────────────────────────────

  if (providerCount === 0) {
    return (
      <div className="sv-feed" style={{ alignItems: "center", justifyContent: "center", display: "flex", flexDirection: "column", gap: 16 }}>
        <div style={{ textAlign: "center" }}>
          <div style={{ fontWeight: 600, marginBottom: 6 }}>No providers configured</div>
          <div style={{ fontSize: 12, color: "var(--mm-text-3)", maxWidth: 260 }}>
            Connect an API provider or a Claude subscription to start tracking usage and spend.
          </div>
        </div>
        <div>
          <div className="cs">
            <Link className="cs-invite" to="/providers">
              <KeyRound size={16} aria-hidden="true" />
              <span className="cs-grow">
                <span className="cs-strong">Add an API provider</span>
                <span className="cs-sub"> See its usage and cost, using an API key from your account</span>
              </span>
            </Link>
          </div>
          <SubscriptionsSection expected={0} allPaused={false} invite />
        </div>
      </div>
    );
  }

  return (
    <div className="sv-feed">
      {/* Title row — shown whenever any provider is configured */}
      {providerCount > 0 && (
        <div style={{ display: "flex", alignItems: "center", marginBottom: 10, padding: "0 4px" }}>
          <div>
            <div style={{ fontSize: 16, fontWeight: 600, letterSpacing: "-0.01em" }}>Overview</div>
            <div style={{ fontSize: 10.5, color: "var(--mm-text-3)", marginTop: 1, display: "flex", alignItems: "center", gap: 6 }}>
              <span style={{ width: 6, height: 6, borderRadius: 999, background: dotColor, display: "inline-block" }} />
              {syncLabel} · {providerCount} provider{providerCount !== 1 ? "s" : ""}
            </div>
          </div>
          <div style={{ marginLeft: "auto" }}>
            <PeriodTabs period={period} onChange={setPeriod} />
          </div>
        </div>
      )}

      <AlertBanner />

      <SubscriptionsSection expected={subscriptionCount} allPaused={syncStatus?.paused ?? false} />

      {/* ── ElevenLabs section ───────────────────────────────────────────── */}
      {/* Native unit is credits, not dollars; excluded from the aggregate. */}
      {elevenlabsProviders.length > 0 && (
        <div className="sv-feed-head">
          <h3>Credit plans</h3>
          <span className="count">{elevenlabsProviders.length} configured</span>
        </div>
      )}

      {elevenlabsProviders.map((p) => (
        <ElevenLabsCard
          key={p.id}
          provider={p}
          period={period}
          syncLastTickAt={syncStatus?.last_tick_at ?? null}
        />
      ))}

      {/* ── API providers section ────────────────────────────────────────── */}
      {/* Aggregate card sums only API providers (dollar-denominated). */}
      {!loading && apiProviderCount > 0 && (
        <div className="sv-feed-head">
          <h3>API providers</h3>
          <span className="count">{apiProviderCount} configured</span>
        </div>
      )}

      {!loading && apiProviderCount > 0 && (
        <AggregateCard
          series={aggregateSeries}
          period={period}
          budgets={budgets}
          counted={countedData.length}
          failed={failedCount}
        />
      )}

      {/* Loading skeletons or populated cards */}
      {loading && apiProviderCount > 0
        ? apiProviders.map((p) => (
            <div key={p.id} className="sv-card" style={{ height: 196, animation: "mm-pulse 1.2s ease-in-out infinite" }} />
          ))
        : providerData.map((pd) => (
            <ProviderCard
              key={pd.provider.id}
              pd={pd}
              period={period}
              budgets={budgets}
              onOpen={() => navigate(`/provider/${pd.provider.id}`)}
            />
          ))
      }
    </div>
  );
}

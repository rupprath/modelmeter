import { useEffect, useState } from "react";
import { RefreshCw, TriangleAlert } from "lucide-react";
import {
  refreshClaudeSubscription,
  type ClaudeExtraUsage,
  type ClaudeLimit,
  type ClaudeSubscription,
} from "../../lib/subscriptions";
import { updateProvider } from "../../lib/tauri";
import { ago, errorText, shortDateTime } from "../../pages/providers/helpers";
import { percent } from "../alerts/format";
import { Meter } from "../alerts/parts";
import {
  declinedText,
  extraUsageText,
  maskEmail,
  namesOf,
  resetText,
  signInProblem,
  signInText,
  subscriptionName,
} from "./format";
import { Line, Spinner, type LineTone } from "./parts";

const CLAUDE = "var(--mm-prov-claude_code)";

function LimitRow({ name, limit, alertAt }: { name: string; limit: ClaudeLimit; alertAt: number | null }) {
  const used = percent(limit.percent_used);
  const resets = resetText(limit.resets_at);
  const full = limit.percent_used >= 100;
  const reached = alertAt !== null && limit.percent_used >= alertAt;
  const tone = full ? "err" : reached ? "warn" : "ok";
  const state = full ? "limit reached" : reached ? `at or over the alert level of ${alertAt}%` : null;
  return (
    <div className="cs-limit">
      <div className="cs-limit-text">
        <span className="cs-strong">{limit.label}</span>
        <span className={`cs-limit-used ${tone}`} title={state ?? undefined}>
          {state && <TriangleAlert size={11} aria-hidden="true" />}
          {used}
        </span>
        <span className="cs-limit-reset">{resets}</span>
      </div>
      <Meter
        label={`${name}: ${limit.label}`}
        valueText={[
          `${used} used`,
          state ?? (alertAt !== null && `alert at ${alertAt}%`),
          resets,
        ].filter(Boolean).join(", ")}
        percentUsed={limit.percent_used}
        tone={tone}
        color={CLAUDE}
        markerFraction={alertAt === null ? undefined : alertAt / 100}
      />
    </div>
  );
}

function ExtraUsageRow({ name, extra }: { name: string; extra: ClaudeExtraUsage }) {
  const text = extraUsageText(extra);
  return (
    <div className="cs-limit">
      <div className="cs-limit-text">
        <span className="cs-strong">Extra usage</span>
        <span className="cs-limit-used">{text}</span>
      </div>
      {extra.percent_used !== null && (
        <Meter
          label={`${name}: extra usage`}
          valueText={text}
          percentUsed={extra.percent_used}
          tone={extra.percent_used >= 100 ? "err" : "ok"}
          color="var(--mm-accent)"
        />
      )}
    </div>
  );
}

interface Props {
  subscription: ClaudeSubscription;
  all: ClaudeSubscription[];
  /** Percentage the plan-limits rule alerts at; null while it is off. */
  alertAt: number | null;
  /** Syncing is paused for all providers. */
  allPaused: boolean;
  /** The notice about Claude Code already says why the last check failed. */
  explained: boolean;
  announce: (text: string) => void;
  onChanged: () => void;
}

export function SubscriptionCard({
  subscription: s,
  all,
  alertAt,
  allPaused,
  explained,
  announce,
  onChanged,
}: Props) {
  const [refreshing, setRefreshing] = useState(false);
  const [note, setNote] = useState<{ tone: LineTone; text: string } | null>(null);
  const [resuming, setResuming] = useState(false);

  const checkedAt = s.last_check?.at ?? null;
  useEffect(() => setNote(null), [checkedAt]);

  const name = subscriptionName(s);
  const { reading, last_check: check } = s;
  const { email, plan_label: plan } = s.sign_in;
  const busy = refreshing || s.checking;
  const paused = s.sync_paused || allPaused;
  const failed = check !== null && !check.succeeded;
  const needsSignIn = signInProblem(s) !== null;
  const footer = signInText(s.sign_in);

  const refresh = async () => {
    if (busy || paused) return;
    setNote(null);
    setRefreshing(true);
    try {
      const result = await refreshClaudeSubscription(s.id);
      const latest = result.subscription.last_check;
      if (!result.checked) setNote({ tone: "info", text: declinedText(result) });
      else if (latest?.succeeded) announce(`${name}: new reading taken`);
      else announce(`${name}: the check failed. ${latest?.error_message ?? ""}`);
      onChanged();
    } catch (e) {
      setNote({ tone: "err", text: errorText(e) });
    } finally {
      setRefreshing(false);
    }
  };

  const resume = async () => {
    if (resuming) return;
    setNote(null);
    setResuming(true);
    try {
      await updateProvider(s.id, { sync_paused: false });
      announce(`${name}: resumed`);
      onChanged();
    } catch (e) {
      setNote({ tone: "err", text: errorText(e) });
    } finally {
      setResuming(false);
    }
  };

  const reason =
    failed && !needsSignIn && !explained && !s.sync_paused
      ? (check.error_message ?? "The last check failed.")
      : null;

  return (
    <li className="sv-card cs-card">
      <div className="sv-card-head">
        <span className="mm-prov-mark claude_code cs-mark" aria-hidden="true">C</span>
        <div className="cs-grow">
          <h4 className="sv-card-name cs-ellipsis" title={name}>
            {s.name}
            {s.account_label && <span className="cs-account"> · {s.account_label}</span>}
          </h4>
          <div className="sv-card-sub cs-ellipsis" title={email ?? undefined}>
            {email ? maskEmail(email) : "Account not known yet"}
          </div>
        </div>
        {s.sync_paused && <span className="cs-chip paused">Paused</span>}
        {plan && <span className="cs-chip">{plan}</span>}
        <button
          type="button"
          className="mm-iconbtn cs-refresh"
          aria-label={busy ? `Checking ${name}` : `Refresh ${name}`}
          title={paused ? "Paused" : "Take a new reading"}
          aria-disabled={busy || paused}
          onClick={() => void refresh()}
        >
          {busy ? <Spinner size={13} /> : <RefreshCw size={13} aria-hidden="true" />}
        </button>
      </div>

      {s.same_account_as.length > 0 && (
        <div className="cs-sub">Same account as {namesOf(s.same_account_as, all)}</div>
      )}

      {reading?.limits.map((l) => <LimitRow key={l.key} name={name} limit={l} alertAt={alertAt} />)}
      {reading?.limits.length === 0 && (
        <p className="cs-empty">This plan reports no limits.</p>
      )}
      {reading?.extra_usage?.is_enabled && <ExtraUsageRow name={name} extra={reading.extra_usage} />}

      {!reading &&
        (busy ? (
          <div className="cs-empty" role="status">
            {check ? "Checking…" : "The first check is running…"}
            <div className="cs-skeleton" />
          </div>
        ) : (
          <p className="cs-empty">
            No reading yet.
            {needsSignIn && " Sign in to get one."}
            {!check && !paused && !needsSignIn && !explained && " The first check starts shortly."}
          </p>
        ))}

      {((reading && failed) || reason) && !(busy && !reading) && (
        <div className="cs-stale">
          {reading && <div>Showing the reading from {shortDateTime(reading.taken_at)}.</div>}
          {reason && <div className="cs-reason"><TriangleAlert size={11} aria-hidden="true" /> {reason}</div>}
        </div>
      )}
      {s.sync_paused && (
        <div className="cs-stale cs-paused">
          <span>No new readings while paused.</span>
          <button type="button" className="mm-btn" aria-label={`Resume ${name}`} aria-disabled={resuming} onClick={() => void resume()}>
            Resume
          </button>
        </div>
      )}
      {note && <Line tone={note.tone}>{note.text}</Line>}

      <div className="cs-foot">
        <span title={reading ? shortDateTime(reading.taken_at) : undefined}>
          {reading ? `updated ${ago(reading.taken_at)}` : ""}
        </span>
        <span className={footer.warn ? "cs-warn" : undefined}>
          {footer.warn && <TriangleAlert size={11} aria-hidden="true" />}
          {footer.text}
        </span>
      </div>
    </li>
  );
}

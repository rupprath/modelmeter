import { useEffect, useRef, useState } from "react";
import { Link } from "react-router-dom";
import { Plus } from "lucide-react";
import { ago } from "../../pages/providers/helpers";
import { ADD_SUBSCRIPTION, explainedByProgram, signInProblem, subscriptionName } from "./format";
import { useClaudeProgram, usePlanAlert, useSubscriptions } from "./hooks";
import { Line } from "./parts";
import { ProgramNotice } from "./ProgramNotice";
import { SignInBanner } from "./SignInBanner";
import { SubscriptionCard } from "./SubscriptionCard";
import type { ClaudeSubscription } from "../../lib/subscriptions";

interface Props {
  /** How many subscriptions to expect, for placeholders while they load. */
  expected: number;
  /** Syncing is paused for all providers. */
  allPaused: boolean;
  /** Without subscriptions, invite to add one (the first-run dashboard only). */
  invite?: boolean;
}

/** The dashboard's "Claude subscriptions". */
export function SubscriptionsSection({ expected, allPaused, invite }: Props) {
  const { data: subs, error, reload } = useSubscriptions();

  if (!subs) {
    if (error) {
      return (
        <section className="cs" aria-label="Claude subscriptions">
          <Heading />
          <div className="sv-card cs-loaderror">
            <Line tone="err">The Claude subscriptions could not be loaded. {error}</Line>
            <button type="button" className="mm-btn" onClick={() => void reload()}>Try again</button>
          </div>
        </section>
      );
    }
    return expected > 0 ? (
      <section className="cs" aria-label="Claude subscriptions" aria-busy="true">
        <Heading />
        <div className="cs-grid">
          {Array.from({ length: expected }, (_, i) => <div key={i} className="sv-card cs-card cs-skeleton" />)}
        </div>
      </section>
    ) : null;
  }

  if (subs.length === 0) {
    if (!invite) return null;
    return (
      <section className="cs" aria-label="Claude subscriptions">
        <Link className="cs-invite" to={ADD_SUBSCRIPTION}>
          <Plus size={16} aria-hidden="true" />
          <span className="cs-grow">
            <span className="cs-strong">Add a Claude subscription</span>
            <span className="cs-sub"> See your plan’s session and weekly limits, using your Claude Code sign-in</span>
          </span>
        </Link>
      </section>
    );
  }
  return <Subscriptions subs={subs} allPaused={allPaused} onChanged={() => void reload()} />;
}

const Heading = ({ count }: { count?: string }) => (
  <div className="sv-feed-head">
    <h3 id="cs-heading" tabIndex={-1}>Claude subscriptions</h3>
    {count && <span className="count">{count}</span>}
  </div>
);

function Subscriptions({
  subs,
  allPaused,
  onChanged,
}: {
  subs: ClaudeSubscription[];
  allPaused: boolean;
  onChanged: () => void;
}) {
  const program = useClaudeProgram();
  const alert = usePlanAlert();
  const [announcement, setAnnouncement] = useState("");

  // Tell when a banner disappears because the user has signed in again.
  const problems = subs.flatMap((s) => {
    const problem = signInProblem(s);
    return problem ? [{ s, problem }] : [];
  });
  const before = useRef(new Set<number>());
  useEffect(() => {
    const now = new Set(problems.map((p) => p.s.id));
    const solved = subs.filter((s) => before.current.has(s.id) && !now.has(s.id) && !s.sync_paused);
    if (solved.length) setAnnouncement(`${solved.map(subscriptionName).join(", ")}: signed in again`);
    before.current = now;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [subs]);

  const newest = Math.max(0, ...subs.map((s) => s.reading?.taken_at ?? 0));
  const count = `${subs.length} subscription${subs.length === 1 ? "" : "s"} · ${
    newest ? `newest reading ${ago(newest)}` : "no reading yet"
  }`;
  const hasBars = subs.some((s) => s.reading?.limits.length);

  return (
    <section className="cs" aria-labelledby="cs-heading">
      <Heading count={count} />

      {program.data && (
        <ProgramNotice
          program={program.data}
          onProgram={program.apply}
          onLookAgain={program.reload}
          announce={setAnnouncement}
        />
      )}
      {program.error && <Line tone="err">{program.error}</Line>}
      {allPaused && (
        <div className="cs-note">
          Syncing is paused for all providers, so no new readings are taken. Turn it back on from the
          ModelMeter tray menu.
        </div>
      )}

      <ul className="cs-grid" aria-labelledby="cs-heading">
        {subs.map((s) => (
          <SubscriptionCard
            key={s.id}
            subscription={s}
            all={subs}
            alertAt={alert?.percent ?? null}
            allPaused={allPaused}
            explained={explainedByProgram(s, program.data)}
            announce={setAnnouncement}
            onChanged={onChanged}
          />
        ))}
      </ul>
      {alert && hasBars && (
        <div className="cs-legend">
          <span className="cs-legend-mark" aria-hidden="true" />
          Marker: alert at {alert.percent}%{alert.paused && " (alerts are paused)"}
        </div>
      )}

      {problems.map(({ s, problem }) => (
        <SignInBanner
          key={s.id}
          subscription={s}
          problem={problem}
          allPaused={allPaused}
          onRemoved={() => {
            setAnnouncement(`${subscriptionName(s)} removed`);
            document.getElementById("cs-heading")?.focus();
            onChanged();
          }}
        />
      ))}

      <div className="cs-hidden" role="status" aria-live="polite">{announcement}</div>
    </section>
  );
}

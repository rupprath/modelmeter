// Text and rules for showing Claude subscriptions.

import { ago } from "../../pages/providers/helpers";
import {
  formatMinorUnits,
  type ClaudeExtraUsage,
  type ClaudeProgram,
  type ClaudeReading,
  type ClaudeRefresh,
  type ClaudeSignIn,
  type ClaudeSubscription,
} from "../../lib/subscriptions";
import { accountName, percent } from "../alerts/format";

const DAY = 86400;
const nowSec = () => Date.now() / 1000;

/** Route of the add-subscription screen. */
export const ADD_SUBSCRIPTION = "/subscriptions/add";

/** "j•••@company.example". The full address is never page text. */
export function maskEmail(email: string): string {
  const at = email.lastIndexOf("@");
  return at < 1 ? "•••" : `${[...email][0]}•••${email.slice(at)}`;
}

/** Masks every address inside a text, such as an organization's name. */
export const maskEmails = (text: string): string =>
  text.replace(/[^\s@<>()"“”,;:]+@[^\s@<>()"“”,;:'’]+/gu, maskEmail);

/** The name a personal account's organization has by default: "<address>'s Organization". */
const isDefaultOrganization = (s: ClaudeSignIn): boolean =>
  /^\S+@\S+['’]s organi[sz]ation$/i.test(s.organization?.trim() ?? "");

/** "Personal", or "Claude · Work" when it has an account label. */
export const subscriptionName = (s: ClaudeSubscription): string =>
  accountName({ display_name: s.name, account_label: s.account_label });

/** "j•••@company.example · Acme Inc · Team", leaving out what is not known or says nothing new. */
export const accountText = (s: ClaudeSignIn, withOrganization = false): string =>
  [
    s.email && maskEmail(s.email),
    withOrganization && s.organization && !isDefaultOrganization(s) && maskEmails(s.organization),
    s.plan_label,
  ]
    .filter(Boolean)
    .join(" · ");

/** Names of the subscriptions with these ids, e.g. "Work and Side project". */
export function namesOf(ids: number[], all: ClaudeSubscription[]): string {
  const names = all.filter((s) => ids.includes(s.id)).map(subscriptionName);
  return names.length ? names.join(" and ") : "another subscription";
}

/** "3:15 PM" */
const clockTime = (ts: number): string =>
  new Date(ts * 1000).toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });

/** "Dec 20" */
const shortDay = (ts: number): string =>
  new Date(ts * 1000).toLocaleDateString(undefined, { month: "short", day: "numeric" });

/** "resets in 1h 40m" within a day, else "resets Sun, Dec 27". Null if not known. */
export function resetText(resetsAt: number | null): string | null {
  if (resetsAt === null) return null;
  const left = resetsAt - nowSec();
  if (left <= 0) return "has reset since";
  if (left >= DAY) {
    const day = new Date(resetsAt * 1000).toLocaleDateString(undefined, {
      weekday: "short",
      month: "short",
      day: "numeric",
    });
    return `resets ${day}`;
  }
  const minutes = Math.floor(left / 60);
  const h = Math.floor(minutes / 60);
  const m = minutes % 60;
  if (minutes < 1) return "resets within a minute";
  return `resets in ${[h && `${h}h`, m && `${m}m`].filter(Boolean).join(" ")}`;
}

/** The sign-in in the footer of a card; `warn` when something needs doing. */
export function signInText(s: ClaudeSignIn): { text: string; warn: boolean } {
  if (s.state === "unknown") return { text: "sign-in not checked yet", warn: false };
  if (s.state === "signed_out") return { text: "signed out", warn: true };
  if (s.state === "not_subscription") return { text: "not a subscription", warn: true };
  if (s.state === "expired") {
    return { text: `sign-in expired${s.expires_at ? ` ${shortDay(s.expires_at)}` : ""}`, warn: true };
  }
  if (s.expires_at === null) return { text: "signed in", warn: false };
  const days = Math.floor((s.expires_at - nowSec()) / DAY);
  if (days > 7) return { text: `sign-in valid ${days} days`, warn: false };
  if (days < 0) return { text: "sign-in may end any time", warn: true };
  if (days === 0) return { text: "sign-in expires within a day", warn: true };
  return { text: `sign-in expires in ${days} day${days === 1 ? "" : "s"}`, warn: true };
}

export interface SignInProblem {
  title: string;
  text: string;
}

/**
 * Why a subscription gets no readings until the user signs in again, if that
 * is so. A paused one is left alone: nothing is being tried.
 */
export function signInProblem(s: ClaudeSubscription): SignInProblem | null {
  if (s.sync_paused) return null;
  const { state, checked_at } = s.sign_in;
  const check = s.last_check;
  const failure = check && !check.succeeded && check.error_kind === "auth" ? check : null;
  const text = failure?.error_message;
  switch (state) {
    case "expired":
      return { title: "sign-in expired", text: text ?? "Sign in again to get new readings." };
    case "signed_out":
      return { title: "signed out", text: text ?? "Sign in again to get new readings." };
    case "not_subscription":
      return {
        title: "not signed in with a subscription",
        text: text ?? "Sign in with a claude.ai account that has a Claude plan.",
      };
    default:
      // Such as a missing folder. A sign-in seen after the failure settles it.
      return failure && (checked_at ?? 0) <= failure.at
        ? { title: "sign-in problem", text: text ?? "Sign in again to get new readings." }
        : null;
  }
}

/** Whether the notice about Claude Code itself already explains a failed check. */
export function explainedByProgram(s: ClaudeSubscription, program: ClaudeProgram | null): boolean {
  const check = s.last_check;
  if (!program || !check) return false;
  return (
    (check.error_kind === "program" && program.problem !== null) ||
    (program.checks_halted !== null && check.error_message === program.checks_halted.message)
  );
}

/** "$18.40 of $50.00", "$18.40 used" without a cap, or what else is known. */
export function extraUsageText(x: ClaudeExtraUsage): string {
  if (x.used_credits !== null && x.currency) {
    const used = formatMinorUnits(x.used_credits, x.currency);
    return x.monthly_limit === null
      ? `${used} used`
      : `${used} of ${formatMinorUnits(x.monthly_limit, x.currency)}`;
  }
  return x.percent_used === null ? "on" : `${percent(x.percent_used)} used`;
}

/** Why a refresh did not take a new reading. */
export function declinedText({ subscription: s }: ClaudeRefresh): string {
  const last = s.last_check?.at ?? s.reading?.taken_at;
  const next = s.refresh_available_at;
  return (
    `${last ? `Last checked ${ago(last)}` : "Checked moments ago"}. Usage is asked for at most once ` +
    `every 5 minutes${next && next > nowSec() ? `; the next check is possible at ${clockTime(next)}` : ""}.`
  );
}

/** "First reading: 5-hour session 12% · 7-day, all models 31%" */
export function firstReadingText(r: ClaudeReading): string {
  if (r.limits.length === 0) return "First reading taken. This plan reports no limits.";
  return `First reading: ${r.limits.map((l) => `${l.label} ${percent(l.percent_used)}`).join(" · ")}`;
}

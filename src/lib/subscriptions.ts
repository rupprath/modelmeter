// Claude subscriptions: types, typed invoke wrappers and the change event.
//
// Units used throughout:
// - percentages: 0–100
// - timestamps: unix seconds, UTC (`new Date(ts * 1000)`)
// - extra-usage amounts: minor units of their currency (cents for USD); see
//   `formatMinorUnits`
//
// The backend checks subscriptions by itself, at most once every 5 minutes
// each (once an hour while Claude Code keeps giving no usage report for one). A screen lists them once, then again on every
// `onClaudeSubscriptionsChanged`; it does not poll.
//
// Renaming, pausing, reordering and removing a subscription use the provider
// commands (`updateProvider`, `reorderProviders`, `removeProvider`) with the
// subscription's `id`. Removing never touches the configuration folder or the
// sign-in in it.
//
// Every command rejects with `{ message: string }`; the messages are plain
// sentences that can be shown as they are.

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import type { SyncErrorKind } from "./types";

// ── Subscriptions ──────────────────────────────────────────────────────────

/**
 * What is known about a sign-in:
 * - `unknown`: not checked yet
 * - `signed_in`
 * - `signed_out`: nobody is signed in to the folder
 * - `expired`: the sign-in stopped working, at its end date or up to three days
 *   before it; the user has to sign in again
 * - `not_subscription`: signed in, but not with a Claude subscription (for
 *   example with an API key); usage is never asked for then
 */
export type ClaudeSignInState =
  | "unknown"
  | "signed_in"
  | "signed_out"
  | "expired"
  | "not_subscription";

/**
 * Who is signed in. For a subscription the account fields keep their last
 * known values while the state is `signed_out` or `expired`.
 */
export interface ClaudeSignIn {
  state: ClaudeSignInState;
  /** The full address: mask it on screen. */
  email: string | null;
  organization: string | null;
  /** As Claude Code names it, e.g. "max". */
  subscription_type: string | null;
  /** The plan for display, e.g. "Max 20x" or "Team". Null if not known: do not show a default. */
  plan_label: string | null;
  /**
   * When the sign-in is expected to end; it can stop working up to three days
   * earlier. A date in the past does not prove that it has: go by `state`.
   */
  expires_at: number | null;
  /** When `state` was last checked. */
  checked_at: number | null;
}

/** One usage limit of the plan. A limit the plan does not have is absent, not 0%. */
export interface ClaudeLimit {
  /** Stable within the subscription. Equals `limit_key` of plan-limit alerts. */
  key: string;
  /** For display, e.g. "5-hour session", "7-day, all models", "7-day, Opus". */
  label: string;
  /** 0–100. */
  percent_used: number;
  /** When the limit resets; null if not reported. */
  resets_at: number | null;
  /** True for the limit Claude would show if it could show only one. */
  is_active: boolean;
  /** Claude's own rating: "normal", "warning", "critical", possibly others. */
  severity: string | null;
  /** Raw kind: "session", "weekly_all", "weekly_scoped", possibly others. */
  kind: string;
  /** Raw group: "session", "weekly", possibly others. */
  group: string;
  /** Model or surface the limit is for, e.g. "Opus"; null if for all. */
  scope: string | null;
}

/** Usage credits beyond the plan. */
export interface ClaudeExtraUsage {
  /** False while credits cannot pay for requests: hide the row then. */
  is_enabled: boolean;
  /**
   * Spending cap, in minor units of `currency`. Null: no cap of its own. Do
   * not call that "unlimited": on Team and Enterprise plans it is not.
   */
  monthly_limit: number | null;
  /** Spent so far, in minor units of `currency`. */
  used_credits: number | null;
  /** Currency code, e.g. "USD". */
  currency: string | null;
  /** `used_credits` as a percentage of `monthly_limit`; can exceed 100. Null unless both are known. */
  percent_used: number | null;
  /** Claude's own figure. Its scale is not documented: do not display it. */
  utilization: number | null;
}

/** A successful reading. */
export interface ClaudeReading {
  taken_at: number;
  /** In Claude's order. Can be empty: the plan reports no limits. */
  limits: ClaudeLimit[];
  /** Null if not reported. */
  extra_usage: ClaudeExtraUsage | null;
}

/**
 * Error categories of a subscription's checks: those of other providers, plus
 * `program`: Claude Code is missing, too old, or does not run. The provider
 * row's `last_error_kind` can be `program` too.
 */
export type ClaudeErrorKind = SyncErrorKind | "program";

/** How the latest check went. */
export interface ClaudeCheck {
  at: number;
  succeeded: boolean;
  /** The error fields are null after a success. */
  error_kind: ClaudeErrorKind | null;
  /** Plain sentence saying what is wrong and what to do. */
  error_message: string | null;
  /** Technical detail, for a "copy details" action. */
  error_detail: string | null;
  /** When the current run of failures began. */
  failing_since: number | null;
  /** 0 after a success. */
  consecutive_failures: number;
}

/** A Claude subscription. */
export interface ClaudeSubscription {
  /** The provider id, for the provider commands. */
  id: number;
  name: string;
  account_label: string | null;
  /** Paused individually. */
  sync_paused: boolean;
  /** Uses the default Claude Code sign-in of this computer. At most one does. */
  is_default: boolean;
  /** Its Claude Code configuration folder. */
  folder: string;
  sign_in: ClaudeSignIn;
  /** Ids of other subscriptions that are signed in to the same account. */
  same_account_as: number[];
  /**
   * The latest good reading. Stays when later checks fail (`last_check` is
   * newer then), and is dropped when another account signs in to the folder.
   * Null before the first one.
   */
  reading: ClaudeReading | null;
  /** Null before the first check. */
  last_check: ClaudeCheck | null;
  /** A check is waiting or running. */
  checking: boolean;
  /**
   * When the next automatic check is due: 5 minutes after the last one, or an
   * hour after Claude Code gave no usage report three times in a row (until it
   * does or the user refreshes). Can be a little in the past, since checks are
   * spread out. Null while there are none: this subscription or all
   * syncing is paused, or checks are halted (`ClaudeProgram.checks_halted`).
   */
  next_check_at: number | null;
  /** From when `refreshClaudeSubscription` takes a new reading; null = now. */
  refresh_available_at: number | null;
}

/** All Claude subscriptions, in the user's order. Reads stored data only. */
export const listClaudeSubscriptions = (): Promise<ClaudeSubscription[]> =>
  invoke("list_claude_subscriptions");

/**
 * Adds a subscription and starts its first check; the first reading arrives
 * with `onClaudeSubscriptionsChanged`, or await `refreshClaudeSubscription(id)`.
 *
 * @param folder Claude Code configuration folder, an absolute path; created if
 *   missing. Null: the default Claude Code sign-in.
 * @throws if the name is blank or longer than 80 characters, the folder is not
 *   suitable, or a subscription already uses it.
 */
export const addClaudeSubscription = (
  name: string,
  folder: string | null,
): Promise<ClaudeSubscription> => invoke("add_claude_subscription", { name, folder });

/** Result of `refreshClaudeSubscription`. */
export interface ClaudeRefresh {
  /**
   * Whether a check ran. False: usage was last asked for less than 5 minutes
   * ago, so this is the stored reading.
   */
  checked: boolean;
  /** Seconds since `subscription.reading` was taken; null without a reading. */
  reading_age_seconds: number | null;
  subscription: ClaudeSubscription;
}

/**
 * Takes a new reading if the 5-minute rule allows it, and waits for it. A check
 * that fails still resolves: look at `subscription.last_check`.
 *
 * @throws while this subscription or all syncing is paused.
 */
export const refreshClaudeSubscription = (id: number): Promise<ClaudeRefresh> =>
  invoke("refresh_claude_subscription", { id });

// ── The Claude Code program ────────────────────────────────────────────────

/** State of the installed Claude Code program. */
export interface ClaudeProgram {
  found: boolean;
  path: string | null;
  /** The location the user has set; null if ModelMeter looks for it. */
  custom_path: string | null;
  /** E.g. "2.1.333". */
  version: string | null;
  /** The oldest version that works, e.g. "2.1.273". */
  minimum_version: string;
  /** False also while the version is not known. */
  meets_minimum: boolean;
  /** Why Claude Code cannot be used, as a sentence; null if it can. */
  problem: string | null;
  /**
   * Set while checks of all subscriptions are stopped, for one of two reasons:
   *
   * - Claude Code may have run a usage request as a prompt, which would count
   *   toward the plan: it reported a cost, a model turn or a model's answer.
   * - Two requests in a row, at least 5 minutes apart, did not end in time.
   *   Then one is tried again every hour, and checks resume if it is answered.
   *
   * Checks also resume when Claude Code's version changes, or with
   * `resumeClaudeChecks`. A missing report alone does not stop them; that is an
   * error of the one subscription (`last_check`).
   */
  checks_halted: {
    since: number;
    version: string;
    message: string;
    /**
     * When the next automatic attempt is due (unix seconds UTC); can be a
     * little in the past. Null when there is none, which is the case after a
     * possible prompt run. `message` already names this time.
     */
    next_attempt_at?: number | null;
  } | null;
}

/** Whether Claude Code is installed, where, and whether it can be used. */
export const getClaudeProgram = (): Promise<ClaudeProgram> =>
  invoke("get_claude_program");

/**
 * Sets the location of the Claude Code program; null or blank goes back to
 * finding it. Subscriptions that may be checked are checked afterwards.
 *
 * @throws if there is no Claude Code at that path; nothing is changed then.
 */
export const setClaudeProgramPath = (path: string | null): Promise<ClaudeProgram> =>
  invoke("set_claude_program_path", { path });

/** "Check again" while `checks_halted` is set. Checks resume under the 5-minute rule. */
export const resumeClaudeChecks = (): Promise<ClaudeProgram> =>
  invoke("resume_claude_checks");

// ── Folders and signing in ─────────────────────────────────────────────────

/** Suggested folder for a new subscription. */
export interface ClaudeFolderProposal {
  folder: string;
  /** The folder is already there (say, from a removed subscription) and may still be signed in. */
  exists: boolean;
}

/**
 * Suggests `~/.claude-accounts/<name>`, avoiding folders that subscriptions
 * use. Creates nothing.
 */
export const proposeClaudeFolder = (name: string): Promise<ClaudeFolderProposal> =>
  invoke("propose_claude_folder", { name });

/** The sign-in of a folder, whether or not it is a subscription. */
export interface ClaudeFolderSignIn {
  /** The default Claude Code sign-in was asked for. */
  is_default: boolean;
  folder: string;
  sign_in: ClaudeSignIn;
  /** The subscription that uses this folder ("Added"); null if none. */
  subscription_id: number | null;
  /** Ids of other subscriptions that are signed in to the same account. */
  same_account_as: number[];
  /** A sign-in opened with `openClaudeSignIn` is not completed yet (ends after 15 minutes). */
  sign_in_pending: boolean;
}

/**
 * Asks Claude Code who is signed in. Takes about a second, longer while a
 * check is running; it does not count as a usage check.
 *
 * After `openClaudeSignIn`, call this every few seconds until
 * `sign_in_pending` is false.
 *
 * @param folder absolute path; it may not exist yet. Null: the default sign-in.
 * @throws if the folder is not suitable or Claude Code cannot be used.
 */
export const getClaudeSignIn = (folder: string | null): Promise<ClaudeFolderSignIn> =>
  invoke("get_claude_sign_in", { folder });

/** Result of `openClaudeSignIn`. */
export interface ClaudeOpenedSignIn {
  /**
   * Whether a window with Claude Code's sign-in was opened (Windows only). If
   * not, the user has to run `command` in a terminal.
   */
  opened: boolean;
  folder: string;
  /** Does the same in a terminal; offer it for copying in any case. */
  command: string;
  /** The terminal `command` is written for. */
  shell: "powershell" | "sh";
}

/**
 * Opens Claude Code's own sign-in for a folder, which is created if missing.
 * Also for signing in again: pass `is_default ? null : folder` of the
 * subscription. Once that is done the subscription is checked at once.
 *
 * @throws if the folder is not suitable or Claude Code cannot be used.
 */
export const openClaudeSignIn = (folder: string | null): Promise<ClaudeOpenedSignIn> =>
  invoke("open_claude_sign_in", { folder });

// ── Change event ───────────────────────────────────────────────────────────

/** Payload of the `claude-subscriptions-changed` event. */
export interface ClaudeSubscriptionsChangedEvent {
  /** The subscription; null: possibly several, or the program's state. */
  provider_id: number | null;
}

/**
 * Called when a subscription was added, edited, moved or removed, when a check
 * begins or ends, and when a sign-in or the state of Claude Code changes.
 * Reload with `listClaudeSubscriptions()` (and `getClaudeProgram()` if shown).
 */
export const onClaudeSubscriptionsChanged = (
  handler: (event: ClaudeSubscriptionsChangedEvent) => void,
): Promise<UnlistenFn> =>
  listen<ClaudeSubscriptionsChangedEvent>("claude-subscriptions-changed", (e) =>
    handler(e.payload),
  );

// ── Helpers ────────────────────────────────────────────────────────────────

/** Formats an extra-usage amount: `formatMinorUnits(1840, "USD")` → "$18.40". */
export function formatMinorUnits(amount: number, currency: string): string {
  try {
    const format = new Intl.NumberFormat(undefined, { style: "currency", currency });
    const digits = format.resolvedOptions().maximumFractionDigits ?? 2;
    return format.format(amount / 10 ** digits);
  } catch {
    // Not a currency code.
    return `${(amount / 100).toFixed(2)} ${currency}`;
  }
}

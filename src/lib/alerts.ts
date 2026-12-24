// Budgets & alerts: types, typed invoke wrappers and the change event.
//
// Units used throughout:
// - money: USD
// - percentages: 0–100; usage percentages can exceed 100
// - timestamps: unix seconds, UTC (`new Date(ts * 1000)`)
// - `month_start`, `month_end`, `passes_budget_on` and a spike's `day` are UTC
//   day boundaries: format them with `timeZone: "UTC"`, or users west of UTC
//   see the previous day
// - wall-clock times: local, 24-hour "HH:MM"
//
// Every command rejects with `{ message: string }`; messages about rejected
// input are plain sentences that can be shown as they are.

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import type { SyncErrorKind } from "./types";

// ── Budgets ────────────────────────────────────────────────────────────────

/** A soft monthly limit. ModelMeter only warns; it cannot stop spending. */
export interface Budget {
  id: number;
  /** Provider account it is for; null = the overall budget across API providers. */
  provider_id: number | null;
  /** Monthly limit, USD. Always greater than 0. */
  limit_usd: number;
  /** Percentage of the limit at which to alert, a whole number 1–100. */
  alert_percent: number;
  created_at: number;
  /** When the limit or alert percentage last changed. */
  updated_at: number;
}

/** This month's spend for one scope (an account, or overall) against its budget. */
export interface BudgetStatus {
  /** Provider account; null for the overall scope. */
  provider_id: number | null;
  /** Month-to-date spend, USD. 0 when nothing is stored for this month. */
  spent_usd: number;
  /**
   * Projected spend at month end, USD: month-to-date plus the average of the
   * latest complete days (up to 7) for the time remaining. Available from the
   * 1st on, as it can average over last month's days.
   *
   * Null when an honest figure is not possible: fewer than 3 complete days of
   * cost history, no successful sync in the last 3 days, or — overall only —
   * an included account with spend this month has no projection of its own.
   * For the overall figure, an account whose sync the user has paused counts
   * as its spend so far, with no further spend.
   */
  projected_usd: number | null;
  /** Average daily spend the projection assumes, USD. Null exactly when `projected_usd` is. */
  daily_pace_usd: number | null;
  /**
   * How far the cost data reaches: the last successful sync (overall: the
   * oldest among the included accounts). Null if none has synced.
   */
  data_through: number | null;
  /** The scope's budget; null if it has none, in which case the fields below are null / false. */
  budget: Budget | null;
  /** `spent_usd` as a percentage of the limit. Not capped at 100. */
  percent_used: number | null;
  /** Spend has reached the budget's `alert_percent`. */
  over_alert_threshold: boolean;
  /** Spend is above the limit. */
  over_budget: boolean;
  /** The projection is above the limit. False when there is no projection. */
  projected_over_budget: boolean;
  /**
   * UTC day (its start) on which spend is expected to pass the limit. Null
   * when it already has, is not expected to this month, or there is no
   * projection.
   */
  passes_budget_on: number | null;
}

/** `BudgetStatus` of one provider account, with what is needed to label it. */
export interface ProviderBudgetStatus extends BudgetStatus {
  provider_id: number;
  provider_type: string;
  display_name: string;
  account_label: string | null;
  /** Whether this account counts toward the overall scope. */
  include_in_totals: boolean;
}

/** Everything the budget meters and the budgets table show for the current month. */
export interface BudgetOverview {
  /** When this was computed. */
  as_of: number;
  /** Start of the current UTC calendar month (inclusive). */
  month_start: number;
  /** End of the current UTC calendar month (exclusive), i.e. the start of the next one. */
  month_end: number;
  /** Fraction of the month that has passed, 0–1 (note: not a percentage). */
  month_fraction_elapsed: number;
  /** All API provider accounts with `include_in_totals`. */
  overall: BudgetStatus;
  /**
   * Every account that reports cost in USD, in the user's sort order, with or
   * without a budget. Claude plan and ElevenLabs accounts are not listed;
   * they cannot have budgets.
   */
  providers: ProviderBudgetStatus[];
}

/** Current-month spend, projection and budget for every scope. Reads local data only. */
export const getBudgetOverview = (): Promise<BudgetOverview> =>
  invoke("get_budget_overview");

/**
 * Creates or changes a monthly budget. Resolves to the updated overview;
 * alerts have been re-evaluated by then.
 *
 * @param providerId Account the budget is for, or null for the overall budget.
 * @param limitUsd USD, greater than 0 and at most 1 billion; rounded to cents.
 * @param alertPercent Whole number 1–100. Omitted or null keeps the current
 *   percentage (80 for a new budget).
 * @throws if the account does not exist or does not report cost in USD, or a
 *   value is out of range.
 */
export const setBudget = (
  providerId: number | null,
  limitUsd: number,
  alertPercent?: number | null,
): Promise<BudgetOverview> =>
  invoke("set_budget", { providerId, limitUsd, alertPercent: alertPercent ?? null });

/**
 * Deletes the budget of an account (or the overall one, for null); its open
 * alert resolves. Does nothing if there is none. Resolves to the updated
 * overview.
 */
export const deleteBudget = (providerId: number | null): Promise<BudgetOverview> =>
  invoke("delete_budget", { providerId });

// ── Alerts ─────────────────────────────────────────────────────────────────

/** "critical" = the limit itself is reached (100% or more), not just its alert level. */
export type AlertSeverity = "warning" | "critical";

/**
 * - `active`: show it.
 * - `snoozed`: hidden until `snoozed_until`.
 * - `dismissed`: hidden for good, although the condition may still hold.
 * - `resolved`: the condition no longer holds.
 */
export type AlertState = "active" | "snoozed" | "dismissed" | "resolved";

/** Which rule raised an alert (`rule`) and the numbers behind it. */
export type AlertData =
  | {
      /** Month-to-date spend reached the budget's alert percentage. */
      rule: "budget_threshold";
      budget_id: number;
      spent_usd: number;
      limit_usd: number;
      percent_used: number;
      alert_percent: number;
      /** Null when there is not enough data to project. */
      projected_usd: number | null;
      /** Null exactly when `projected_usd` is. */
      daily_pace_usd: number | null;
      /** See `BudgetStatus.passes_budget_on`. */
      passes_budget_on: number | null;
      month_start: number;
      month_end: number;
    }
  | {
      /**
       * The month-end projection is above the budget. Replaced by
       * `budget_threshold` once that applies, so a budget never has both.
       */
      rule: "projected_overrun";
      budget_id: number;
      spent_usd: number;
      limit_usd: number;
      projected_usd: number;
      /** `projected_usd - limit_usd`. */
      over_by_usd: number;
      daily_pace_usd: number;
      passes_budget_on: number | null;
      month_start: number;
      month_end: number;
    }
  | {
      /** The last complete UTC day cost far more than the days before it. */
      rule: "daily_spike";
      /** Start of the UTC day that spiked. */
      day: number;
      cost_usd: number;
      /** Average daily cost over the `average_days` days before it. */
      average_usd: number;
      /** 7–14. */
      average_days: number;
      /** `cost_usd / average_usd`; null when the average is 0. */
      ratio: number | null;
    }
  | {
      /** A Claude plan limit reached the alert percentage. */
      rule: "plan_limit";
      /** "session" (5-hour), "weekly", or a further limit added later. */
      limit_key: string;
      /** The limit as named in the title, e.g. "session" or "weekly usage". */
      limit_label: string;
      percent_used: number;
      alert_percent: number;
      /** Null when the provider did not say. */
      resets_at: number | null;
    }
  | {
      /** The ElevenLabs credit period reached the alert percentage. */
      rule: "elevenlabs_credits";
      credits_used: number;
      credits_limit: number;
      percent_used: number;
      alert_percent: number;
      resets_at: number | null;
    }
  | {
      /**
       * Several syncs of an account failed in a row, over at least 30 minutes.
       *
       * If the cause is the Claude Code program (missing, too old, does not
       * run, or checks are halted), there is one such alert for all Claude
       * subscriptions together, with `Alert.provider_id` null.
       */
      rule: "sync_failing";
      /** For all subscriptions together: the longest streak among them. */
      consecutive_failures: number;
      failing_since: number;
      /** Same as `Provider.last_error_kind` / `last_error_message`. */
      error_kind: SyncErrorKind | "program" | null;
      error_message: string | null;
    };

export type AlertRule = AlertData["rule"];

/**
 * One alert. It keeps its `id` for as long as the occurrence lasts; title,
 * detail, severity and data are updated in place as the numbers move.
 *
 * The user is notified when it is raised, and once more when its severity
 * rises to "critical", unless they have dismissed it.
 */
export interface Alert {
  id: number;
  state: AlertState;
  severity: AlertSeverity;
  /**
   * Provider account it is about. Null for the overall budget, and for a
   * `sync_failing` alert about the Claude Code program.
   */
  provider_id: number | null;
  /** Short sentence, e.g. "OpenAI is at 85% of its $350 December budget". */
  title: string;
  /** One line with the numbers, e.g. "$296.70 of $350 spent. Projected $431 by Dec 31." */
  detail: string;
  /** Narrow on `data.rule` for the rule's own fields. */
  data: AlertData;
  raised_at: number;
  /** Set only while snoozed. */
  snoozed_until: number | null;
  dismissed_at: number | null;
  resolved_at: number | null;
}

export interface AlertList {
  /** Critical first, then newest first. */
  active: Alert[];
  /** Soonest to return first. */
  snoozed: Alert[];
  /** Dismissed or resolved in the last 30 days, newest first, at most 20. */
  recent: Alert[];
  /** Same as `AlertSettings.paused`. While true, `active` holds only alerts raised before pausing. */
  paused: boolean;
}

/** Active, snoozed and recently closed alerts. */
export const listAlerts = (): Promise<AlertList> => invoke("list_alerts");

/**
 * Dismisses an alert for the rest of its occurrence (this month's budget,
 * this reset window, this failure streak, …). Resolves to the updated alerts.
 *
 * @throws if the alert no longer exists.
 */
export const dismissAlert = (id: number): Promise<AlertList> =>
  invoke("dismiss_alert", { id });

/**
 * Hides an alert for 24 hours. If it still applies then, it becomes active
 * and is notified again. Resolves to the updated alerts.
 *
 * @throws if the alert no longer exists.
 */
export const snoozeAlert = (id: number): Promise<AlertList> =>
  invoke("snooze_alert", { id });

// ── Alert settings ─────────────────────────────────────────────────────────

export interface AlertSettings {
  /**
   * "Pause all alerts": nothing new is raised, no notifications, no tray
   * badge. Alerts already open stay listed and still resolve by themselves.
   */
  paused: boolean;
  /** Spend reaches a budget's alert percentage (set per budget). Default on. */
  budget_threshold: { enabled: boolean };
  /** The month-end projection passes a budget. Default on. */
  projected_overrun: { enabled: boolean };
  /**
   * A day costs more than `multiplier` × the average of the 14 days before it
   * (and at least $1). Multiplier 1.1–100. Default on, 2.
   */
  daily_spike: { enabled: boolean; multiplier: number };
  /**
   * A Claude session or weekly limit reaches `alert_percent` (whole number
   * 1–100; also the "alert at" marker on the plan bars). Default on, 80.
   */
  plan_limits: { enabled: boolean; alert_percent: number };
  /** `alert_percent` (1–100) of the ElevenLabs credit period is used. Default off, 80. */
  elevenlabs_credits: { enabled: boolean; alert_percent: number };
  /**
   * An account failed `failures` syncs in a row (whole number 1–100), the first
   * of them at least 30 minutes ago; paused accounts do not count. One alert
   * per account, or one for all Claude subscriptions together if Claude Code
   * itself fails. Default on, 3.
   */
  sync_failing: { enabled: boolean; failures: number };
  /** Show a system notification for each new alert, and when one becomes critical. Default on. */
  notifications: boolean;
  /** Mark the tray icon while alerts are active. Default on. */
  tray_badge: boolean;
  /**
   * No notifications from `start` until `end`: local time, 24-hour "HH:MM"
   * with two digits each. `end` before `start` runs past midnight; they must
   * differ. Notifications held back are sent afterwards if still relevant.
   * Default off, "22:00" to "07:00".
   */
  quiet_hours: { enabled: boolean; start: string; end: string };
}

/** Alert settings; defaults until saved for the first time. */
export const getAlertSettings = (): Promise<AlertSettings> =>
  invoke("get_alert_settings");

/**
 * Saves all alert settings (always pass the complete object). They apply at
 * once: the rules have been re-evaluated when this resolves.
 *
 * @throws if a value is out of range; nothing is changed then.
 */
export const setAlertSettings = (settings: AlertSettings): Promise<void> =>
  invoke("set_alert_settings", { settings });

// ── Change event ───────────────────────────────────────────────────────────

/** Payload of the `alerts-changed` event. */
export interface AlertsChangedEvent {
  /** Number of active alerts (not snoozed, dismissed or resolved). */
  active_count: number;
}

/**
 * Called whenever the result of `listAlerts()` has changed: an alert was
 * raised, resolved, dismissed or snoozed, returned from a snooze, or its
 * numbers moved. Reload with `listAlerts()`.
 *
 * Budget figures change with every sync, alert or not: refresh
 * `getBudgetOverview()` on `provider-sync-complete` as well.
 */
export const onAlertsChanged = (
  handler: (event: AlertsChangedEvent) => void,
): Promise<UnlistenFn> =>
  listen<AlertsChangedEvent>("alerts-changed", (e) => handler(e.payload));

import { relativeTime } from "../../lib/time";
import {
  type KeyValidation,
  type Provider,
  type ProviderKindMeta,
  type SyncStatus,
} from "../../lib/types";

/** Longest display name / account label the backend accepts. */
export const MAX_NAME_CHARS = 80;

/**
 * Turns a rejected command into a sentence. Tauri 2 invoke errors are plain
 * objects like `{ message: string }`, not Error instances.
 */
export function errorText(e: unknown): string {
  const raw =
    typeof e === "string"
      ? e
      : e && typeof e === "object" && "message" in e
        ? String((e as { message: unknown }).message)
        : "";
  const text = raw.trim() || "Something went wrong";
  const sentence = text[0].toUpperCase() + text.slice(1);
  return /[.!?…]$/.test(sentence) ? sentence : `${sentence}.`;
}

// ── Status ─────────────────────────────────────────────────────────────────

export type ProviderStatus = "healthy" | "failing" | "retrying" | "paused" | "never";

export const STATUS_LABEL: Record<ProviderStatus, string> = {
  healthy: "Healthy",
  failing: "Sync failing",
  retrying: "Retrying shortly",
  paused: "Paused",
  never: "Not synced yet",
};

/**
 * The one state a row's chip shows. A provider the user paused is always
 * "paused", even if its last sync failed: nothing will retry until they
 * resume it. A global pause does not hide a failure that needs fixing.
 */
export function deriveStatus(provider: Provider, sync: SyncStatus | null): ProviderStatus {
  if (provider.sync_paused) return "paused";
  if (provider.last_sync_status === "failed") return "failing";
  if (isWaitingToRetry(sync, provider.id)) return "retrying";
  if (sync?.paused) return "paused";
  return provider.last_sync_status === "ok" ? "healthy" : "never";
}

export function isRunning(sync: SyncStatus | null, id: number): boolean {
  return sync?.providers[id]?.state === "running";
}

/**
 * A sync hit a temporary problem (offline, rate limit) and is tried once more,
 * after half a minute or longer. No event says so and nothing is stored yet.
 */
export function isWaitingToRetry(sync: SyncStatus | null, id: number): boolean {
  return sync?.providers[id]?.state === "waiting_to_retry";
}

/** How often to look at the sync state while a sync is running or waiting to retry. */
export const SYNC_POLL_MS = 1500;

// ── Text ───────────────────────────────────────────────────────────────────

/** "OpenAI · Work": unambiguous when several accounts share a name. */
export function fullName(p: Provider): string {
  return p.account_label ? `${p.display_name} · ${p.account_label}` : p.display_name;
}

export function keyLabel(kind: ProviderKindMeta | undefined): string {
  return (kind?.key_label || "API key").replace(/\bKey\b/g, "key");
}

/** Provider type of Claude subscriptions, which are added on a screen of their own. */
export const CLAUDE = "claude_code";

/** Whether this provider has a key at all (a Claude subscription does not). */
export function usesKey(p: Provider, kind: ProviderKindMeta | undefined): boolean {
  return kind ? kind.key_required : p.provider_type !== CLAUDE;
}

export function addedMonth(unixSecs: number): string {
  return new Date(unixSecs * 1000).toLocaleDateString(undefined, {
    month: "short",
    year: "numeric",
  });
}

/** "Dec 22, 4:10 PM" */
export function shortDateTime(unixSecs: number): string {
  return new Date(unixSecs * 1000).toLocaleString(undefined, {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
}

/** `relativeTime`, but in days once hours stop being readable. */
export function ago(unixSecs: number): string {
  const hours = (Date.now() / 1000 - unixSecs) / 3600;
  return hours < 48 ? relativeTime(unixSecs) : `${Math.floor(hours / 24)}d ago`;
}

// ── Key checks ─────────────────────────────────────────────────────────────

const ANTHROPIC_ADMIN_PREFIX = "sk-ant-admin";

/**
 * A doubt about a key that is still being typed. It never blocks the check:
 * the provider decides.
 */
export function keyWarning(slug: string, key: string): string | null {
  const typed = key.trim();
  if (
    slug === "anthropic" &&
    !ANTHROPIC_ADMIN_PREFIX.startsWith(typed) &&
    !typed.startsWith(ANTHROPIC_ADMIN_PREFIX)
  ) {
    return "This does not look like an Admin API key, which starts with sk-ant-admin. Anthropic refuses a regular API key for usage data.";
  }
  if (slug === "openai" && typed.startsWith("sk-proj-")) {
    return "This looks like a project key. OpenAI refuses project keys for usage data; an admin key is needed.";
  }
  return null;
}

export interface Outcome {
  tone: "ok" | "warn" | "err";
  text: string;
  /** Where to create a suitable key, when that is the fix. */
  docsUrl?: string | null;
}

/** Describes a key check that did not come back valid. */
export function rejectedOutcome(
  result: Exclude<KeyValidation, { status: "valid" }>,
  kind: ProviderKindMeta | undefined,
  prefix = "",
): Outcome {
  if (result.status === "insufficient_permission") {
    // Some hints already spell out the address.
    const url = kind?.key_docs_url;
    return {
      tone: "err",
      text: `${prefix}Insufficient permission: ${result.hint}`,
      docsUrl: url && !result.hint.includes(url.replace(/^https?:\/\//, "")) ? url : null,
    };
  }
  return { tone: "err", text: prefix + errorText(result.reason) };
}

// ── Ordering ───────────────────────────────────────────────────────────────

export function moveId(ids: number[], id: number, toIndex: number): number[] {
  const rest = ids.filter((x) => x !== id);
  rest.splice(Math.max(0, Math.min(toIndex, rest.length)), 0, id);
  return rest;
}

export const sameOrder = (a: number[], b: number[]): boolean =>
  a.length === b.length && a.every((x, i) => x === b[i]);

/**
 * Applies a pending order to the current provider list. Providers the order
 * does not know (just added) go last; ids that no longer exist are dropped.
 */
export function applyOrder(providers: Provider[], order: number[] | null): Provider[] {
  if (!order) return providers;
  const byId = new Map(providers.map((p) => [p.id, p]));
  const known = order.flatMap((id) => byId.get(id) ?? []);
  return [...known, ...providers.filter((p) => !order.includes(p.id))];
}

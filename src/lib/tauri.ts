// Typed wrappers around Tauri invoke calls and event listeners.
// Tauri 2 converts Rust snake_case parameter names to camelCase for the JS
// interface, so all multi-word parameter names must be camelCase here.

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import type {
  Provider,
  KeyValidation,
  Balance,
  UsageSummary,
  SyncStatus,
  ProviderSyncCompleteEvent,
  ProviderKindMeta,
  ElevenLabsState,
  ProviderPatch,
  ProviderDetail,
  DetailGranularity,
} from "./types";

// ── Provider commands ──────────────────────────────────────────────────────

// Every command rejects with `{ message: string }` on failure. Messages
// raised by the provider-management commands below are plain sentences that
// can be shown to the user as they are.

/** All provider accounts, already in the user's sort order. */
export const listProviders = (): Promise<Provider[]> =>
  invoke("list_providers");

/** Static metadata for every supported provider type. */
export const listProviderKinds = (): Promise<ProviderKindMeta[]> =>
  invoke("list_provider_kinds");

/**
 * Adds a provider account and starts its first sync. Resolves to the new
 * provider id; the account is appended to the end of the sort order.
 *
 * The key is stored in the OS keystore under a name unique to this account
 * (other accounts of the same type keep their own keys). It is not validated
 * here — call `validateProviderKey` first. Pass `""` as the key for provider
 * types with `key_required: false`.
 *
 * @param displayName Trimmed by the backend; blank falls back to the type's name.
 * @param accountLabel Optional label (e.g. "Work"); null/omitted/blank = none.
 * @throws if the type is unknown, a required key is blank, or the type has
 *   `allows_multiple: false` and an account already exists. For `claude_code`
 *   this adds the default Claude Code sign-in, which can be added only once.
 */
export const addProvider = (
  providerType: string,
  displayName: string,
  key: string,
  accountLabel: string | null = null,
): Promise<number> =>
  invoke("add_provider", { providerType, displayName, key, accountLabel });

/**
 * Removes a provider account with its usage history and balances, and
 * deletes its own key from the OS keystore (no other account's). Resolves to
 * false if the id does not exist.
 */
export const removeProvider = (id: number): Promise<boolean> =>
  invoke("remove_provider", { id });

/**
 * Checks a key against the provider's API without storing anything. Used
 * before `addProvider`.
 *
 * @throws if the provider could not be reached to decide (network, timeout…).
 */
export const validateProviderKey = (
  providerType: string,
  key: string,
): Promise<KeyValidation> =>
  invoke("validate_provider_key", { providerType, key });

/**
 * Edits a provider's display name, account label, include-in-totals flag
 * and/or paused flag; fields omitted from `patch` are left unchanged.
 * Resolves to the updated provider.
 *
 * Setting `sync_paused: true` stops future syncs of this provider (one in
 * flight finishes); setting it back to false starts a sync straight away.
 *
 * @throws if the provider does not exist or the display name is blank.
 */
export const updateProvider = (id: number, patch: ProviderPatch): Promise<Provider> =>
  invoke("update_provider", { id, patch });

/**
 * Sets the order providers are listed in. `orderedIds` must contain every
 * provider id exactly once. Resolves to all providers in the new order.
 *
 * @throws (changing nothing) if an id is missing, unknown or repeated.
 */
export const reorderProviders = (orderedIds: number[]): Promise<Provider[]> =>
  invoke("reorder_providers", { orderedIds });

/**
 * Replaces a provider's API key. The new key is validated first:
 *
 * - `{ status: "valid" }`: the key is now stored (replacing the old one),
 *   `key_hint` is updated, the failure streak is cleared and a sync has been
 *   started. Synced history is kept.
 * - any other status: nothing was changed; the old key stays in use.
 *
 * @throws if the provider does not exist or takes no key, the key is blank,
 *   or the provider could not be reached to validate it.
 */
export const replaceProviderKey = (id: number, key: string): Promise<KeyValidation> =>
  invoke("replace_provider_key", { id, key });

/**
 * Checks the key currently stored for a provider against the provider's API.
 * Changes nothing (apart from filling in a missing `key_hint`). A key that
 * is missing from the keystore reports `{ status: "invalid" }`. For
 * `claude_code` this checks the sign-in of that subscription instead.
 *
 * @throws if the provider does not exist or could not be reached.
 */
export const testProviderKey = (id: number): Promise<KeyValidation> =>
  invoke("test_provider_key", { id });

// ── Widget query commands ──────────────────────────────────────────────────

export const getLatestBalance = (providerId: number): Promise<Balance | null> =>
  invoke("get_latest_balance", { providerId });

export const getUsageSummary = (
  providerId: number,
  sinceTs: number,
  untilTs: number,
): Promise<UsageSummary> =>
  invoke("get_usage_summary", { providerId, sinceTs, untilTs });

/**
 * Everything the provider detail screen shows for one provider and time
 * range, in a single round trip: continuous bucket list, per-model series
 * and totals, overall totals, prior-period cost and data-freshness markers.
 * See `ProviderDetail` for the field-by-field contract.
 *
 * @param sinceTs Inclusive start, unix seconds UTC. Floored to a UTC bucket boundary.
 * @param untilTs Exclusive end, unix seconds UTC. Rounded up to a UTC bucket boundary.
 * @param granularity "day" or "hour" buckets.
 * @throws if the provider does not exist, the range is empty or reversed, or
 *   it spans more than 2400 buckets (100 days of hourly data).
 */
export const getProviderDetail = (
  providerId: number,
  sinceTs: number,
  untilTs: number,
  granularity: DetailGranularity,
): Promise<ProviderDetail> =>
  invoke("get_provider_detail", { providerId, sinceTs, untilTs, granularity });

// ── App config / settings ─────────────────────────────────────────────────

export interface AppSettings {
  sync_interval_seconds: number;
  retention_max_days: number;
  retention_max_size_mb: number;
  theme: string;
  window_height_px: number | null;
}

export const getConfig = (): Promise<AppSettings> =>
  invoke("get_config");

export const setConfig = (args: AppSettings): Promise<void> =>
  invoke("set_config", { args });

// ── Sync commands ──────────────────────────────────────────────────────────

/**
 * Starts a sync of every provider that is not individually paused. Calls
 * within 30 seconds of the previous one are silently ignored.
 *
 * @throws if sync is paused globally.
 */
export const triggerSyncAll = (): Promise<void> =>
  invoke("trigger_sync_all");

/**
 * Starts a sync of one provider now (no cooldown; folded into a sync of that
 * provider already in flight). The outcome arrives as a
 * `provider-sync-complete` event.
 *
 * @throws if sync is paused globally, this provider is paused, or the id is unknown.
 */
export const triggerSyncProvider = (id: number): Promise<void> =>
  invoke("trigger_sync_provider", { id });

/** Current sync engine state, including when the next scheduled sync is due. */
export const getSyncStatus = (): Promise<SyncStatus> =>
  invoke("get_sync_status");

// ── ElevenLabs subscription + daily credits ────────────────────────────────

/**
 * ElevenLabs dashboard card data for one account: the live subscription
 * snapshot (fetched with that account's own key) plus daily credit history
 * over `[sinceTs, untilTs)`.
 *
 * @throws if `providerId` is not an ElevenLabs account or the API call fails.
 */
export const getElevenLabsState = (
  providerId: number,
  sinceTs: number,
  untilTs: number,
): Promise<ElevenLabsState> =>
  invoke("get_elevenlabs_state", { providerId, sinceTs, untilTs });

// ── Event listeners ────────────────────────────────────────────────────────

export const onProviderSyncComplete = (
  handler: (event: ProviderSyncCompleteEvent) => void,
): Promise<UnlistenFn> =>
  listen<ProviderSyncCompleteEvent>("provider-sync-complete", (e) => handler(e.payload));

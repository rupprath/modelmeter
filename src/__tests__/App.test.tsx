import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import App from "../App";
import * as alerts from "../lib/alerts";
import * as subscriptions from "../lib/subscriptions";
import * as tauri from "../lib/tauri";
import type { Provider, SyncStatus } from "../lib/types";

vi.mock("../lib/tauri");
vi.mock("../lib/subscriptions");
vi.mock("../lib/alerts");
vi.mock("../lib/theme", () => ({
  applyThemePref: vi.fn(),
  emitThemeChanged: vi.fn(),
  onThemeChanged: async () => () => {},
}));
vi.mock("@tauri-apps/api/app", () => ({ getVersion: async () => "1.0" }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ isMaximized: async () => false, onResized: async () => () => {} }),
}));
const mocked = vi.mocked(tauri);
const mockedSubs = vi.mocked(subscriptions);
const mockedAlerts = vi.mocked(alerts);

const now = Math.floor(Date.now() / 1000);
const provider = (id: number, display_name: string, over: Partial<Provider> = {}): Provider => ({
  id,
  provider_type: "openai",
  display_name,
  account_label: null,
  sort_order: id,
  include_in_totals: true,
  sync_paused: false,
  key_hint: "4f2a",
  last_sync_attempted_at: now,
  last_sync_succeeded_at: now,
  last_sync_status: "ok",
  last_error_kind: null,
  last_error_message: null,
  last_error_detail: null,
  failing_since: null,
  consecutive_failures: 0,
  created_at: 1,
  ...over,
});
const status = (over: Partial<SyncStatus> = {}): SyncStatus => ({
  paused: false,
  last_tick_at: null,
  next_sync_at: null,
  interval_seconds: 900,
  indicator: "green",
  providers: {},
  ...over,
});

let emitSync: () => void;
let emitSubscriptions: () => void;

/** Collects the handlers of an event; the returned function sends it to all of them. */
function events<E>(mock: { mockImplementation: (f: (h: (e: E) => void) => Promise<() => void>) => unknown }, payload: E) {
  const handlers = new Set<(e: E) => void>();
  mock.mockImplementation(async (h) => {
    handlers.add(h);
    return () => void handlers.delete(h);
  });
  return () => handlers.forEach((h) => h(payload));
}

beforeEach(() => {
  vi.resetAllMocks();
  window.matchMedia = vi.fn().mockReturnValue({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
  emitSync = events(mocked.onProviderSyncComplete, {
    provider_id: 1, status: "succeeded", reason: null, error_kind: null, message: null, timestamp: now,
  });
  emitSubscriptions = events(mockedSubs.onClaudeSubscriptionsChanged, { provider_id: null });
  mocked.getConfig.mockResolvedValue({
    sync_interval_seconds: 900, retention_max_days: 90, retention_max_size_mb: 1024, theme: "system", window_height_px: null,
  });
  mocked.listProviders.mockResolvedValue([]);
  mocked.listProviderKinds.mockResolvedValue([]);
  mocked.getSyncStatus.mockResolvedValue(status());
  mocked.getLatestBalance.mockResolvedValue(null);
  // The dashboard's 90-day request gets an empty answer; the detail screen's stays pending.
  mocked.getProviderDetail.mockImplementation((_, since, until) =>
    until - since === 90 * 86400
      ? Promise.resolve({ buckets: [], models: [] } as never)
      : new Promise(() => {}),
  );
  mockedSubs.listClaudeSubscriptions.mockResolvedValue([]);
  mockedSubs.getClaudeProgram.mockReturnValue(new Promise(() => {}));
  mockedAlerts.onAlertsChanged.mockResolvedValue(() => {});
  mockedAlerts.listAlerts.mockResolvedValue({ active: [], snoozed: [], recent: [], paused: false });
  mockedAlerts.getAlertSettings.mockReturnValue(new Promise(() => {}));
  mockedAlerts.getBudgetOverview.mockReturnValue(new Promise(() => {}));
});

const button = (name: string | RegExp) => screen.getByRole("button", { name });

describe("App", () => {
  it("offers both ways forward on the empty dashboard", async () => {
    const user = userEvent.setup();
    render(<App />);
    expect(await screen.findByText("No providers configured")).toBeInTheDocument();
    await user.click(await screen.findByRole("link", { name: /Add a Claude subscription/ }));
    expect(screen.getByRole("heading", { level: 1, name: "Add a Claude subscription" })).toBeInTheDocument();
    await user.click(button("Dashboard"));
    await user.click(screen.getByRole("link", { name: /Add an API provider/ }));
    expect(screen.getByRole("heading", { level: 1, name: "Providers" })).toBeInTheDocument();
  });

  it("opens every screen", async () => {
    mocked.listProviders.mockResolvedValue([provider(1, "OpenAI")]);
    const user = userEvent.setup();
    render(<App />);
    await user.click(await screen.findByRole("button", { name: "OpenAI: open details" }));
    expect(screen.getByRole("heading", { level: 1, name: "OpenAI" })).toBeInTheDocument();
    await user.click(button(/^Alerts/));
    expect(screen.getByRole("heading", { level: 1, name: "Alerts" })).toBeInTheDocument();
    await user.click(button("Settings"));
    expect(await screen.findByRole("button", { name: "Dark" })).toBeInTheDocument();
    await user.click(button("Add provider"));
    expect(screen.getByText("OpenAI")).toBeInTheDocument();
  });

  it.each([
    ["a finished sync", () => emitSync()],
    ["a change of the Claude subscriptions", () => emitSubscriptions()],
  ])("reloads the provider list after %s", async (_, emit) => {
    render(<App />);
    await screen.findByText("No providers configured");
    mocked.listProviders.mockResolvedValue([provider(1, "OpenAI")]);
    await act(async () => emit());
    expect(await screen.findByRole("button", { name: "OpenAI: open details" })).toBeInTheDocument();
  });

  it("does not let a slow older sync state replace a newer one", async () => {
    mocked.listProviders.mockResolvedValue([provider(1, "OpenAI")]);
    render(<App />);
    expect(await screen.findByText(/^synced just now/)).toBeInTheDocument();
    let finish!: (s: SyncStatus) => void;
    mocked.getSyncStatus.mockReturnValueOnce(new Promise((resolve) => (finish = resolve)));
    await act(async () => emitSync());
    await act(async () => emitSync());
    await act(async () => finish(status({ indicator: "spinner" })));
    await waitFor(() => expect(screen.getByText(/^synced just now/)).toBeInTheDocument());
    expect(screen.queryByText(/^syncing…/)).not.toBeInTheDocument();
  });
});

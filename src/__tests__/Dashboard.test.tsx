import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter } from "react-router-dom";

import { Dashboard } from "../pages/Dashboard";
import { getLatestBalance, getProviderDetail, getUsageSummary } from "../lib/tauri";
import type { Provider, ProviderDetail, SyncStatus } from "../lib/types";

// ── Mocks ────────────────────────────────────────────────────────────────────

vi.mock("../lib/tauri", () => ({
  getElevenLabsState: vi.fn(),
  getLatestBalance: vi.fn(),
  getProviderDetail: vi.fn(),
  getUsageSummary: vi.fn(),
}));
vi.mock("../components/alerts/useBudgetOverview", () => ({
  useBudgetOverview: () => ({ data: null }),
}));
vi.mock("../components/alerts/AlertBanner", () => ({ AlertBanner: () => null }));
vi.mock("../components/subscriptions/SubscriptionsSection", () => ({ SubscriptionsSection: () => null }));

const detailMock = vi.mocked(getProviderDetail);

// ── Sample data ──────────────────────────────────────────────────────────────

const DAY = 86400;
const NOW = Date.UTC(2026, 11, 24, 15, 30);
const TODAY = Date.UTC(2026, 11, 24) / 1000;
const SINCE = TODAY - 89 * DAY;

const provider = (id: number, display_name: string, over: Partial<Provider> = {}): Provider => ({
  id,
  provider_type: "openai",
  display_name,
  account_label: null,
  sort_order: id,
  include_in_totals: true,
  sync_paused: false,
  key_hint: "4f2a",
  last_sync_attempted_at: null,
  last_sync_succeeded_at: null,
  last_sync_status: "ok",
  last_error_kind: null,
  last_error_message: null,
  last_error_detail: null,
  failing_since: null,
  consecutive_failures: 0,
  created_at: 1,
  ...over,
});

/** A detail answer whose models cost the given amounts `daysAgo` days before today. */
function detail(...models: Record<number, number>[]): ProviderDetail {
  const buckets = Array.from({ length: 90 }, (_, i) => SINCE + i * DAY);
  return {
    buckets,
    models: models.map((costs, m) => ({
      model: `model-${m}`,
      series: { cost_usd: buckets.map((_, i) => costs[89 - i] ?? 0) },
    })),
  } as ProviderDetail;
}

// Two models: today, 6 days ago (last bar of 7d), 7 days ago, 29 and 30 days ago.
const FIRST = () => detail({ 0: 1, 6: 2, 7: 4 }, { 0: 8, 29: 16, 30: 32 });
const SECOND = () => detail({ 0: 100 });

const ui = (providers: Provider[], syncStatus: SyncStatus | null = null) => (
  <MemoryRouter>
    <Dashboard providers={providers} syncStatus={syncStatus} />
  </MemoryRouter>
);

const card = (name: string) =>
  screen.getByRole("button", { name: `${name}: open details` }).closest<HTMLElement>(".sv-card")!;
const aggregate = () => screen.getByText("All API Providers").closest<HTMLElement>(".sv-agg")!;
const headTotal = (el: HTMLElement) => el.querySelector(".sv-totals-amount")?.textContent;
const usd = (v: number) =>
  new Intl.NumberFormat(undefined, { style: "currency", currency: "USD" }).format(v);

const two = [provider(1, "First"), provider(2, "Second", { provider_type: "anthropic" })];

beforeEach(() => {
  vi.resetAllMocks();
  vi.spyOn(Date, "now").mockReturnValue(NOW);
  detailMock.mockImplementation(async (id) => (id === 1 ? FIRST() : SECOND()));
});
afterEach(() => vi.restoreAllMocks());

// ── Tests ────────────────────────────────────────────────────────────────────

describe("Dashboard API providers", () => {
  it("asks once per provider for 90 UTC days", async () => {
    render(ui(two));
    await screen.findByText("All API Providers");
    expect(detailMock.mock.calls).toEqual([
      [1, SINCE, TODAY + DAY, "day"],
      [2, SINCE, TODAY + DAY, "day"],
    ]);
    expect(getUsageSummary).not.toHaveBeenCalled();
    expect(getLatestBalance).not.toHaveBeenCalled();
  });

  it("switches periods without asking again", async () => {
    const user = userEvent.setup();
    render(ui(two));
    await screen.findByText("All API Providers");
    for (const [days, first] of [[7, 11], [14, 15], [30, 31], [90, 63]]) {
      await user.click(screen.getByRole("button", { name: `${days}d` }));
      expect(headTotal(card("First"))).toBe(usd(first));
      expect(headTotal(aggregate())).toBe(usd(first + 100));
    }
    expect(detailMock).toHaveBeenCalledTimes(2);
  });

  it("leaves a provider excluded from totals out of the aggregate", async () => {
    render(ui([two[0], { ...two[1], include_in_totals: false }]));
    await screen.findByText("All API Providers");
    expect(headTotal(card("Second"))).toBe(usd(100));
    expect(headTotal(aggregate())).toBe(usd(31));
  });

  it("shows a failed provider as failed, not as zero, and keeps the others", async () => {
    detailMock.mockImplementation(async (id) => {
      if (id === 2) throw { message: "database is locked" };
      return FIRST();
    });
    render(ui(two));
    await screen.findByText("All API Providers");
    expect(headTotal(card("First"))).toBe(usd(31));
    expect(headTotal(aggregate())).toBe(usd(31));
    const failed = card("Second");
    expect(within(failed).getByText(/Could not load spend\. Database is locked/)).toBeInTheDocument();
    expect(within(failed).queryByText(usd(0))).not.toBeInTheDocument();
    expect(failed.querySelector("svg.sv-chart, .sv-chart-wrap")).toBeNull();
  });

  it.each([
    [[2], "Not including 1 provider whose spend could not be loaded."],
    [[2, 3], "Not including 2 providers whose spend could not be loaded."],
  ])("says how many providers the aggregate leaves out (failed: %j)", async (failing, note) => {
    detailMock.mockImplementation(async (id) => {
      if (failing.includes(id)) throw { message: "database is locked" };
      return FIRST();
    });
    render(ui([...two, provider(3, "Third")].slice(0, Math.max(...failing))));
    await screen.findByText("All API Providers");
    expect(within(aggregate()).getByText(note)).toBeInTheDocument();
    expect(headTotal(aggregate())).toBe(usd(31));
    expect(aggregate().querySelector(".sv-chart-wrap")).not.toBeNull();
  });

  it("shows no amount when every counted provider failed", async () => {
    detailMock.mockImplementation(async (id) => {
      if (id !== 3) throw { message: "database is locked" };
      return SECOND();
    });
    // The one that loaded is excluded from totals, so it does not count.
    render(ui([...two, provider(3, "Third", { include_in_totals: false })]));
    await screen.findByText("All API Providers");
    const agg = aggregate();
    expect(within(agg).getByText("Could not load spend for any provider.")).toBeInTheDocument();
    expect(headTotal(agg)).toBeUndefined();
    expect(agg.querySelector(".sv-chart-wrap")).toBeNull();
    expect(within(agg).queryByText(/Not including/)).not.toBeInTheDocument();
  });

  it("places days by bucket time when the answer is shorter", async () => {
    const short = SECOND();
    short.buckets = short.buckets.slice(-3);
    short.models[0].series.cost_usd = [5, 0, 0];
    detailMock.mockResolvedValue(short);
    const user = userEvent.setup();
    render(ui([two[0]]));
    await screen.findByText("All API Providers");
    await user.click(screen.getByRole("button", { name: "7d" }));
    expect(headTotal(card("First"))).toBe(usd(5));
    expect(within(card("First")).getByText("Last 24 h").nextElementSibling?.textContent).toBe(usd(0));
  });

  it("ignores a slow older load that finishes after a newer one", async () => {
    let finishOld!: (d: ProviderDetail) => void;
    detailMock.mockReturnValueOnce(new Promise((resolve) => (finishOld = resolve)));
    const tick = (last_tick_at: number) => ({ last_tick_at, indicator: "green" }) as SyncStatus;
    const { rerender } = render(ui([two[0]], tick(1)));
    detailMock.mockResolvedValue(SECOND());
    rerender(ui([two[0]], tick(2)));
    await screen.findByText("All API Providers");
    await act(async () => finishOld(FIRST()));
    expect(headTotal(card("First"))).toBe(usd(100));
  });

  it("draws the aggregate chart in the theme's text colour", async () => {
    render(ui(two));
    await screen.findByText("All API Providers");
    const fills = [...aggregate().querySelectorAll("rect")].map((r) => r.getAttribute("fill"));
    expect(fills).toHaveLength(30);
    expect(new Set(fills)).toEqual(new Set(["var(--mm-text)"]));
  });
});

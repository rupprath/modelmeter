import { describe, it, expect, vi, beforeEach } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { MemoryRouter, Route, Routes } from "react-router-dom";

import { ProviderDetail } from "../pages/ProviderDetail";
import { buildChart } from "../components/detail/format";
import { StackedBars } from "../components/detail/StackedBars";
import { getProviderDetail, getSyncStatus, triggerSyncProvider } from "../lib/tauri";
import type {
  DetailGranularity,
  ModelDetail,
  Provider,
  ProviderDetail as Detail,
  ProviderSyncCompleteEvent,
  SyncStatus,
  WorkerState,
} from "../lib/types";

// ── Mocks ────────────────────────────────────────────────────────────────────

const listeners = vi.hoisted(() => new Set<(e: unknown) => void>());

vi.mock("../lib/tauri", () => ({
  getProviderDetail: vi.fn(),
  triggerSyncProvider: vi.fn().mockResolvedValue(undefined),
  getSyncStatus: vi.fn().mockResolvedValue(null),
  onProviderSyncComplete: vi.fn((handler: (e: unknown) => void) => {
    listeners.add(handler);
    return Promise.resolve(() => listeners.delete(handler));
  }),
}));

// ── Sample data ──────────────────────────────────────────────────────────────

const DAY = 86400;
const SINCE = Date.UTC(2026, 10, 24) / 1000;

function model(name: string, cost: number, requests: number | null, buckets: number): ModelDetail {
  const spread = (v: number) => Array.from({ length: buckets }, () => v / buckets);
  return {
    model: name,
    totals: {
      cost_usd: cost,
      input_tokens: 2_000_000,
      output_tokens: name === "embed" ? null : 500_000,
      cache_creation_tokens: null,
      cache_read_tokens: null,
      requests,
    },
    cost_share: cost / 100,
    series: {
      cost_usd: spread(cost),
      tokens: spread(2_500_000),
      input_tokens: spread(2_000_000),
      output_tokens: spread(500_000),
      requests: spread(requests ?? 0),
    },
  };
}

function detail(granularity: DetailGranularity = "day", over: Partial<Detail> = {}): Detail {
  const days = 30;
  const width = granularity === "day" ? DAY : 3600;
  const n = (days * DAY) / width;
  const models = [model("gpt-big", 75, 1200, n), model("", 25, null, n)];
  if (granularity === "hour") for (const m of models) m.series.cost_usd.fill(0);
  return {
    provider_id: 1,
    granularity,
    bucket_seconds: width,
    since: SINCE,
    until: SINCE + days * DAY,
    buckets: Array.from({ length: n }, (_, i) => SINCE + i * width),
    models,
    totals: {
      cost_usd: 100,
      input_tokens: 4_000_000,
      output_tokens: 500_000,
      cache_creation_tokens: null,
      cache_read_tokens: null,
      requests: 1200,
    },
    days,
    avg_cost_per_day_usd: 100 / days,
    prior: { since: SINCE - days * DAY, until: SINCE, cost_usd: 80 },
    available_metrics: ["cost", "tokens", "requests"],
    hourly_metrics: ["tokens", "requests"],
    cost_data_through: SINCE + 29 * DAY,
    usage_data_through: SINCE + 29 * DAY + 3600 * 15,
    earliest_data_at: SINCE - 200 * DAY,
    last_sync_succeeded_at: 1,
    last_sync_attempted_at: 1,
    last_sync_status: "ok",
    ...over,
  };
}

function provider(over: Partial<Provider> = {}): Provider {
  const now = Math.floor(Date.now() / 1000);
  return {
    id: 1,
    provider_type: "openai",
    display_name: "OpenAI",
    account_label: "Work",
    sort_order: 0,
    include_in_totals: true,
    sync_paused: false,
    key_hint: "4f2a",
    last_sync_attempted_at: now - 120,
    last_sync_succeeded_at: now - 120,
    last_sync_status: "ok",
    last_error_kind: null,
    last_error_message: null,
    last_error_detail: null,
    failing_since: null,
    consecutive_failures: 0,
    created_at: 1,
    ...over,
  };
}

const status: SyncStatus = {
  paused: false,
  last_tick_at: null,
  next_sync_at: null,
  interval_seconds: 900,
  indicator: "green",
  providers: {},
};

function renderScreen(
  providers: Provider[] = [provider()],
  { path = "/provider/1", syncStatus = status }: { path?: string; syncStatus?: SyncStatus } = {},
) {
  return render(
    <MemoryRouter initialEntries={[path]}>
      <Routes>
        <Route path="/" element={<div>dashboard page</div>} />
        <Route path="/provider/:id" element={<ProviderDetail providers={providers} syncStatus={syncStatus} />} />
      </Routes>
    </MemoryRouter>,
  );
}

const button = (name: string | RegExp) => screen.getByRole("button", { name });
const loaded = () => screen.findByRole("table");

beforeEach(() => {
  listeners.clear();
  vi.mocked(getProviderDetail).mockReset();
  vi.mocked(getProviderDetail).mockImplementation((_id, _s, _u, g) => Promise.resolve(detail(g)));
  vi.mocked(triggerSyncProvider).mockClear();
});

// ── Tests ─────────────────────────────────────────────────────────────────────

describe("ProviderDetail", () => {
  it("renders header, stats and table from one call", async () => {
    renderScreen();
    const table = await loaded();

    expect(screen.getByRole("heading", { level: 1, name: "OpenAI" })).toBeInTheDocument();
    expect(screen.getByText(/Admin key ••••4f2a/)).toBeInTheDocument();
    expect(screen.getByText(/synced 2m ago/)).toBeInTheDocument();

    const summary = screen.getByRole("region", { name: "Summary" });
    expect(within(summary).getByText("Spend, last 30 days")).toBeInTheDocument();
    expect(within(summary).getByText("$100.00")).toBeInTheDocument();
    expect(within(summary).getByText("$3.33")).toBeInTheDocument();
    expect(within(summary).getByText("+25%")).toBeInTheDocument();

    expect(within(table).getByRole("columnheader", { name: "Model" })).toBeInTheDocument();
    expect(within(table).getByRole("rowheader", { name: "gpt-big" })).toBeInTheDocument();
    expect(within(table).getByRole("rowheader", { name: "Unattributed usage" })).toBeInTheDocument();
    expect(within(table).getByRole("row", { name: /^Total/ })).toHaveTextContent("$100.00");
    expect(within(table).getByText("75%")).toBeInTheDocument();

    expect(getProviderDetail).toHaveBeenCalledTimes(1);
    const [id, since, until, granularity] = vi.mocked(getProviderDetail).mock.calls[0];
    expect([id, until - since, until % DAY, granularity]).toEqual([1, 30 * DAY, 0, "day"]);
  });

  it("loads the chosen period and offers no Month tab", async () => {
    renderScreen();
    await loaded();
    expect(screen.queryByRole("button", { name: "Month" })).not.toBeInTheDocument();

    fireEvent.click(button("90d"));
    await waitFor(() => expect(getProviderDetail).toHaveBeenCalledTimes(2));
    const [, since, until] = vi.mocked(getProviderDetail).mock.calls[1];
    expect(until - since).toBe(90 * DAY);
  });

  it("switches metric, and disables cost while hourly", async () => {
    renderScreen();
    await loaded();

    fireEvent.click(button("Requests"));
    expect(screen.getByRole("heading", { name: "Daily requests by model" })).toBeInTheDocument();
    fireEvent.click(button("Cost"));
    expect(screen.getByRole("heading", { name: "Daily spend by model" })).toBeInTheDocument();

    fireEvent.click(button("Hourly"));
    await screen.findByRole("heading", { name: "Hourly tokens by model" });
    expect(vi.mocked(getProviderDetail).mock.calls[1][3]).toBe("hour");
    expect(button("Cost")).toHaveAttribute("aria-disabled", "true");
    expect(button("Tokens")).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByText(/Cost is reported per day/)).toBeInTheDocument();
    fireEvent.click(button("Cost"));
    expect(screen.getByRole("heading", { name: "Hourly tokens by model" })).toBeInTheDocument();

    // Back to daily, the earlier choice of cost returns.
    fireEvent.click(button("Daily"));
    await screen.findByRole("heading", { name: "Daily spend by model" });
    expect(screen.queryByText(/Cost is reported per day/)).not.toBeInTheDocument();
  });

  it("offers only available metrics, and hourly only when something is hourly", async () => {
    vi.mocked(getProviderDetail).mockResolvedValue(
      detail("day", { available_metrics: ["cost", "tokens"], hourly_metrics: [] }),
    );
    renderScreen();
    await loaded();
    expect(screen.queryByRole("button", { name: "Requests" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Hourly" })).not.toBeInTheDocument();
  });

  it("shows unreported figures as a dash, not zero", async () => {
    const data = detail();
    data.totals.requests = null;
    data.totals.output_tokens = null;
    data.models[0].totals.requests = null;
    vi.mocked(getProviderDetail).mockResolvedValue(data);
    renderScreen();
    const table = await loaded();

    const total = within(table).getByRole("row", { name: /^Total/ });
    const cells = within(total).getAllByRole("cell");
    expect(cells[0]).toHaveTextContent("–not reported");
    expect(cells[2]).toHaveTextContent("–not reported");
    expect(cells[0]).not.toHaveTextContent("0");
  });

  it("hides the change when the prior period has no cost", async () => {
    vi.mocked(getProviderDetail).mockResolvedValue(
      detail("day", { prior: { since: 0, until: SINCE, cost_usd: null } }),
    );
    renderScreen();
    await loaded();
    expect(screen.queryByText(/vs\. prior/)).not.toBeInTheDocument();
  });

  it("reads out a bar's date and per-model values from the keyboard", async () => {
    renderScreen();
    await loaded();
    const chart = screen.getByRole("slider");
    fireEvent.focus(chart);
    fireEvent.keyDown(chart, { key: "Home" });
    expect(chart).toHaveAttribute("aria-valuenow", "0");
    expect(chart.getAttribute("aria-valuetext")).toMatch(/total \$3\.33; gpt-big \$2\.50, Unattributed usage \$0\.83/);
    expect(document.querySelector(".pd-tip")).toHaveTextContent("gpt-big");
  });

  it("shows an empty state that points to Sync", async () => {
    vi.mocked(getProviderDetail).mockResolvedValue(detail("day", { models: [] }));
    renderScreen();
    expect(await screen.findByText("No usage data for the last 30 days")).toBeInTheDocument();
    expect(screen.queryByRole("table")).not.toBeInTheDocument();
    fireEvent.click(button("Sync now"));
    expect(triggerSyncProvider).toHaveBeenCalledWith(1);
  });

  it("shows an error with a working retry", async () => {
    vi.mocked(getProviderDetail).mockRejectedValueOnce({ message: "database is locked" });
    renderScreen();
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Couldn't load usage for this provider.");
    expect(alert).toHaveTextContent("database is locked");

    fireEvent.click(button("Retry"));
    await loaded();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("syncs only this provider and reloads when its sync completes", async () => {
    renderScreen();
    await loaded();
    fireEvent.click(button("Sync"));
    expect(triggerSyncProvider).toHaveBeenCalledWith(1);
    expect(button("Syncing…")).toHaveAttribute("aria-disabled", "true");

    const complete = (provider_id: number) =>
      act(() => {
        const event: ProviderSyncCompleteEvent = {
          provider_id,
          status: "succeeded",
          reason: null,
          error_kind: null,
          message: null,
          timestamp: 1,
        };
        listeners.forEach((l) => l(event));
      });

    await complete(2);
    expect(button("Syncing…")).toBeInTheDocument();
    expect(getProviderDetail).toHaveBeenCalledTimes(1);

    await complete(1);
    expect(button("Sync")).toBeInTheDocument();
    await waitFor(() => expect(getProviderDetail).toHaveBeenCalledTimes(2));
  });

  it("shows a wait for a retry as its own state, and can sync meanwhile", async () => {
    const at = (state: WorkerState): SyncStatus => ({ ...status, providers: { 1: { state } } });
    vi.mocked(getSyncStatus).mockResolvedValue(at("waiting_to_retry"));
    try {
      renderScreen([provider()], { syncStatus: at("running") });
      await loaded();
      expect(screen.getByText(/^Temporary problem, retrying shortly/)).toBeInTheDocument();
      expect(screen.getByText("retrying shortly")).toBeInTheDocument(); // next sync
      expect(document.querySelector(".pd-dot")).not.toHaveClass("ok");
      expect(button("Sync")).not.toHaveAttribute("aria-disabled");

      // The sync that is asked for now runs into the same problem.
      fireEvent.click(button("Sync"));
      expect(triggerSyncProvider).toHaveBeenCalledWith(1);
      expect(button("Syncing…")).toBeInTheDocument();
      expect(await screen.findByRole("button", { name: "Sync" })).not.toHaveAttribute("aria-disabled");

      vi.mocked(getSyncStatus).mockResolvedValue(at("running"));
      expect(await screen.findByRole("button", { name: "Syncing…" }, { timeout: 3000 })).toBeInTheDocument();
      expect(screen.queryByText(/retrying shortly/)).not.toBeInTheDocument();
    } finally {
      vi.mocked(getSyncStatus).mockResolvedValue(null as never);
    }
  });

  it("disables Sync, with a reason, while paused", async () => {
    renderScreen([provider({ sync_paused: true })]);
    await loaded();
    expect(button("Sync")).toHaveAttribute("aria-disabled", "true");
    expect(button("Sync")).toHaveAttribute("title", "Syncing is paused for this provider");
    fireEvent.click(button("Sync"));
    expect(triggerSyncProvider).not.toHaveBeenCalled();
  });

  it("shows why the last sync failed", async () => {
    renderScreen([
      provider({ last_sync_status: "failed", last_error_message: "The key was rejected." }),
    ]);
    await loaded();
    expect(screen.getByText("The key was rejected.")).toBeInTheDocument();
    expect(screen.getByText(/· Failed/)).toBeInTheDocument();
  });

  it("goes back to the dashboard for an unknown provider", () => {
    renderScreen([provider()], { path: "/provider/99" });
    expect(screen.getByText("dashboard page")).toBeInTheDocument();
    expect(getProviderDetail).not.toHaveBeenCalled();
  });
});

describe("StackedBars in a chart that scrolls", () => {
  const N = 720;
  const VIEW = 600;
  const PLOT = N * 3;

  /** Gives the chart a layout, and sends "scroll" after a change like a browser does. */
  function chart() {
    const buckets = Array.from({ length: N }, (_, i) => SINCE + i * 3600);
    render(
      <StackedBars
        buckets={buckets}
        series={[{ key: "a", label: "a", color: "red", values: buckets.map(() => 1) }]}
        metric="tokens"
        granularity="hour"
        label="Hourly tokens"
      />,
    );
    const plot = screen.getByRole("slider");
    const scroller = plot.parentElement!;
    let left = PLOT - VIEW;
    let moved = false;
    Object.defineProperty(scroller, "clientWidth", { value: VIEW });
    Object.defineProperty(plot, "clientWidth", { value: PLOT });
    Object.defineProperty(scroller, "scrollLeft", {
      get: () => left,
      set: (v: number) => {
        const next = Math.max(0, Math.min(PLOT - VIEW, v));
        moved ||= next !== left;
        left = next;
      },
    });
    plot.getBoundingClientRect = () => ({ left: -left, width: PLOT }) as DOMRect;
    const settle = () => {
      if (moved) fireEvent.scroll(scroller);
      moved = false;
    };
    const press = (key: string) => {
      fireEvent.keyDown(plot, { key });
      settle();
      return Number(plot.getAttribute("aria-valuenow"));
    };
    const inView = (i: number) => {
      const x = ((i + 0.5) / N) * PLOT;
      return x >= left && x <= left + VIEW;
    };
    return { plot, press, settle, inView, left: () => left, userScroll: (v: number) => {
      scroller.scrollLeft = v;
      settle();
    } };
  }
  const tip = () => document.querySelector(".pd-tip");

  it("walks every bar with the arrow keys, Home and End, keeping it in view", () => {
    const { plot, press, inView } = chart();
    fireEvent.focus(plot);
    for (let i = N - 2; i >= 0; i--) {
      expect(press("ArrowLeft")).toBe(i);
      expect(inView(i)).toBe(true);
    }
    expect(press("End")).toBe(N - 1);
    expect(inView(N - 1)).toBe(true);
    expect(press("Home")).toBe(0);
    expect(inView(0)).toBe(true);
    expect(tip()).toBeInTheDocument();
    expect(press("ArrowRight")).toBe(1);
  });

  it("stays where it is when focused by a click, and goes on from the bar clicked", () => {
    const { plot, press, settle, left, userScroll } = chart();
    userScroll(300);
    fireEvent.mouseDown(plot, { clientX: 31, clientY: 5 });
    fireEvent.focus(plot);
    settle();
    expect(left()).toBe(300);
    expect(press("ArrowLeft")).toBe(109); // bar 110 is at 300 + 31 px
    // Later, focus from the keyboard starts at the newest bar as before.
    fireEvent.blur(plot);
    fireEvent.focus(plot);
    settle();
    expect(left()).toBe(PLOT - VIEW);
  });

  it("ignores a resting pointer that the chart scrolls under, but not the user's scrolling", () => {
    const { plot, press, userScroll } = chart();
    fireEvent.mouseMove(plot, { clientX: 31, clientY: 5 });
    expect(press("Home")).toBe(0);
    fireEvent.mouseMove(plot, { clientX: 31, clientY: 5 });
    expect(plot).toHaveAttribute("aria-valuenow", "0");
    userScroll(900);
    expect(tip()).not.toBeInTheDocument();
    fireEvent.mouseMove(plot, { clientX: 31, clientY: 5 });
    expect(plot).toHaveAttribute("aria-valuenow", "310");
  });
});

describe("buildChart", () => {
  const many = Array.from({ length: 8 }, (_, i) => model(`m${i}`, 80 - i * 10, 10 + i, 2));

  it("keeps the top five and folds the rest", () => {
    const { series } = buildChart(many, "cost");
    expect(series.map((s) => s.label)).toEqual(["m0", "m1", "m2", "m3", "m4", "3 other models"]);
    expect(series[5].values).toEqual([30, 30]);
  });

  it("ranks by the metric shown without repainting models that stay", () => {
    const byCost = buildChart(many, "cost").colors;
    const byRequests = buildChart(many, "requests");
    expect(byRequests.series[0].label).toBe("m7");
    expect(byRequests.colors.get("m3")).toBe(byCost.get("m3"));
    const used = byRequests.series.slice(0, 5).map((s) => s.color);
    expect(new Set(used).size).toBe(5);
  });
});

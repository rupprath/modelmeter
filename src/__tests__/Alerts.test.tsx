import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { AlertsProvider } from "../components/alerts/AlertsContext";
import { percent, usd, usdEstimate, utcDay } from "../components/alerts/format";
import { Sidebar } from "../components/layout/Sidebar";
import { Alerts } from "../pages/Alerts";
import { parseUsd } from "../pages/alerts/BudgetEditor";
import { Dashboard } from "../pages/Dashboard";
import * as api from "../lib/alerts";
import type { Alert, AlertList, AlertSettings, BudgetOverview, BudgetStatus } from "../lib/alerts";
import * as subscriptions from "../lib/subscriptions";
import * as tauri from "../lib/tauri";
import type { Provider } from "../lib/types";

vi.mock("../lib/alerts", () => ({
  getBudgetOverview: vi.fn(),
  setBudget: vi.fn(),
  deleteBudget: vi.fn(),
  listAlerts: vi.fn(),
  dismissAlert: vi.fn(),
  snoozeAlert: vi.fn(),
  getAlertSettings: vi.fn(),
  setAlertSettings: vi.fn(),
  onAlertsChanged: vi.fn(),
}));
vi.mock("../lib/tauri", () => ({
  getElevenLabsState: vi.fn(),
  getLatestBalance: vi.fn(),
  getProviderDetail: vi.fn(),
  onProviderSyncComplete: vi.fn(),
}));
vi.mock("../lib/subscriptions", () => ({
  listClaudeSubscriptions: vi.fn(),
  onClaudeSubscriptionsChanged: vi.fn(),
}));
const mocked = vi.mocked(api);
const mockedTauri = vi.mocked(tauri);

const now = Math.floor(Date.now() / 1000);
const DAY = 86400;
const DEC = Date.UTC(2026, 11, 1) / 1000;

const provider = (id: number, type: string, name: string, over: Partial<Provider> = {}): Provider => ({
  id,
  provider_type: type,
  display_name: name,
  account_label: null,
  sort_order: id,
  include_in_totals: true,
  sync_paused: false,
  key_hint: null,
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
const providers = [
  provider(1, "claude_code", "Claude"),
  provider(2, "openai", "OpenAI"),
  provider(3, "anthropic", "Anthropic", { include_in_totals: false }),
];
const apiOnly = providers.slice(1);

const status = (
  id: number | null,
  spent: number,
  projected: number | null,
  limit: number | null,
  over: Partial<BudgetStatus> = {},
): BudgetStatus => ({
  provider_id: id,
  spent_usd: spent,
  projected_usd: projected,
  daily_pace_usd: projected === null ? null : 15,
  data_through: now,
  budget:
    limit === null
      ? null
      : { id: 1, provider_id: id, limit_usd: limit, alert_percent: 80, created_at: 1, updated_at: 1 },
  percent_used: limit === null ? null : (spent / limit) * 100,
  over_alert_threshold: limit !== null && spent / limit >= 0.8,
  over_budget: limit !== null && spent > limit,
  projected_over_budget: limit !== null && projected !== null && projected > limit,
  passes_budget_on: null,
  ...over,
});
const overview = (
  openaiLimit: number | null = 350,
  overall = status(null, 296.7, 431, null),
): BudgetOverview => ({
  as_of: now,
  month_start: DEC,
  month_end: DEC + 31 * DAY,
  month_fraction_elapsed: 0.74,
  overall,
  providers: [
    {
      ...status(2, 296.7, 431, openaiLimit, openaiLimit ? { passes_budget_on: DEC + 26 * DAY } : {}),
      provider_id: 2,
      provider_type: "openai",
      display_name: "OpenAI",
      account_label: null,
      include_in_totals: true,
    },
    {
      ...status(3, 10, null, null),
      provider_id: 3,
      provider_type: "anthropic",
      display_name: "Anthropic",
      account_label: null,
      include_in_totals: false,
    },
  ],
});

const alert = (id: number, title: string, over: Partial<Alert> = {}): Alert => ({
  id,
  state: "active",
  severity: "warning",
  provider_id: 2,
  title,
  detail: `Detail ${id}.`,
  data: {
    rule: "daily_spike",
    day: DEC,
    cost_usd: 10,
    average_usd: 2,
    average_days: 14,
    ratio: 5,
  },
  raised_at: now,
  snoozed_until: null,
  dismissed_at: null,
  resolved_at: null,
  ...over,
});
const spike = alert(1, "OpenAI cost $10 on Dec 1", { severity: "critical" });
const plan = alert(2, "Claude session is at 86%", {
  provider_id: 1,
  data: {
    rule: "plan_limit",
    limit_key: "session",
    limit_label: "session",
    percent_used: 86,
    alert_percent: 80,
    resets_at: null,
  },
});
const failing = alert(3, "Anthropic failed to sync 3 times in a row", {
  provider_id: 3,
  data: { rule: "sync_failing", consecutive_failures: 3, failing_since: now, error_kind: null, error_message: null },
});
const list = (over: Partial<AlertList> = {}): AlertList => ({
  active: [],
  snoozed: [],
  recent: [],
  paused: false,
  ...over,
});
const settings: AlertSettings = {
  paused: false,
  budget_threshold: { enabled: true },
  projected_overrun: { enabled: true },
  daily_spike: { enabled: true, multiplier: 2 },
  plan_limits: { enabled: true, alert_percent: 80 },
  elevenlabs_credits: { enabled: false, alert_percent: 80 },
  sync_failing: { enabled: true, failures: 3 },
  notifications: true,
  tray_badge: true,
  quiet_hours: { enabled: false, start: "22:00", end: "07:00" },
};

let alertsChanged: () => void;
let synced: () => void;

beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(subscriptions.listClaudeSubscriptions).mockResolvedValue([]);
  vi.mocked(subscriptions.onClaudeSubscriptionsChanged).mockResolvedValue(() => {});
  mocked.listAlerts.mockResolvedValue(list());
  mocked.getBudgetOverview.mockResolvedValue(overview());
  mocked.getAlertSettings.mockResolvedValue(settings);
  mocked.setAlertSettings.mockResolvedValue();
  mocked.onAlertsChanged.mockImplementation(async (handler) => {
    alertsChanged = () => handler({ active_count: 0 });
    return () => {};
  });
  mockedTauri.onProviderSyncComplete.mockImplementation(async (handler) => {
    synced = () => handler({} as never);
    return () => {};
  });
  mockedTauri.getProviderDetail.mockResolvedValue({ buckets: [], models: [] } as never);
  mockedTauri.getLatestBalance.mockResolvedValue(null);
});

const Where = () => {
  const { pathname } = useLocation();
  return <div data-testid="where">{pathname}</div>;
};

async function setup(path = "/alerts") {
  const user = userEvent.setup();
  render(
    <MemoryRouter initialEntries={[path]}>
      <AlertsProvider>
        <Sidebar onRefresh={() => {}} />
        <Where />
        <Routes>
          <Route path="/" element={<Dashboard providers={apiOnly} syncStatus={null} />} />
          <Route path="/alerts" element={<Alerts providers={providers} />} />
          <Route path="*" element={null} />
        </Routes>
      </AlertsProvider>
    </MemoryRouter>,
  );
  await screen.findByRole("heading", { name: path === "/" ? "API providers" : "Rules" });
  await screen.findByText(path === "/" ? "All API Providers" : "All API providers");
  return user;
}

const button = (name: string | RegExp) => screen.getByRole("button", { name });
const field = (name: string | RegExp) => screen.getByRole("textbox", { name });
const toggle = (name: string) => screen.getByRole("switch", { name });
const tableRow = (name: RegExp) => screen.getByRole("rowheader", { name }).closest("tr")!;

describe("alert list", () => {
  it("shows active, snoozed and recently closed alerts, with links where a screen exists", async () => {
    mocked.listAlerts.mockResolvedValue(
      list({
        active: [spike, plan, failing],
        snoozed: [alert(4, "Snoozed one", { state: "snoozed", snoozed_until: now + 100 * DAY })],
        recent: [
          alert(5, "Dismissed one", { state: "dismissed", dismissed_at: now }),
          alert(6, "Resolved one", { state: "resolved", resolved_at: now }),
        ],
      }),
    );
    await setup();
    expect(await screen.findByText("Critical:")).toBeInTheDocument();
    expect(screen.getAllByText("Warning:")).toHaveLength(2);
    expect(screen.getByText(/^Raised today .+ · Detail 1\./)).toBeInTheDocument();
    expect(screen.getByRole("link", { name: spike.title })).toHaveAttribute("href", "/provider/2");
    expect(screen.getByRole("link", { name: failing.title })).toHaveAttribute("href", "/providers");
    expect(screen.queryByRole("link", { name: plan.title })).not.toBeInTheDocument();
    expect(screen.getByText("Snoozed (1)")).toBeInTheDocument();
    expect(screen.getByText(/^Returns .+ if it still applies$/)).toBeInTheDocument();
    expect(screen.getByText("Recently closed (2)")).toBeInTheDocument();
    expect(screen.getByText(/^Dismissed today/)).toBeInTheDocument();
    expect(screen.getByText(/^Resolved today/)).toBeInTheDocument();
  });

  it("says only what is true when nothing is active", async () => {
    mocked.getBudgetOverview.mockResolvedValue(overview(1000));
    await setup();
    expect(screen.getByText("No alerts. You’re within every budget.")).toBeInTheDocument();
    mocked.getBudgetOverview.mockResolvedValue(overview(350));
    await act(async () => synced());
    expect(screen.getByText(/^No active alerts, but a budget below/)).toBeInTheDocument();
    mocked.getBudgetOverview.mockResolvedValue(overview(null));
    await act(async () => synced());
    expect(screen.getByText(/No budget is set yet/)).toBeInTheDocument();
  });

  it("dismisses and snoozes, renders the returned list and keeps focus in it", async () => {
    mocked.listAlerts.mockResolvedValue(list({ active: [spike, plan] }));
    mocked.dismissAlert.mockResolvedValue(list({ active: [plan], recent: [{ ...spike, state: "dismissed" }] }));
    mocked.snoozeAlert.mockResolvedValue(
      list({ snoozed: [{ ...plan, state: "snoozed", snoozed_until: now + DAY }] }),
    );
    const user = await setup();
    await user.click(button(`Dismiss: ${spike.title}`));
    expect(mocked.dismissAlert).toHaveBeenCalledWith(1);
    expect(screen.queryByRole("button", { name: `Dismiss: ${spike.title}` })).not.toBeInTheDocument();
    expect(button(`Dismiss: ${plan.title}`)).toHaveFocus();
    expect(screen.getByRole("status")).toHaveTextContent(`Dismissed: ${spike.title}`);
    expect(button("Alerts, 1 active")).toBeInTheDocument();

    await user.click(button(`Snooze 24h: ${plan.title}`));
    expect(mocked.snoozeAlert).toHaveBeenCalledWith(2);
    expect(screen.getByText("Snoozed (1)")).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "Active now" })).toHaveFocus();
    expect(button("Alerts, 0 active")).toBeInTheDocument();
  });

  it("shows why a dismissal failed and reloads", async () => {
    mocked.listAlerts.mockResolvedValue(list({ active: [spike] }));
    mocked.dismissAlert.mockRejectedValue({ message: "This alert no longer exists." });
    const user = await setup();
    mocked.listAlerts.mockResolvedValue(list());
    await user.click(button(`Dismiss: ${spike.title}`));
    expect(screen.getByRole("alert")).toHaveTextContent("This alert no longer exists.");
    expect(button("Alerts, 0 active")).toBeInTheDocument();
  });

  it("offers a retry when the list cannot be loaded", async () => {
    mocked.listAlerts.mockRejectedValueOnce({ message: "database is locked" });
    const user = await setup();
    expect(screen.getByRole("alert")).toHaveTextContent("Database is locked.");
    await user.click(button("Try again"));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("makes a pause obvious and keeps open alerts listed", async () => {
    mocked.listAlerts.mockResolvedValue(list({ active: [spike] }));
    const user = await setup();
    expect(screen.queryByText("Alerts are paused")).not.toBeInTheDocument();
    mocked.listAlerts.mockResolvedValue(list({ active: [spike], paused: true }));
    await user.click(toggle("Pause all alerts"));
    expect(mocked.setAlertSettings).toHaveBeenCalledWith({ ...settings, paused: true });
    expect(screen.getByText("Alerts are paused")).toBeInTheDocument();
    expect(screen.getByText("Paused · 1 still open")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: spike.title })).toBeInTheDocument();
    expect(button("Alerts, 1 active, paused")).toBeInTheDocument();
  });
});

describe("budgets", () => {
  it("shows spend, projection and exclusion per account", async () => {
    await setup();
    const openai = within(tableRow(/OpenAI/));
    expect(openai.getByText("$296.70")).toBeInTheDocument();
    expect(openai.getByRole("meter", { name: "OpenAI: budget used" })).toHaveAttribute("aria-valuenow", "85");
    expect(openai.getByText("85% used")).toBeInTheDocument();
    expect(openai.getByText("$431")).toBeInTheDocument();
    expect(openai.getByText("$81 over, passes the budget around Dec 27")).toBeInTheDocument();
    const anthropic = within(tableRow(/Anthropic/));
    expect(anthropic.getByText("Not in the overall budget")).toBeInTheDocument();
    expect(anthropic.getByText("Not enough data yet to project")).toBeInTheDocument();
    expect(anthropic.queryByRole("meter")).not.toBeInTheDocument();
    expect(openai.queryByText("Not in the overall budget")).not.toBeInTheDocument();
  });

  it("adds an overall budget and returns focus to its button", async () => {
    mocked.setBudget.mockResolvedValue(overview(350, status(null, 296.7, 431, 1250.5)));
    const user = await setup();
    await user.click(button("Add budget for All API providers"));
    expect(field("Monthly limit (USD)")).toHaveFocus();
    await user.type(field("Monthly limit (USD)"), "$1,250.50");
    await user.click(button("Save budget"));
    expect(mocked.setBudget).toHaveBeenCalledWith(null, 1250.5, 80);
    expect(button("$1,250.50, edit budget for All API providers")).toHaveFocus();
    expect(screen.getByRole("status")).toHaveTextContent("Budget saved for All API providers");
    expect(screen.queryByRole("button", { name: "Save budget" })).not.toBeInTheDocument();
  });

  it("explains bad input next to the field and a refusal by the backend", async () => {
    mocked.setBudget.mockRejectedValue({ message: "This provider no longer exists." });
    const user = await setup();
    await user.click(button("$350, edit budget for OpenAI"));
    const limit = field("Monthly limit (USD)");
    const percentField = field(/^Alert at/);
    await user.clear(limit);
    await user.type(limit, "0");
    await user.clear(percentField);
    await user.type(percentField, "101");
    await user.click(button("Save budget"));
    expect(limit).toHaveAccessibleDescription("Enter a monthly budget greater than $0.");
    expect(percentField).toHaveAccessibleDescription("Enter a whole number from 1 to 100.");
    expect(limit).toHaveFocus();
    expect(mocked.setBudget).not.toHaveBeenCalled();

    await user.clear(limit);
    await user.type(limit, "500");
    await user.clear(percentField);
    await user.type(percentField, "90{Enter}");
    expect(mocked.setBudget).toHaveBeenCalledWith(2, 500, 90);
    expect(screen.getByRole("alert")).toHaveTextContent("Not saved. This provider no longer exists.");
    await user.keyboard("{Escape}");
    expect(button("$350, edit budget for OpenAI")).toHaveFocus();
  });

  it("closes only its own editor when a slow save ends", async () => {
    let finish!: (o: BudgetOverview) => void;
    mocked.setBudget.mockReturnValue(new Promise((resolve) => (finish = resolve)));
    const user = await setup();
    await user.click(button("$350, edit budget for OpenAI"));
    await user.click(button("Save budget"));
    await user.click(button("Add budget for Anthropic"));
    await user.type(field("Monthly limit (USD)"), "75");
    await act(async () => finish(overview(400)));
    expect(button("$400, edit budget for OpenAI")).toBeInTheDocument();
    expect(screen.getByRole("form", { name: "Add budget for Anthropic" })).toBeInTheDocument();
    expect(field("Monthly limit (USD)")).toHaveValue("75");
    expect(field("Monthly limit (USD)")).toHaveFocus();
  });

  it("removes a budget", async () => {
    mocked.deleteBudget.mockResolvedValue(overview(null));
    const user = await setup();
    await user.click(button("$350, edit budget for OpenAI"));
    await user.click(button("Remove budget"));
    expect(mocked.deleteBudget).toHaveBeenCalledWith(2);
    expect(button("Add budget for OpenAI")).toHaveFocus();
  });
});

describe("settings", () => {
  it("sends the complete object, also for changes made in quick succession", async () => {
    let finish!: () => void;
    mocked.setAlertSettings.mockImplementationOnce(() => new Promise((resolve) => (finish = resolve)));
    const user = await setup();
    await user.click(toggle("Daily spike"));
    await user.click(toggle("Tray badge"));
    expect(toggle("Daily spike")).not.toBeChecked();
    expect(toggle("Tray badge")).not.toBeChecked();
    const first = { ...settings, daily_spike: { enabled: false, multiplier: 2 } };
    expect(mocked.setAlertSettings.mock.calls).toEqual([[first]]);
    await act(async () => finish());
    expect(mocked.setAlertSettings).toHaveBeenLastCalledWith({ ...first, tray_badge: false });
    expect(await screen.findByText("Saved")).toBeInTheDocument();
  });

  it("puts a refused change back and says why", async () => {
    mocked.setAlertSettings.mockRejectedValue({ message: "The daily spike factor must be between 1.1 and 100." });
    const user = await setup();
    const spikeField = field("Daily spike: times the average");
    await user.clear(spikeField);
    await user.type(spikeField, "3.5{Enter}");
    expect(mocked.setAlertSettings).toHaveBeenCalledWith({
      ...settings,
      daily_spike: { enabled: true, multiplier: 3.5 },
    });
    expect(spikeField).toHaveValue("2");
    expect(screen.getByRole("alert")).toHaveTextContent("Not saved, so the previous setting was kept. The daily spike");
    await user.click(toggle("Quiet hours"));
    expect(toggle("Quiet hours")).not.toBeChecked();
  });

  it("refuses an impossible threshold without asking the backend", async () => {
    const user = await setup();
    const planField = field("Plan limits: percent used");
    await user.clear(planField);
    await user.type(planField, "120");
    await user.tab();
    expect(planField).toHaveValue("80");
    expect(screen.getByRole("alert")).toHaveTextContent("enter a whole number from 1 to 100. Kept at 80.");
    expect(mocked.setAlertSettings).not.toHaveBeenCalled();
  });

  it("saves quiet hours across midnight once both times are entered", async () => {
    const user = await setup();
    const start = screen.getByLabelText("Quiet hours start");
    const end = screen.getByLabelText("Quiet hours end");
    await user.click(start);
    fireEvent.change(start, { target: { value: "23:30" } });
    await user.click(end);
    fireEvent.change(end, { target: { value: "06:15" } });
    expect(mocked.setAlertSettings).not.toHaveBeenCalled();
    await user.click(document.body);
    expect(mocked.setAlertSettings).toHaveBeenCalledTimes(1);
    expect(mocked.setAlertSettings).toHaveBeenCalledWith({
      ...settings,
      quiet_hours: { enabled: false, start: "23:30", end: "06:15" },
    });
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});

describe("rail and dashboard", () => {
  it("highlights each rail item on its own page only", async () => {
    const user = await setup();
    const current = () =>
      screen.getAllByRole("button").filter((b) => b.getAttribute("aria-current") === "page").map((b) => b.title);
    expect(current()).toEqual(["Alerts"]);
    await user.click(button("Add provider"));
    expect(current()).toEqual(["Add provider"]);
    await user.click(button("Settings"));
    expect(current()).toEqual(["Settings"]);
  });

  it("badge and banner follow alerts-changed", async () => {
    const user = await setup("/");
    expect(button("Alerts, 0 active")).toHaveTextContent("");
    expect(screen.queryByRole("region", { name: "Alerts" })).not.toBeInTheDocument();

    mocked.listAlerts.mockResolvedValue(list({ active: [spike, plan, failing] }));
    await act(async () => alertsChanged());
    const banner = screen.getByRole("region", { name: "Alerts" });
    expect(banner).toHaveTextContent(spike.title);
    expect(banner).toHaveTextContent("+2 more");
    expect(button("Alerts, 3 active")).toHaveTextContent("3");

    mocked.listAlerts.mockResolvedValue(list({ active: [spike], paused: true }));
    await act(async () => alertsChanged());
    expect(screen.queryByRole("region", { name: "Alerts" })).not.toBeInTheDocument();

    mocked.listAlerts.mockResolvedValue(list({ active: [spike] }));
    await act(async () => alertsChanged());
    await user.click(screen.getByRole("link", { name: "View alerts" }));
    expect(screen.getByTestId("where")).toHaveTextContent("/alerts");
  });

  it("shows a meter only for scopes with a budget and refreshes it after a sync", async () => {
    await setup("/");
    const meter = screen.getByRole("meter", { name: "OpenAI: December budget" });
    expect(meter).toHaveAttribute("aria-valuetext", "$296.70 of $350 spent, 85%");
    expect(screen.getAllByRole("meter")).toHaveLength(1);
    expect(screen.getByText("Projected $431 by Dec 31 · $81 over")).toBeInTheDocument();
    expect(screen.getByText("Marker: 74% of December gone")).toBeInTheDocument();
    expect(mocked.getBudgetOverview).toHaveBeenCalledTimes(1);

    mocked.getBudgetOverview.mockResolvedValue(overview(null, status(null, 5, null, 1000)));
    await act(async () => synced());
    expect(screen.getAllByRole("meter")).toHaveLength(1);
    expect(screen.getByRole("meter", { name: "All API providers: December budget" })).toBeInTheDocument();
    expect(screen.getByText("Not enough data yet to project")).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Set a budget" })).not.toBeInTheDocument();
  });

  it("opens the overall budget from the aggregate card's link", async () => {
    const user = await setup("/");
    await user.click(screen.getByRole("link", { name: "Set a budget" }));
    await waitFor(() =>
      expect(screen.getByRole("form", { name: "Add budget for All API providers" })).toBeInTheDocument(),
    );
  });

  it("never lets a slow older answer replace a newer one", async () => {
    await setup("/");
    let late!: (l: AlertList) => void;
    mocked.listAlerts.mockReturnValueOnce(new Promise((resolve) => (late = resolve)));
    mocked.listAlerts.mockResolvedValue(list({ active: [spike] }));
    await act(async () => alertsChanged());
    await act(async () => alertsChanged());
    await act(async () => late(list()));
    expect(button("Alerts, 1 active")).toBeInTheDocument();
  });
});

describe("formatting", () => {
  it("matches the backend's rounding", () => {
    expect([usd(1234), usd(1234.5), usdEstimate(430.6), usdEstimate(9.5)]).toEqual([
      "$1,234", "$1,234.50", "$431", "$9.50",
    ]);
    expect([percent(99.7), percent(100), percent(103.4)]).toEqual(["99%", "100%", "103%"]);
    expect(utcDay(DEC)).toBe("Dec 1");
  });

  it("reads amounts and rejects ambiguous ones", () => {
    expect(["350", "$1,250.50", ".5", "1,250"].map(parseUsd)).toEqual([350, 1250.5, 0.5, 1250]);
    expect(["", ".", "350,50", "-5", "1e3", "abc"].map(parseUsd)).toEqual([null, null, null, null, null, null]);
  });
});

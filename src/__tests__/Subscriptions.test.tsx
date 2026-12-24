import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { accountText, extraUsageText, maskEmail, maskEmails, resetText, signInProblem, signInText } from "../components/subscriptions/format";
import { SubscriptionsSection } from "../components/subscriptions/SubscriptionsSection";
import { Sidebar } from "../components/layout/Sidebar";
import { AddSubscription } from "../pages/AddSubscription";
import { Dashboard } from "../pages/Dashboard";
import * as alertsApi from "../lib/alerts";
import * as api from "../lib/subscriptions";
import type {
  ClaudeCheck,
  ClaudeExtraUsage,
  ClaudeFolderSignIn,
  ClaudeLimit,
  ClaudeProgram,
  ClaudeReading,
  ClaudeSignIn,
  ClaudeSubscription,
} from "../lib/subscriptions";
import * as tauri from "../lib/tauri";
import type { Provider, SyncStatus } from "../lib/types";

vi.mock("../lib/subscriptions", async (original) => ({
  formatMinorUnits: (await original<typeof import("../lib/subscriptions")>()).formatMinorUnits,
  addClaudeSubscription: vi.fn(),
  getClaudeProgram: vi.fn(),
  getClaudeSignIn: vi.fn(),
  listClaudeSubscriptions: vi.fn(),
  onClaudeSubscriptionsChanged: vi.fn(),
  openClaudeSignIn: vi.fn(),
  proposeClaudeFolder: vi.fn(),
  refreshClaudeSubscription: vi.fn(),
  resumeClaudeChecks: vi.fn(),
  setClaudeProgramPath: vi.fn(),
}));
vi.mock("../lib/alerts", () => ({
  getAlertSettings: vi.fn(),
  getBudgetOverview: vi.fn(),
  listAlerts: vi.fn(),
  onAlertsChanged: vi.fn(),
}));
vi.mock("../lib/tauri", () => ({
  getElevenLabsState: vi.fn(),
  getLatestBalance: vi.fn(),
  getProviderDetail: vi.fn(),
  onProviderSyncComplete: vi.fn(),
  removeProvider: vi.fn(),
  updateProvider: vi.fn(),
}));
const mocked = vi.mocked(api);
const mockedAlerts = vi.mocked(alertsApi);
const mockedTauri = vi.mocked(tauri);

const now = Math.floor(Date.now() / 1000);
const HOUR = 3600;
const DAY = 86400;

const limit = (key: string, label: string, percent_used: number, over: Partial<ClaudeLimit> = {}): ClaudeLimit => ({
  key,
  label,
  percent_used,
  resets_at: now + 5 * DAY,
  is_active: false,
  severity: null,
  kind: key,
  group: "weekly",
  scope: null,
  ...over,
});
const threeLimits = [
  limit("session", "5-hour session", 86, { resets_at: now + 100 * 60 + 30 }),
  limit("weekly", "7-day, all models", 47),
  limit("opus", "7-day, Opus", 68, { resets_at: null }),
];
const reading = (limits: ClaudeLimit[], over: Partial<ClaudeReading> = {}): ClaudeReading => ({
  taken_at: now - 180,
  limits,
  extra_usage: null,
  ...over,
});
const extra = (over: Partial<ClaudeExtraUsage> = {}): ClaudeExtraUsage => ({
  is_enabled: true,
  monthly_limit: 5000,
  used_credits: 1840,
  currency: "USD",
  percent_used: 36.8,
  utilization: 0.4242,
  ...over,
});
const check = (over: Partial<ClaudeCheck> = {}): ClaudeCheck => ({
  at: now - 180,
  succeeded: true,
  error_kind: null,
  error_message: null,
  error_detail: null,
  failing_since: null,
  consecutive_failures: 0,
  ...over,
});
const failedCheck = (over: Partial<ClaudeCheck> = {}) =>
  check({
    succeeded: false,
    error_kind: "timeout",
    error_message: "Claude Code did not answer in time. ModelMeter will try again.",
    failing_since: now - 180,
    consecutive_failures: 1,
    ...over,
  });
const signIn = (over: Partial<ClaudeSignIn> = {}): ClaudeSignIn => ({
  state: "signed_in",
  email: "jane@company.example",
  organization: "Acme Inc",
  subscription_type: "team",
  plan_label: "Team",
  expires_at: now + 21 * DAY + HOUR,
  checked_at: now - 200,
  ...over,
});
const sub = (id: number, name: string, over: Partial<ClaudeSubscription> = {}): ClaudeSubscription => ({
  id,
  name,
  account_label: null,
  sync_paused: false,
  is_default: false,
  folder: `C:\\accounts\\${name}`,
  sign_in: signIn(),
  same_account_as: [],
  reading: reading([limit("weekly", "7-day, all models", 31)]),
  last_check: check(),
  checking: false,
  next_check_at: now + 100,
  refresh_available_at: null,
  ...over,
});
const program = (over: Partial<ClaudeProgram> = {}): ClaudeProgram => ({
  found: true,
  path: "C:\\claude.exe",
  custom_path: null,
  version: "2.1.357",
  minimum_version: "2.1.273",
  meets_minimum: true,
  problem: null,
  checks_halted: null,
  ...over,
});
const missing = program({
  found: false,
  path: null,
  version: null,
  meets_minimum: false,
  problem: "Claude Code was not found on this computer.",
});
const settings = (enabled: boolean, alert_percent = 80) =>
  ({ paused: false, plan_limits: { enabled, alert_percent } }) as alertsApi.AlertSettings;

let changed: () => void;
let alertsChanged: () => void;

beforeEach(() => {
  vi.resetAllMocks();
  const changeHandlers = new Set<() => void>();
  mocked.onClaudeSubscriptionsChanged.mockImplementation(async (handler) => {
    const call = () => handler({ provider_id: null });
    changeHandlers.add(call);
    return () => changeHandlers.delete(call);
  });
  changed = () => changeHandlers.forEach((h) => h());
  mockedAlerts.onAlertsChanged.mockImplementation(async (handler) => {
    alertsChanged = () => handler({ active_count: 0 });
    return () => {};
  });
  mocked.getClaudeProgram.mockResolvedValue(program());
  mocked.listClaudeSubscriptions.mockResolvedValue([]);
  mockedAlerts.getAlertSettings.mockResolvedValue(settings(true));
  mockedAlerts.getBudgetOverview.mockRejectedValue({ message: "none" });
  mockedTauri.onProviderSyncComplete.mockResolvedValue(() => {});
  mockedTauri.getProviderDetail.mockResolvedValue({ buckets: [], models: [] } as never);
  mockedTauri.getLatestBalance.mockResolvedValue(null);
});

const button = (name: string | RegExp) => screen.getByRole("button", { name });

async function section(subs: ClaudeSubscription[], allPaused = false, invite = false) {
  mocked.listClaudeSubscriptions.mockResolvedValue(subs);
  const user = userEvent.setup();
  render(
    <MemoryRouter>
      <Routes>
        <Route path="/" element={<SubscriptionsSection expected={0} allPaused={allPaused} invite={invite} />} />
        <Route path="/subscriptions/add" element={<div>Add screen</div>} />
      </Routes>
    </MemoryRouter>,
  );
  await screen.findByRole("region", { name: /Claude subscriptions/ });
  await act(async () => {});
  return user;
}
const card = (name: string) =>
  within(screen.getByRole("heading", { level: 4, name }).closest("li") as HTMLElement);

describe("text", () => {
  it("masks addresses", () => {
    expect(["jane@company.example", "a@b.c", "nonsense", "@x"].map(maskEmail)).toEqual([
      "j•••@company.example", "a•••@b.c", "•••", "•••",
    ]);
  });

  it("masks addresses inside other account text", () => {
    expect(maskEmails("Team of jane.doe@x.com, bob@y.example’s and o'brien@z.co.uk")).toBe(
      "Team of j•••@x.com, b•••@y.example’s and o•••@z.co.uk",
    );
    expect(maskEmails("j•••@x.com · R@D · Acme @ Home")).toBe("j•••@x.com · R•••@D · Acme @ Home");
    const text = (email: string | null, organization: string) =>
      accountText(signIn({ email, organization, plan_label: "Max" }), true);
    expect(text("jane@x.com", "jane@x.com's Organization")).toBe("j•••@x.com · Max");
    expect(text("jane@x.com", "Lab of jane@x.com")).toBe("j•••@x.com · Lab of j•••@x.com · Max");
    expect(text(null, "JANE@x.com’s Organization")).toBe("Max");
    expect(text("jane@x.com", "Acme Inc")).toBe("j•••@x.com · Acme Inc · Max");
  });

  it("words resets by distance", () => {
    expect(resetText(null)).toBeNull();
    expect(resetText(now + 100 * 60 + 30)).toBe("resets in 1h 40m");
    expect(resetText(now + 2 * HOUR + 30)).toBe("resets in 2h");
    expect(resetText(now - 5)).toBe("has reset since");
    expect(resetText(Date.UTC(2099, 11, 27, 12) / 1000)).toMatch(/^resets \w+, Dec 27$/);
  });

  it("warns about a sign-in from 7 days on, going by its state", () => {
    const text = (days: number) => signInText(signIn({ expires_at: now + days * DAY + HOUR }));
    expect(text(21)).toEqual({ text: "sign-in valid 21 days", warn: false });
    expect(text(8).warn).toBe(false);
    expect(text(7)).toEqual({ text: "sign-in expires in 7 days", warn: true });
    expect(text(1).text).toBe("sign-in expires in 1 day");
    expect(text(-2)).toEqual({ text: "sign-in may end any time", warn: true });
    expect(signInText(signIn({ expires_at: null }))).toEqual({ text: "signed in", warn: false });
  });

  it("describes extra usage without inventing a cap", () => {
    expect(extraUsageText(extra())).toBe("$18.40 of $50.00");
    expect(extraUsageText(extra({ monthly_limit: null, percent_used: null }))).toBe("$18.40 used");
    expect(extraUsageText(extra({ currency: null }))).toBe("37% used");
    expect(extraUsageText(extra({ used_credits: null, percent_used: null }))).toBe("on");
  });

  it("finds sign-in problems, and stops once the user has signed in again", () => {
    const auth = failedCheck({ error_kind: "auth", error_message: "The folder is missing." });
    expect(signInProblem(sub(1, "A"))).toBeNull();
    expect(signInProblem(sub(1, "A", { last_check: failedCheck() }))).toBeNull();
    expect(signInProblem(sub(1, "A", { last_check: auth }))?.text).toBe("The folder is missing.");
    expect(signInProblem(sub(1, "A", { last_check: auth, sign_in: signIn({ checked_at: now }) }))).toBeNull();
    expect(signInProblem(sub(1, "A", { sign_in: signIn({ state: "signed_out" }) }))?.title).toBe("signed out");
    expect(
      signInProblem(sub(1, "A", { sync_paused: true, sign_in: signIn({ state: "expired" }) })),
    ).toBeNull();
  });
});

describe("cards", () => {
  it("shows only the limits a plan has, in one card per subscription", async () => {
    await section([
      sub(1, "Personal", { reading: reading(threeLimits, { extra_usage: extra() }) }),
      sub(2, "Work"),
      sub(3, "Bare", { reading: reading([]), sign_in: signIn({ plan_label: null }) }),
    ]);
    expect(screen.getByText("3 subscriptions · newest reading 3m ago")).toBeInTheDocument();
    const personal = card("Personal");
    expect(personal.getAllByRole("meter")).toHaveLength(4);
    expect(personal.getByRole("meter", { name: "Personal: 5-hour session" })).toHaveAttribute(
      "aria-valuetext",
      "86% used, at or over the alert level of 80%, resets in 1h 40m",
    );
    expect(personal.getByText("resets in 1h 40m")).toBeInTheDocument();
    expect(personal.getByText("$18.40 of $50.00")).toBeInTheDocument();
    expect(personal.getByText("sign-in valid 21 days")).toBeInTheDocument();
    expect(personal.getByText("Team")).toBeInTheDocument();

    const work = card("Work");
    expect(work.getAllByRole("meter")).toHaveLength(1);
    expect(work.queryByText("5-hour session")).not.toBeInTheDocument();

    const bare = card("Bare");
    expect(bare.queryByRole("meter")).not.toBeInTheDocument();
    expect(bare.getByText("This plan reports no limits.")).toBeInTheDocument();
    expect(bare.queryByText("Team")).not.toBeInTheDocument();
    expect(document.body.textContent).not.toMatch(/\b0%|0\.42|42%|unlimited/i);
  });

  it("shows the full address only as a tooltip", async () => {
    await section([sub(1, "Work")]);
    expect(screen.getByText("j•••@company.example")).toHaveAttribute("title", "jane@company.example");
    expect(document.body.textContent).not.toContain("jane@");
  });

  it("hides extra usage while it is off, and shows no bar without a cap", async () => {
    await section([
      sub(1, "Off", { reading: reading([], { extra_usage: extra({ is_enabled: false }) }) }),
      sub(2, "Open", { reading: reading([], { extra_usage: extra({ monthly_limit: null, percent_used: null }) }) }),
    ]);
    expect(card("Off").queryByText("Extra usage")).not.toBeInTheDocument();
    expect(card("Open").getByText("$18.40 used")).toBeInTheDocument();
    expect(card("Open").queryByRole("meter")).not.toBeInTheDocument();
  });

  it("marks the alert level while the rule is on", async () => {
    await section([sub(1, "Work")]);
    const meter = () => screen.getByRole("meter");
    expect(screen.getByText("Marker: alert at 80%")).toBeInTheDocument();
    expect(meter().getAttribute("aria-valuetext")).toMatch(/^31% used, alert at 80%/);

    mockedAlerts.getAlertSettings.mockResolvedValue(settings(true, 25));
    await act(async () => alertsChanged());
    expect(screen.getByText("Marker: alert at 25%")).toBeInTheDocument();
    expect(meter().getAttribute("aria-valuetext")).toMatch(/over the alert level of 25%/);

    mockedAlerts.getAlertSettings.mockResolvedValue(settings(false));
    await act(async () => alertsChanged());
    expect(screen.queryByText(/Marker/)).not.toBeInTheDocument();
    expect(meter().getAttribute("aria-valuetext")).not.toContain("alert");
  });

  it("keeps an older reading when a check fails, and says so", async () => {
    await section([
      sub(1, "Work", { last_check: failedCheck() }),
      sub(2, "Fresh", { reading: null, last_check: failedCheck() }),
    ]);
    const work = card("Work");
    expect(work.getByText(/^Showing the reading from \w+ \d+, /)).toBeInTheDocument();
    expect(work.getByText(/did not answer in time/)).toBeInTheDocument();
    expect(work.getByRole("meter")).toBeInTheDocument();
    const fresh = card("Fresh");
    expect(fresh.getByText("No reading yet.")).toBeInTheDocument();
    expect(fresh.getByText(/did not answer in time/)).toBeInTheDocument();
  });

  it("covers the first check, waiting for it, pausing and shared accounts", async () => {
    mockedTauri.updateProvider.mockResolvedValue({} as never);
    const user = await section([
      sub(1, "Checking", { reading: null, last_check: null, checking: true }),
      sub(2, "Waiting", { reading: null, last_check: null }),
      sub(3, "Resting", { sync_paused: true, same_account_as: [2] }),
    ]);
    expect(card("Checking").getByText("The first check is running…")).toBeInTheDocument();
    expect(card("Waiting").getByText(/No reading yet\. The first check starts shortly\./)).toBeInTheDocument();
    const resting = card("Resting");
    expect(resting.getByText("Paused")).toBeInTheDocument();
    expect(resting.getByText("Same account as Waiting")).toBeInTheDocument();
    await user.click(resting.getByRole("button", { name: "Refresh Resting" }));
    expect(mocked.refreshClaudeSubscription).not.toHaveBeenCalled();
    await user.click(resting.getByRole("button", { name: "Resume Resting" }));
    expect(mockedTauri.updateProvider).toHaveBeenCalledWith(3, { sync_paused: false });
  });

  it("refreshes, and says when the 5-minute rule declines", async () => {
    const work = sub(1, "Work", { refresh_available_at: now + 120 });
    const user = await section([work]);
    mocked.refreshClaudeSubscription.mockResolvedValueOnce({ checked: false, reading_age_seconds: 180, subscription: work });
    await user.click(button("Refresh Work"));
    expect(mocked.refreshClaudeSubscription).toHaveBeenCalledExactlyOnceWith(1);
    expect(await screen.findByText(/^Last checked 3m ago\. .* the next check is possible at /)).toBeInTheDocument();

    const newer = sub(1, "Work", { last_check: check({ at: now }) });
    mocked.listClaudeSubscriptions.mockResolvedValue([newer]);
    mocked.refreshClaudeSubscription.mockResolvedValueOnce({ checked: true, reading_age_seconds: 0, subscription: newer });
    await user.click(button("Refresh Work"));
    expect(await screen.findByText("Work: new reading taken")).toBeInTheDocument();
    expect(screen.queryByText(/Last checked/)).not.toBeInTheDocument();

    mocked.refreshClaudeSubscription.mockRejectedValueOnce({ message: "Syncing is paused." });
    await user.click(button("Refresh Work"));
    expect(await screen.findByRole("alert")).toHaveTextContent("Syncing is paused.");
  });

  it("lists once and again on the change event only", async () => {
    await section([sub(1, "Work")]);
    expect(mocked.listClaudeSubscriptions).toHaveBeenCalledTimes(1);
    mocked.listClaudeSubscriptions.mockResolvedValue([sub(1, "Office"), sub(2, "Home")]);
    await act(async () => changed());
    expect(mocked.listClaudeSubscriptions).toHaveBeenCalledTimes(2);
    expect(screen.getAllByRole("heading", { level: 4 }).map((h) => h.textContent)).toEqual(["Office", "Home"]);
    expect(mocked.refreshClaudeSubscription).not.toHaveBeenCalled();
  });

  it("offers no way to add one next to the cards", async () => {
    await section([sub(1, "Work")], false, true);
    expect(screen.queryByRole("link", { name: /Add a/ })).not.toBeInTheDocument();
    expect(within(screen.getByRole("list", { name: "Claude subscriptions" })).getAllByRole("heading", { level: 4 })).toHaveLength(1);
    expect(screen.getByRole("list", { name: "Claude subscriptions" }).children).toHaveLength(1);
  });

  it("shows nothing without subscriptions, unless asked to invite", async () => {
    mocked.listClaudeSubscriptions.mockResolvedValue([]);
    const { container } = render(<MemoryRouter><SubscriptionsSection expected={0} allPaused={false} /></MemoryRouter>);
    await act(async () => {});
    expect(mocked.listClaudeSubscriptions).toHaveBeenCalled();
    expect(container).toBeEmptyDOMElement();
  });

  it("is one invitation without subscriptions on the first run", async () => {
    const user = await section([], false, true);
    expect(screen.queryByRole("heading")).not.toBeInTheDocument();
    expect(mocked.getClaudeProgram).not.toHaveBeenCalled();
    await user.click(screen.getByRole("link", { name: /Add a Claude subscription/ }));
    expect(screen.getByText("Add screen")).toBeInTheDocument();
  });

  it("offers a retry when the list cannot be loaded", async () => {
    mocked.listClaudeSubscriptions.mockRejectedValueOnce({ message: "Database is locked." });
    const user = userEvent.setup();
    render(<MemoryRouter><SubscriptionsSection expected={1} allPaused={false} /></MemoryRouter>);
    expect(await screen.findByText(/Database is locked\./)).toBeInTheDocument();
    mocked.listClaudeSubscriptions.mockResolvedValue([sub(1, "Work")]);
    await user.click(button("Try again"));
    expect(await screen.findByRole("heading", { level: 4, name: "Work" })).toBeInTheDocument();
  });
});

describe("sign-in banner", () => {
  const expired = sub(4, "Side project", {
    sign_in: signIn({ state: "expired", expires_at: now - 3 * DAY }),
    reading: reading([limit("weekly", "7-day, all models", 12)], { taken_at: now - 3 * DAY }),
    last_check: failedCheck({
      error_kind: "auth",
      error_message: "The sign-in expired on Dec 20. Sign in again to get new readings.",
    }),
  });
  const banner = () => within(screen.getByRole("region", { name: "Side project: sign-in expired" }));

  it("opens the sign-in again and always shows the command", async () => {
    mocked.openClaudeSignIn.mockResolvedValue({ opened: false, folder: "", command: "claude login side", shell: "sh" });
    const user = await section([sub(1, "Work"), expired]);
    expect(banner().getByText(/expired on Dec 20/)).toBeInTheDocument();
    // The sentence is in the banner only; the card says what it still shows.
    expect(screen.getAllByText(/expired on Dec 20/)).toHaveLength(1);
    expect(card("Side project").getByText(/^Showing the reading from/)).toBeInTheDocument();
    await user.click(banner().getByRole("button", { name: "Sign in again to Side project" }));
    expect(mocked.openClaudeSignIn).toHaveBeenCalledExactlyOnceWith("C:\\accounts\\Side project");
    expect(await banner().findByText("Run this command in a terminal to sign in.")).toBeInTheDocument();
    await user.click(banner().getByRole("button", { name: "Copy command" }));
    expect(await navigator.clipboard.readText()).toBe("claude login side");

    mocked.listClaudeSubscriptions.mockResolvedValue([sub(1, "Work"), sub(4, "Side project")]);
    await act(async () => changed());
    expect(screen.queryByRole("region", { name: /sign-in expired/ })).not.toBeInTheDocument();
    expect(screen.getByText("Side project: signed in again")).toBeInTheDocument();
  });

  it("says why it stays while all syncing is paused", async () => {
    await section([expired], true);
    expect(banner().getByText(/It updates once syncing is resumed/)).toBeInTheDocument();
  });

  it("does not mention a pause otherwise", async () => {
    await section([expired]);
    expect(banner().queryByText(/syncing is resumed/)).not.toBeInTheDocument();
  });

  it("signs in to the default folder with null", async () => {
    mocked.openClaudeSignIn.mockRejectedValue({ message: "Claude Code could not be started." });
    const user = await section([{ ...expired, is_default: true }]);
    await user.click(banner().getByRole("button", { name: /^Sign in again/ }));
    expect(mocked.openClaudeSignIn).toHaveBeenCalledExactlyOnceWith(null);
    expect(await banner().findByText("Claude Code could not be started.")).toBeInTheDocument();
  });

  it("removes only after confirming", async () => {
    mockedTauri.removeProvider.mockResolvedValue(true);
    const user = await section([sub(1, "Work"), expired]);
    await user.click(banner().getByRole("button", { name: "Remove Side project" }));
    expect(mockedTauri.removeProvider).not.toHaveBeenCalled();
    expect(banner().getByText(/folder and the sign-in in it are not touched/)).toBeInTheDocument();
    expect(banner().getByRole("button", { name: "Keep subscription" })).toHaveFocus();
    await user.click(banner().getByRole("button", { name: "Keep subscription" }));
    await waitFor(() => expect(banner().getByRole("button", { name: "Remove Side project" })).toHaveFocus());
    await user.click(banner().getByRole("button", { name: "Remove Side project" }));
    mocked.listClaudeSubscriptions.mockResolvedValue([sub(1, "Work")]);
    await user.click(banner().getByRole("button", { name: "Remove subscription" }));
    expect(mockedTauri.removeProvider).toHaveBeenCalledExactlyOnceWith(4);
    expect(await screen.findByText("Side project removed")).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "Claude subscriptions" })).toHaveFocus();
  });
});

describe("the Claude Code program", () => {
  it.each([
    ["not found", missing],
    ["too old", program({ version: "2.0.1", meets_minimum: false, problem: "Claude Code 2.0.1 is too old." })],
  ])("is reported once for the section: %s", async (_, state) => {
    mocked.getClaudeProgram.mockResolvedValue(state);
    const failure = failedCheck({ error_kind: "program", error_message: state.problem });
    await section([sub(1, "Work", { last_check: failure }), sub(2, "Home", { last_check: failure })]);
    expect(screen.getAllByText(state.problem!)).toHaveLength(1);
    expect(screen.getByRole("link", { name: "Set its location" })).toHaveAttribute("href", "/subscriptions/add");
    expect(card("Work").getByText(/^Showing the reading from/)).toBeInTheDocument();
  });

  it("explains stopped checks and resumes them", async () => {
    const message = "This version of Claude Code no longer answers the usage request.";
    mocked.getClaudeProgram.mockResolvedValue(program({ checks_halted: { since: now, version: "2.1.357", message } }));
    mocked.resumeClaudeChecks.mockResolvedValue(program());
    const user = await section([
      sub(1, "Work", { last_check: failedCheck({ error_kind: "response", error_message: message }) }),
    ]);
    expect(screen.getAllByText(message)).toHaveLength(1);
    await user.click(button("Check again"));
    expect(mocked.resumeClaudeChecks).toHaveBeenCalledOnce();
    expect(screen.queryByText("Usage checks are stopped")).not.toBeInTheDocument();
    expect(screen.getByText("Checks have resumed.")).toBeInTheDocument();
  });
});

describe("dashboard", () => {
  const provider = (id: number, type: string, name: string, account_label: string | null): Provider =>
    ({ id, provider_type: type, display_name: name, account_label, include_in_totals: true, last_sync_status: "ok" }) as Provider;

  it("labels accounts, and does not reload the charts for Claude checks", async () => {
    mockedTauri.getElevenLabsState.mockReturnValue(new Promise(() => {}));
    mocked.listClaudeSubscriptions.mockResolvedValue([sub(1, "Work")]);
    const list = (attempted: number) => [
      { ...provider(1, "claude_code", "Work", null), last_sync_attempted_at: attempted },
      provider(2, "openai", "OpenAI", "Team A"),
      provider(3, "elevenlabs", "ElevenLabs", "Studio"),
    ];
    const ui = (attempted: number) => (
      <MemoryRouter><Dashboard providers={list(attempted)} syncStatus={null} /></MemoryRouter>
    );
    const { rerender } = render(ui(1));
    expect(await screen.findByText(/· Team A/)).toBeInTheDocument();
    expect(screen.getByText(/· Studio/)).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "Credit plans" })).toBeInTheDocument();
    expect(screen.queryByText("Plan-based")).not.toBeInTheDocument();
    const calls = mockedTauri.getProviderDetail.mock.calls.length;
    expect(calls).toBeGreaterThan(0);
    rerender(ui(2));
    await act(async () => {});
    expect(mockedTauri.getProviderDetail).toHaveBeenCalledTimes(calls);
  });

  const synced = { last_sync_succeeded_at: now - 3 * HOUR };
  const status = (over: Partial<SyncStatus> = {}): SyncStatus => ({
    paused: false,
    last_tick_at: null,
    next_sync_at: null,
    interval_seconds: 900,
    indicator: "green",
    providers: {},
    ...over,
  });
  async function dashboard(providers: Provider[], syncStatus: SyncStatus) {
    render(<MemoryRouter><Dashboard providers={providers} syncStatus={syncStatus} /></MemoryRouter>);
    await act(async () => {});
    await act(async () => {});
  }

  it("says in the header that syncing is paused, without a green dot", async () => {
    await dashboard([{ ...provider(2, "openai", "OpenAI", null), ...synced }], status({ paused: true, indicator: "grey" }));
    const line = screen.getByText(/syncing is paused · last synced 3h ago · 1 provider/);
    expect(line.querySelector("span")!.style.background).not.toContain("--mm-ok");
  });

  it("marks a paused account's card as paused, not synced", async () => {
    await dashboard(
      [
        { ...provider(2, "openai", "OpenAI", null), ...synced },
        { ...provider(3, "anthropic", "Anthropic", null), ...synced, sync_paused: true },
      ],
      status(),
    );
    const foot = (name: string) =>
      within(screen.getByRole("button", { name: `${name}: open details` }).closest(".sv-card") as HTMLElement);
    expect(foot("Anthropic").getByText("paused")).toBeInTheDocument();
    expect(foot("Anthropic").queryByText("synced")).not.toBeInTheDocument();
    expect(foot("OpenAI").getByText("synced")).toBeInTheDocument();
    expect(screen.getByText(/^synced 3h ago/)).toBeInTheDocument();
  });

  it("invites to add a subscription only when nothing is configured", async () => {
    mocked.listClaudeSubscriptions.mockResolvedValue([]);
    await dashboard([provider(2, "openai", "OpenAI", null)], status());
    expect(screen.queryByRole("link", { name: /Add a Claude subscription/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("region", { name: "Claude subscriptions" })).not.toBeInTheDocument();
    cleanup();
    await dashboard([], status());
    expect(screen.getByRole("link", { name: /Add a Claude subscription/ })).toBeInTheDocument();
  });

  it("shows why the ElevenLabs figures could not be loaded", async () => {
    mockedTauri.getElevenLabsState.mockRejectedValue({ message: "ElevenLabs rejected the API key" });
    await dashboard([provider(3, "elevenlabs", "ElevenLabs", null)], status());
    expect(screen.getByText("ElevenLabs rejected the API key.")).toBeInTheDocument();
  });

  it("does not ask ElevenLabs about a paused account", async () => {
    await dashboard([{ ...provider(3, "elevenlabs", "ElevenLabs", null), sync_paused: true }], status());
    expect(mockedTauri.getElevenLabsState).not.toHaveBeenCalled();
    expect(screen.getByText(/^Paused, so ElevenLabs is not asked/)).toBeInTheDocument();
    expect(screen.getByText("paused")).toBeInTheDocument();
    expect(screen.queryByText("Remaining")).not.toBeInTheDocument();
  });
});

describe("add screen", () => {
  const PROPOSED = "C:\\Users\\you\\.claude-accounts\\work";
  const at = (folder: string, over: Partial<ClaudeFolderSignIn> = {}): ClaudeFolderSignIn => ({
    is_default: false,
    folder,
    sign_in: signIn({ state: "signed_out", email: null, organization: null, plan_label: null, expires_at: null }),
    subscription_id: null,
    same_account_as: [],
    sign_in_pending: false,
    ...over,
  });
  const home = at("C:\\Users\\you\\.claude", {
    is_default: true,
    sign_in: signIn({ email: "alex@example.com", organization: null, plan_label: "Max" }),
  });
  /** Answers for the new folder, one after the other; the last one repeats. */
  function answers(...next: (ClaudeFolderSignIn | { message: string })[]) {
    mocked.getClaudeSignIn.mockImplementation(async (folder) => {
      if (folder === null) return home;
      const answer = next.length > 1 ? next.shift()! : next[0];
      if ("message" in answer) throw answer;
      return answer;
    });
  }

  async function setup() {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const user = userEvent.setup({ advanceTimers: vi.advanceTimersByTime });
    mocked.proposeClaudeFolder.mockResolvedValue({ folder: PROPOSED, exists: false });
    render(
      <MemoryRouter initialEntries={["/subscriptions/add"]}>
        <Sidebar onRefresh={() => {}} />
        <Routes>
          <Route path="/subscriptions/add" element={<AddSubscription />} />
          <Route path="/" element={<div>Dashboard</div>} />
        </Routes>
      </MemoryRouter>,
    );
    await act(async () => {});
    await act(async () => {});
    return user;
  }
  afterEach(() => {
    vi.useRealTimers();
  });
  const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
  async function nameIt(user: ReturnType<typeof userEvent.setup>) {
    await user.type(screen.getByLabelText("Name"), "Work");
    await wait(300);
    expect(screen.getByLabelText("Profile folder")).toHaveValue(PROPOSED);
    await user.click(button("Continue"));
    await act(async () => {});
  }
  const currentStep = () => document.querySelector('[aria-current="step"] h3')?.textContent;

  it("goes from the name to the first reading", async () => {
    const signedOut = at(PROPOSED);
    const pending = at(PROPOSED, { sign_in_pending: true });
    const done = at(PROPOSED, { sign_in: signIn(), same_account_as: [7] });
    mocked.listClaudeSubscriptions.mockResolvedValue([sub(7, "Office")]);
    answers(signedOut, pending, done);
    mocked.openClaudeSignIn.mockResolvedValue({ opened: true, folder: PROPOSED, command: "claude login work", shell: "powershell" });
    mocked.addClaudeSubscription.mockResolvedValue(sub(9, "Work", { reading: null }));
    let finish!: () => void;
    mocked.refreshClaudeSubscription.mockReturnValue(
      new Promise((resolve) => {
        finish = () => resolve({
          checked: true,
          reading_age_seconds: 0,
          subscription: sub(9, "Work", { reading: reading([limit("s", "5-hour session", 12), limit("w", "7-day, all models", 31)]) }),
        });
      }),
    );
    const user = await setup();
    expect(button("Add provider")).toHaveAttribute("aria-current", "page");
    expect(button("Add subscription")).toBeDisabled();

    await nameIt(user);
    expect(mocked.proposeClaudeFolder).toHaveBeenLastCalledWith("Work");
    expect(currentStep()).toBe("Sign in");
    expect(screen.getByRole("heading", { name: "Sign in" })).toHaveFocus();

    await user.click(button("Open sign-in"));
    expect(mocked.openClaudeSignIn).toHaveBeenCalledExactlyOnceWith(PROPOSED);
    expect(await screen.findByText("claude login work")).toBeInTheDocument();
    expect(screen.getByText(/Waiting for you to finish/)).toBeInTheDocument();
    await wait(3100);
    expect(currentStep()).toBe("Sign in");
    await wait(3100);
    expect(currentStep()).toBe("Add it");
    expect(screen.getByText("Signed in as j•••@company.example · Acme Inc · Team")).toBeInTheDocument();
    expect(screen.getByText(/same account as Office/)).toBeInTheDocument();
    const polls = mocked.getClaudeSignIn.mock.calls.length;
    await wait(10_000);
    expect(mocked.getClaudeSignIn).toHaveBeenCalledTimes(polls);

    await user.click(button("Add subscription"));
    expect(mocked.addClaudeSubscription).toHaveBeenCalledExactlyOnceWith("Work", PROPOSED);
    expect(await screen.findByText(/Taking the first reading/)).toBeInTheDocument();
    expect(mocked.refreshClaudeSubscription).toHaveBeenCalledExactlyOnceWith(9);
    await act(async () => finish());
    expect(screen.getByText("First reading: 5-hour session 12% · 7-day, all models 31%")).toBeInTheDocument();
    expect(document.body.textContent).not.toMatch(/jane@|alex@/);

    const order = [mocked.proposeClaudeFolder, mocked.openClaudeSignIn, mocked.addClaudeSubscription, mocked.refreshClaudeSubscription]
      .map((f) => f.mock.invocationCallOrder[0]);
    expect(order).toEqual([...order].sort((a, b) => a - b));
    await user.click(screen.getByRole("link", { name: "Go to the dashboard" }));
    expect(screen.getByText("Dashboard")).toBeInTheDocument();
  });

  it("never shows the address in an organization named after it", async () => {
    answers(at(PROPOSED, { sign_in: signIn({ organization: "jane@company.example's Organization", plan_label: "Max" }) }));
    const user = await setup();
    await nameIt(user);
    expect(screen.getByText("Signed in as j•••@company.example · Max")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("jane@");
  });

  it("does not add the account that is being replaced, and stops asking once added", async () => {
    const signedIn = (pending: boolean) => at(PROPOSED, { sign_in: signIn(), sign_in_pending: pending });
    answers(signedIn(false), signedIn(true));
    mocked.openClaudeSignIn.mockResolvedValue({ opened: true, folder: PROPOSED, command: "claude login work", shell: "powershell" });
    mocked.addClaudeSubscription.mockResolvedValue(sub(9, "Work"));
    mocked.refreshClaudeSubscription.mockResolvedValue({ checked: true, reading_age_seconds: 0, subscription: sub(9, "Work") });
    const user = await setup();
    await nameIt(user);
    await user.click(button("Use a different account"));
    await wait(3100);
    const add = button("Add subscription");
    expect(add).toHaveAttribute("aria-disabled", "true");
    expect(add).toHaveAccessibleDescription(/^Finish the new sign-in first/);
    await user.click(add);
    expect(mocked.addClaudeSubscription).not.toHaveBeenCalled();

    answers(at(PROPOSED, { sign_in: signIn({ email: "new@company.example" }) }));
    await wait(3100);
    expect(add).toHaveAttribute("aria-disabled", "false");
    await user.click(add);
    expect(mocked.addClaudeSubscription).toHaveBeenCalledOnce();
    const polls = mocked.getClaudeSignIn.mock.calls.length;
    await wait(60_000);
    expect(mocked.getClaudeSignIn).toHaveBeenCalledTimes(polls);
  });

  it("locks the fields during the check and shows the folder that was checked", async () => {
    let finish!: (info: ClaudeFolderSignIn) => void;
    const user = await setup();
    await user.type(screen.getByLabelText("Name"), "Work");
    await wait(300);
    mocked.getClaudeSignIn.mockReturnValue(new Promise((resolve) => (finish = resolve)));
    await user.click(button("Continue"));
    mocked.proposeClaudeFolder.mockResolvedValue({ folder: "C:\\other", exists: false });
    await user.type(screen.getByLabelText("Name"), "shop");
    await user.type(screen.getByLabelText("Profile folder"), "x");
    await wait(500);
    expect(screen.getByLabelText("Name")).toHaveValue("Work");
    const used = "C:\\Users\\you\\.claude-accounts\\Work";
    await act(async () => finish(at(used, { sign_in: signIn() })));
    expect(screen.getByLabelText("Profile folder")).toHaveValue(used);
    mocked.addClaudeSubscription.mockReturnValue(new Promise(() => {}));
    await user.click(button("Add subscription"));
    expect(mocked.addClaudeSubscription).toHaveBeenCalledExactlyOnceWith("Work", used);
  });

  it("waits for the folder of the current name when Enter comes first", async () => {
    answers(at(PROPOSED));
    const user = await setup();
    mocked.proposeClaudeFolder.mockImplementation(async (name) => ({ folder: `C:\\accounts\\${name}`, exists: false }));
    const name = screen.getByLabelText("Name");
    await user.type(name, "Work");
    await wait(300);
    await user.type(name, "shop{Enter}");
    await wait(500);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(mocked.getClaudeSignIn).toHaveBeenLastCalledWith("C:\\accounts\\Workshop");
    expect(mocked.getClaudeSignIn).not.toHaveBeenCalledWith("C:\\accounts\\Work");
    expect(currentStep()).toBe("Sign in");
  });

  it("does not ask for a folder when Enter follows the name at once", async () => {
    answers(at(PROPOSED));
    const user = await setup();
    await user.type(screen.getByLabelText("Name"), "Work{Enter}");
    await wait(0);
    expect(screen.queryByText("Enter a folder for this sign-in.")).not.toBeInTheDocument();
    expect(mocked.getClaudeSignIn).toHaveBeenLastCalledWith(PROPOSED);
  });

  it("skips the sign-in for a folder that is signed in, and reports a failed first check", async () => {
    answers(at(PROPOSED, { sign_in: signIn() }));
    mocked.addClaudeSubscription.mockResolvedValue(sub(9, "Work", { reading: null }));
    mocked.refreshClaudeSubscription.mockResolvedValue({
      checked: true, reading_age_seconds: null, subscription: sub(9, "Work", { reading: null, last_check: failedCheck() }),
    });
    const user = await setup();
    await nameIt(user);
    expect(currentStep()).toBe("Add it");
    expect(mocked.openClaudeSignIn).not.toHaveBeenCalled();
    await user.click(button("Add subscription"));
    expect(await screen.findByText(/“Work” was added, but there is no reading yet\. Claude Code did not answer/)).toBeInTheDocument();
  });

  it("puts the command first when no window opens, and handles the wrong kind of account", async () => {
    answers(
      at(PROPOSED),
      at(PROPOSED, { sign_in_pending: true, sign_in: signIn({ state: "not_subscription", plan_label: null }) }),
      at(PROPOSED),
    );
    mocked.openClaudeSignIn.mockResolvedValue({ opened: false, folder: PROPOSED, command: "claude login work", shell: "sh" });
    const user = await setup();
    await nameIt(user);
    await user.click(button("Open sign-in"));
    expect(await screen.findByText("Run this command in a terminal to sign in.")).toBeInTheDocument();
    await wait(3100);
    expect(screen.getByText(/j•••@company\.example is signed in, but not with a Claude subscription/)).toBeInTheDocument();
    expect(button("Add subscription")).toBeDisabled();
    await wait(3100);
    expect(screen.getByText(/not completed within 15 minutes/)).toBeInTheDocument();
    expect(button("Open sign-in again")).toBeInTheDocument();
  });

  it("keeps a folder the user has typed, and shows why one is refused", async () => {
    answers({ message: "The folder must be a full path, such as C:\\work." });
    const user = await setup();
    mocked.proposeClaudeFolder.mockResolvedValue({ folder: PROPOSED, exists: true });
    await user.type(screen.getByLabelText("Name"), "Wo");
    await wait(300);
    expect(screen.getByText(/already exists and may still be signed in/)).toBeInTheDocument();
    const folder = screen.getByLabelText("Profile folder");
    await user.clear(folder);
    await user.type(folder, "work");
    await user.type(screen.getByLabelText("Name"), "rk");
    await wait(300);
    expect(folder).toHaveValue("work");
    await user.click(button("Continue"));
    expect(await screen.findByText(/must be a full path/)).toBeInTheDocument();
    expect(folder).toHaveAccessibleDescription(/must be a full path/);
    expect(currentStep()).toBe("Name it");
  });

  it("refuses a folder another subscription uses", async () => {
    mocked.listClaudeSubscriptions.mockResolvedValue([sub(7, "Office")]);
    answers(at(PROPOSED, { sign_in: signIn(), subscription_id: 7 }));
    const user = await setup();
    await nameIt(user);
    expect(screen.getByText("Office already uses this folder. Choose another one.")).toBeInTheDocument();
    expect(currentStep()).toBe("Name it");
  });

  it("adds the default sign-in", async () => {
    answers(at(PROPOSED));
    mocked.addClaudeSubscription.mockResolvedValue(sub(9, "Claude", { is_default: true }));
    mocked.refreshClaudeSubscription.mockResolvedValue({ checked: true, reading_age_seconds: 0, subscription: sub(9, "Claude") });
    const user = await setup();
    expect(screen.getByText("a•••@example.com · Max")).toBeInTheDocument();
    await user.click(button("Add the default sign-in"));
    expect(mocked.addClaudeSubscription).toHaveBeenCalledExactlyOnceWith("Claude", null);
    expect(await screen.findByText("First reading: 7-day, all models 31%")).toBeInTheDocument();
    expect(screen.getByText("Added")).toBeInTheDocument();
  });

  it("knows a default sign-in that is already added", async () => {
    mocked.listClaudeSubscriptions.mockResolvedValue([sub(1, "Mine", { is_default: true, folder: "C:\\Users\\you\\.claude" })]);
    answers(at(PROPOSED));
    await setup();
    expect(screen.getByText("Added")).toBeInTheDocument();
    expect(screen.getByText("j•••@company.example · Team")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Add the default sign-in" })).not.toBeInTheDocument();
  });

  it("disables adding without a usable Claude Code and takes its location", async () => {
    mocked.getClaudeProgram.mockResolvedValue(missing);
    answers(at(PROPOSED));
    mocked.setClaudeProgramPath.mockRejectedValueOnce({ message: "This program is not Claude Code." });
    mocked.setClaudeProgramPath.mockResolvedValueOnce(program({ custom_path: "D:\\claude.exe" }));
    const user = await setup();
    expect(screen.getByText(missing.problem!)).toBeInTheDocument();
    expect(screen.getByText(/2\.1\.273 or later · not found/)).toBeInTheDocument();
    expect(screen.getByLabelText("Name")).toBeDisabled();
    expect(button("Continue")).toBeDisabled();
    expect(mocked.getClaudeSignIn).not.toHaveBeenCalled();

    await user.type(screen.getByLabelText("Location of Claude Code"), "D:\\claude.exe");
    await user.click(button("Use this location"));
    expect(await screen.findByText("This program is not Claude Code.")).toBeInTheDocument();
    await user.click(button("Use this location"));
    expect(await screen.findByText(/installed: 2\.1\.357/)).toBeInTheDocument();
    expect(screen.queryByLabelText("Location of Claude Code")).not.toBeInTheDocument();
    expect(screen.getByLabelText("Name")).toBeEnabled();
    expect(mocked.getClaudeSignIn).toHaveBeenCalledWith(null);
  });
});

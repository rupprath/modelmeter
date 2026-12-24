import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { Providers } from "../pages/Providers";
import { applyOrder, deriveStatus, errorText, keyWarning, moveId } from "../pages/providers/helpers";
import * as subsApi from "../lib/subscriptions";
import type { ClaudeSubscription } from "../lib/subscriptions";
import * as api from "../lib/tauri";
import type { Provider, ProviderKindMeta, ProviderSyncCompleteEvent, SyncStatus, WorkerState } from "../lib/types";

vi.mock("../lib/tauri", () => ({
  addProvider: vi.fn(),
  getSyncStatus: vi.fn(),
  onProviderSyncComplete: vi.fn(),
  removeProvider: vi.fn(),
  reorderProviders: vi.fn(),
  replaceProviderKey: vi.fn(),
  testProviderKey: vi.fn(),
  triggerSyncAll: vi.fn(),
  triggerSyncProvider: vi.fn(),
  updateProvider: vi.fn(),
  validateProviderKey: vi.fn(),
}));
vi.mock("../lib/subscriptions", () => ({
  listClaudeSubscriptions: vi.fn(),
  onClaudeSubscriptionsChanged: vi.fn(),
  openClaudeSignIn: vi.fn(),
  refreshClaudeSubscription: vi.fn(),
}));
const mocked = vi.mocked(api);
const mockedSubs = vi.mocked(subsApi);

const now = Math.floor(Date.now() / 1000);

const provider = (over: Partial<Provider>): Provider => ({
  id: 1,
  provider_type: "openai",
  display_name: "OpenAI",
  account_label: null,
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
  created_at: 1772500000,
  ...over,
});

const kind = (slug: string, name: string, over: Partial<ProviderKindMeta> = {}): ProviderKindMeta => ({
  slug,
  display_name: name,
  short: name[0],
  color: "#123456",
  key_docs_url: `https://example.com/${slug}/keys`,
  key_label: "API key",
  key_help: null,
  key_is_secret: true,
  key_required: true,
  allows_multiple: true,
  ...over,
});

const OPENAI_HELP = "Needs an Admin API key. Project keys do not work.";

const kinds = [
  kind("claude_code", "Claude", {
    key_required: false,
    key_docs_url: null,
    key_label: "",
  }),
  kind("openai", "OpenAI", { key_label: "Admin API key", key_help: OPENAI_HELP }),
  kind("elevenlabs", "ElevenLabs", { key_label: "API Key" }),
  kind("anthropic", "Anthropic", { key_label: "Admin API key", key_help: "Anthropic help from the backend." }),
];

const ANTHROPIC_WARNING =
  "This does not look like an Admin API key, which starts with sk-ant-admin. Anthropic refuses a regular API key for usage data.";
const OPENAI_WARNING =
  "This looks like a project key. OpenAI refuses project keys for usage data; an admin key is needed.";

const claude = provider({ id: 1, provider_type: "claude_code", display_name: "Claude plan", key_hint: null });
const openai = provider({ id: 2, account_label: "Work" });
const failing = provider({
  id: 3,
  provider_type: "elevenlabs",
  display_name: "ElevenLabs",
  key_hint: "e210",
  last_sync_status: "failed",
  last_error_kind: "auth",
  last_error_message: "The provider rejected the API key.",
  last_error_detail: "auth (HTTP 401)",
  failing_since: now - 7200,
  consecutive_failures: 3,
});
const all = [claude, openai, failing];

const FOLDER = "C:\\Users\\you\\.claude-accounts\\work";
const subscription = (over: Partial<ClaudeSubscription> = {}): ClaudeSubscription => ({
  id: 1,
  name: "Claude plan",
  account_label: null,
  sync_paused: false,
  is_default: false,
  folder: FOLDER,
  sign_in: {
    state: "signed_in",
    email: "jane@company.example",
    organization: "Acme Inc",
    subscription_type: "team",
    plan_label: "Team",
    expires_at: null,
    checked_at: now,
  },
  same_account_as: [],
  reading: null,
  last_check: null,
  checking: false,
  next_check_at: null,
  refresh_available_at: null,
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

let emitSync: (e: ProviderSyncCompleteEvent) => void;

beforeEach(() => {
  vi.resetAllMocks();
  mocked.getSyncStatus.mockResolvedValue(status());
  mocked.onProviderSyncComplete.mockImplementation(async (handler) => {
    emitSync = handler;
    return () => {};
  });
  mockedSubs.listClaudeSubscriptions.mockResolvedValue([subscription()]);
  mockedSubs.onClaudeSubscriptionsChanged.mockResolvedValue(() => {});
  mocked.triggerSyncAll.mockResolvedValue();
  mocked.triggerSyncProvider.mockResolvedValue();
  mocked.validateProviderKey.mockResolvedValue({ status: "valid" });
});

function setup(providers: Provider[] = all, sync: SyncStatus | null = status(), providerKinds = kinds) {
  const user = userEvent.setup();
  const onProvidersChanged = vi.fn();
  const view = render(
    <MemoryRouter>
      <Routes>
        <Route
          path="/"
          element={
            <Providers
              providers={providers}
              providerKinds={providerKinds}
              syncStatus={sync}
              lastSyncedAt={null}
              onProvidersChanged={onProvidersChanged}
            />
          }
        />
        <Route path="/subscriptions/add" element={<div>Add screen</div>} />
      </Routes>
    </MemoryRouter>,
  );
  return { user, onProvidersChanged, ...view };
}

const button = (name: string | RegExp) => screen.getByRole("button", { name });
const rowNames = () =>
  screen.getAllByRole("button", { name: /^Reorder / }).map((b) => b.getAttribute("aria-label")!.slice(8));

async function openEdit(user: ReturnType<typeof userEvent.setup>, name = "OpenAI · Work") {
  await user.click(button(`Edit ${name}`));
  return within(screen.getByRole("form", { name: `Edit ${name}` }));
}

describe("helpers", () => {
  it("derives one status per provider", () => {
    expect(deriveStatus(openai, null)).toBe("healthy");
    expect(deriveStatus(failing, null)).toBe("failing");
    expect(deriveStatus(provider({ last_sync_status: "never" }), null)).toBe("never");
    expect(deriveStatus({ ...failing, sync_paused: true }, null)).toBe("paused");
    expect(deriveStatus(openai, status({ paused: true }))).toBe("paused");
    expect(deriveStatus(failing, status({ paused: true }))).toBe("failing");
    const waiting = status({ providers: { 2: { state: "waiting_to_retry" }, 3: { state: "waiting_to_retry" } } });
    expect(deriveStatus(openai, waiting)).toBe("retrying");
    expect(deriveStatus(failing, waiting)).toBe("failing");
    expect(deriveStatus({ ...openai, sync_paused: true }, waiting)).toBe("paused");
  });

  it("warns only about a key that cannot be an admin key", () => {
    for (const key of ["", "   ", "s", "sk-ant-ad", "sk-ant-admin", " sk-ant-admin01-abc "]) {
      expect(keyWarning("anthropic", key)).toBeNull();
    }
    for (const key of ["sk-ant-api03-abc", " sk-ant-api", "sk-proj-abc"]) {
      expect(keyWarning("anthropic", key)).toBe(ANTHROPIC_WARNING);
    }
    expect(keyWarning("openai", " sk-proj-abc")).toBe(OPENAI_WARNING);
    for (const key of ["", "sk-pro", "sk-admin-abc"]) expect(keyWarning("openai", key)).toBeNull();
    expect(keyWarning("elevenlabs", "sk-proj-abc")).toBeNull();
    expect(keyWarning("elevenlabs", "sk-ant-api03-abc")).toBeNull();
  });

  it("turns command errors into sentences", () => {
    expect(errorText({ message: "sync is paused" })).toBe("Sync is paused.");
    expect(errorText("Done!")).toBe("Done!");
    expect(errorText(null)).toBe("Something went wrong.");
  });

  it("moves ids and tolerates added and removed providers", () => {
    expect(moveId([1, 2, 3], 1, 1)).toEqual([2, 1, 3]);
    expect(moveId([1, 2, 3], 3, 99)).toEqual([1, 2, 3]);
    expect(applyOrder(all, [3, 9, 1]).map((p) => p.id)).toEqual([3, 1, 2]);
  });
});

describe("provider rows", () => {
  it("shows identity, key hint and a worded status", async () => {
    setup([...all, provider({ id: 4, sync_paused: true, display_name: "Side" })]);
    expect(screen.getByText("4 connected · drag a handle to reorder within a dashboard section")).toBeInTheDocument();
    expect(screen.getAllByText(/API key ••••4f2a · added/)).toHaveLength(2);
    expect(await screen.findByText("Claude subscription · j•••@company.example · Team")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("jane@");
    expect(screen.getAllByText("Healthy")).toHaveLength(2);
    expect(screen.getByText("Sync failing")).toBeInTheDocument();
    expect(screen.getByText("Paused")).toBeInTheDocument();
    expect(button("Sync Side")).toBeDisabled();
  });

  it("shows live sync state and refreshes when a sync completes", async () => {
    const running = status({ providers: { 2: { state: "running" } } });
    mocked.getSyncStatus.mockResolvedValue(status());
    const { onProvidersChanged } = setup(all, running);
    expect(within(screen.getAllByRole("listitem")[1]).getByText("Syncing…")).toBeInTheDocument();
    await act(async () =>
      emitSync({ provider_id: 2, status: "succeeded", reason: null, error_kind: null, message: null, timestamp: now }),
    );
    expect(onProvidersChanged).toHaveBeenCalled();
    expect(screen.queryByText("Syncing…")).not.toBeInTheDocument();
  });

  it("shows a wait for a retry as its own state, and lets the user sync meanwhile", async () => {
    const waiting = status({ indicator: "spinner", providers: { 2: { state: "waiting_to_retry" } } });
    mocked.getSyncStatus.mockResolvedValue(waiting);
    const { user } = setup([openai], waiting);
    const row = within(screen.getByRole("listitem"));
    expect(row.getByText("Retrying shortly")).toBeInTheDocument();
    expect(row.getByText(/^Temporary problem, retrying shortly/)).toBeInTheDocument();
    expect(row.queryByText(/Healthy|Syncing…/)).not.toBeInTheDocument();
    expect(button("Sync all")).toHaveAttribute("aria-disabled", "false");
    mocked.getSyncStatus.mockResolvedValue(status({ providers: { 2: { state: "running" } } }));
    await user.click(button("Sync OpenAI · Work"));
    expect(mocked.triggerSyncProvider).toHaveBeenCalledExactlyOnceWith(2);
    expect(row.getByText("Syncing…")).toBeInTheDocument();
    expect(row.queryByText(/retrying shortly/)).not.toBeInTheDocument();
  });

  it("notices the end of a wait, for which there is no event", async () => {
    vi.useFakeTimers();
    try {
      const at = (state: WorkerState) => status({ providers: { 2: { state } } });
      mocked.getSyncStatus.mockResolvedValue(at("waiting_to_retry"));
      setup([openai], at("running"));
      await act(async () => void (await vi.advanceTimersByTimeAsync(1600)));
      expect(screen.getByText("Retrying shortly")).toBeInTheDocument();
      mocked.getSyncStatus.mockResolvedValue(at("running"));
      await act(async () => void (await vi.advanceTimersByTimeAsync(1600)));
      expect(screen.getByText("Syncing…", { selector: ".pv-when" })).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("syncs one provider and shows why a request was refused", async () => {
    mocked.triggerSyncProvider.mockRejectedValue({ message: "sync is paused" });
    const { user } = setup();
    await user.click(button("Sync OpenAI · Work"));
    expect(mocked.triggerSyncProvider).toHaveBeenCalledWith(2);
    expect(await screen.findByText("Could not start a sync. Sync is paused.")).toBeInTheDocument();
  });

  it("syncs all, and says so when the request was ignored", async () => {
    const { user } = setup();
    mocked.getSyncStatus.mockResolvedValue(status({ providers: { 2: { state: "running" } } }));
    await user.click(button("Sync all"));
    expect(mocked.triggerSyncAll).toHaveBeenCalledOnce();
    expect(screen.queryByText(/synced moments ago/)).not.toBeInTheDocument();
  });

  it("explains an ignored sync-all", async () => {
    const { user } = setup();
    await user.click(button("Sync all"));
    expect(await screen.findByText(/synced moments ago/)).toBeInTheDocument();
  });
});

describe("failing provider", () => {
  it("explains the failure and retries", async () => {
    const { user } = setup();
    const panel = within(screen.getByRole("group", { name: "Sync problem with ElevenLabs" }));
    expect(panel.getByText(/^Last 3 syncs failed · first failure /)).toBeInTheDocument();
    expect(panel.getByText(/The provider rejected the API key\. Data shown is from the last good sync on /)).toBeInTheDocument();
    await user.click(panel.getByRole("button", { name: "Retry now" }));
    expect(mocked.triggerSyncProvider).toHaveBeenCalledWith(3);
  });

  it("opens the edit panel at the key field", async () => {
    const { user } = setup();
    await user.click(button("Replace key"));
    expect(screen.getByRole("form", { name: "Edit ElevenLabs" })).toBeInTheDocument();
    expect(screen.getByLabelText("New API key")).toHaveFocus();
  });

  it("copies the technical detail and confirms", async () => {
    const { user } = setup();
    await user.click(button("Copy details"));
    expect(await screen.findByText("Copied")).toBeInTheDocument();
    expect(await navigator.clipboard.readText()).toBe("auth (HTTP 401)");
  });

  it("offers a subscription a new sign-in instead of a new key", async () => {
    mockedSubs.openClaudeSignIn.mockResolvedValue({
      opened: false, folder: FOLDER, command: "claude login work", shell: "sh",
    });
    const { user } = setup([{ ...failing, id: 1, provider_type: "claude_code" }]);
    expect(button("Retry now")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Replace key" })).not.toBeInTheDocument();
    await user.click(await screen.findByRole("button", { name: "Sign in again" }));
    expect(mockedSubs.openClaudeSignIn).toHaveBeenCalledExactlyOnceWith(FOLDER);
    expect(await screen.findByText("claude login work")).toBeInTheDocument();
  });

  it("points to the Claude Code setup when the program is the problem", async () => {
    const { user } = setup([
      { ...failing, id: 1, provider_type: "claude_code", last_error_kind: "program", last_error_message: "Claude Code was not found." },
    ]);
    expect(screen.queryByRole("button", { name: "Sign in again" })).not.toBeInTheDocument();
    await user.click(screen.getByRole("link", { name: "Set up Claude Code" }));
    expect(screen.getByText("Add screen")).toBeInTheDocument();
  });

  it("says when the 5-minute rule declines a retry", async () => {
    mockedSubs.refreshClaudeSubscription.mockResolvedValue({
      checked: false,
      reading_age_seconds: null,
      subscription: subscription({
        last_check: {
          at: now - 120, succeeded: false, error_kind: "timeout", error_message: "", error_detail: null,
          failing_since: now, consecutive_failures: 1,
        },
      }),
    });
    const { user } = setup();
    await user.click(button("Sync Claude plan"));
    expect(await screen.findByText(/Claude plan: Last checked 2m ago\. .*every 5 minutes\.$/)).toBeInTheDocument();
    expect(mocked.triggerSyncProvider).not.toHaveBeenCalled();
  });
});

describe("editing", () => {
  it("saves only changed fields, then closes and restores focus", async () => {
    mocked.updateProvider.mockResolvedValue(openai);
    const { user, onProvidersChanged } = setup();
    const panel = await openEdit(user);
    expect(panel.getByLabelText("Display name")).toHaveFocus();
    await user.clear(panel.getByLabelText(/Account label/));
    const pause = panel.getByRole("switch", { name: "Pause syncing for this provider" });
    expect(pause).toHaveAttribute("aria-checked", "false");
    await user.click(pause);
    await user.click(panel.getByRole("button", { name: "Save" }));
    expect(mocked.updateProvider).toHaveBeenCalledExactlyOnceWith(2, { account_label: null, sync_paused: true });
    expect(onProvidersChanged).toHaveBeenCalled();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
    expect(button("Edit OpenAI · Work")).toHaveFocus();
  });

  it("sends nothing when nothing changed", async () => {
    const { user } = setup();
    const panel = await openEdit(user);
    await user.click(panel.getByRole("button", { name: "Save" }));
    expect(mocked.updateProvider).not.toHaveBeenCalled();
    expect(screen.queryByRole("form")).not.toBeInTheDocument();
  });

  it("rejects a blank name and shows save errors in the panel", async () => {
    mocked.updateProvider.mockRejectedValue({ message: "This provider no longer exists." });
    const { user } = setup();
    const panel = await openEdit(user);
    const name = panel.getByLabelText("Display name");
    await user.clear(name);
    await user.click(panel.getByRole("button", { name: "Save" }));
    expect(name).toHaveAccessibleDescription("Enter a display name.");
    await user.type(name, "New");
    await user.click(panel.getByRole("button", { name: "Save" }));
    expect(await panel.findByText("Not saved. This provider no longer exists.")).toBeInTheDocument();
  });

  it("keeps one panel open and hides key parts for the no-key provider", async () => {
    const { user } = setup();
    await openEdit(user);
    const panel = await openEdit(user, "Claude plan");
    expect(screen.getAllByRole("form")).toHaveLength(1);
    expect(panel.queryByRole("button", { name: /Replace key|Test/ })).not.toBeInTheDocument();
    expect(panel.queryByText(/Replacing the key/)).not.toBeInTheDocument();
    expect(panel.getByLabelText("Claude Code folder")).toHaveValue(FOLDER);
    expect(panel.getByLabelText("Claude Code folder")).toHaveAttribute("readonly");
    mocked.testProviderKey.mockResolvedValue({ status: "valid" });
    await user.click(panel.getByRole("button", { name: "Check sign-in" }));
    expect(mocked.testProviderKey).toHaveBeenCalledWith(1);
    expect(await panel.findByText("The sign-in works.")).toBeInTheDocument();
    await user.click(panel.getByRole("button", { name: "Remove this subscription…" }));
    expect(panel.getByText(/folder and the sign-in in it are not touched/)).toBeInTheDocument();
  });

  it("closes only its own panel when a slow save ends", async () => {
    let finish!: (p: Provider) => void;
    mocked.updateProvider.mockReturnValue(new Promise((resolve) => (finish = resolve)));
    const { user, onProvidersChanged } = setup();
    const first = await openEdit(user);
    await user.type(first.getByLabelText("Display name"), "x");
    await user.click(first.getByRole("button", { name: "Save" }));
    // Being saved, so there is nothing to lose and nothing to ask.
    const second = await openEdit(user, "ElevenLabs");
    await user.type(second.getByLabelText("Display name"), " 2");
    await act(async () => finish(openai));
    expect(onProvidersChanged).toHaveBeenCalled();
    expect(second.getByLabelText("Display name")).toHaveValue("ElevenLabs 2");
    expect(second.getByLabelText("Display name")).toHaveFocus();
  });

  it("reports a save that fails after another panel was opened", async () => {
    let fail!: (e: unknown) => void;
    mocked.updateProvider.mockReturnValue(new Promise((_, reject) => (fail = reject)));
    const { user } = setup();
    const first = await openEdit(user);
    await user.type(first.getByLabelText("Display name"), "x");
    await user.click(first.getByRole("button", { name: "Save" }));
    await openEdit(user, "ElevenLabs");
    await act(async () => fail({ message: "database is locked" }));
    expect(screen.getByText("OpenAI · Work: Not saved. Database is locked.")).toBeInTheDocument();
  });

  it("closes only its own panel when a slow removal ends", async () => {
    let finish!: (ok: boolean) => void;
    mocked.removeProvider.mockReturnValue(new Promise((resolve) => (finish = resolve)));
    const { user } = setup();
    const first = await openEdit(user);
    await user.click(first.getByRole("button", { name: /Remove provider and its history/ }));
    await user.click(first.getByRole("button", { name: "Remove and delete history" }));
    const second = await openEdit(user, "ElevenLabs");
    await user.type(second.getByLabelText("Display name"), " 2");
    await act(async () => finish(true));
    expect(second.getByLabelText("Display name")).toHaveValue("ElevenLabs 2");
  });

  it("asks before another row's panel discards changes", async () => {
    const { user } = setup();
    const first = await openEdit(user);
    await user.type(first.getByLabelText("Display name"), " EU");
    await user.click(button("Edit ElevenLabs"));
    expect(first.getByText("Discard unsaved changes to OpenAI · Work?")).toBeInTheDocument();
    expect(first.getByRole("button", { name: "Keep editing" })).toHaveFocus();
    await user.click(first.getByRole("button", { name: "Keep editing" }));
    expect(first.getByLabelText("Display name")).toHaveValue("OpenAI EU");
    expect(first.getByLabelText("Display name")).toHaveFocus();

    await user.click(button("Edit ElevenLabs"));
    await user.click(first.getByRole("button", { name: "Discard changes" }));
    expect(screen.queryByRole("form", { name: "Edit OpenAI · Work" })).not.toBeInTheDocument();
    expect(screen.getByRole("form", { name: "Edit ElevenLabs" })).toBeInTheDocument();
    expect(mocked.updateProvider).not.toHaveBeenCalled();
    const again = await openEdit(user);
    expect(again.getByLabelText("Display name")).toHaveValue("OpenAI");
  });

  it("removes only after a confirmation that names the provider", async () => {
    mocked.removeProvider.mockResolvedValue(true);
    const { user, onProvidersChanged } = setup();
    const panel = await openEdit(user);
    await user.click(panel.getByRole("button", { name: /Remove provider and its history/ }));
    expect(mocked.removeProvider).not.toHaveBeenCalled();
    expect(panel.getByText("Remove OpenAI · Work?")).toBeInTheDocument();
    expect(panel.getByRole("button", { name: "Keep provider" })).toHaveFocus();
    await user.click(panel.getByRole("button", { name: "Remove and delete history" }));
    expect(mocked.removeProvider).toHaveBeenCalledExactlyOnceWith(2);
    await waitFor(() => expect(onProvidersChanged).toHaveBeenCalled());
  });
});

describe("keys", () => {
  const SECRET = "sk-admin-SECRET";

  async function replace(user: ReturnType<typeof userEvent.setup>) {
    const panel = await openEdit(user);
    await user.click(panel.getByRole("button", { name: "Replace key" }));
    await user.type(panel.getByLabelText("New Admin API key"), SECRET);
    await user.click(panel.getByRole("button", { name: "Check and replace" }));
    expect(mocked.replaceProviderKey).toHaveBeenCalledWith(2, SECRET);
    return panel;
  }
  const keyIsGone = () => {
    expect(screen.queryByDisplayValue(SECRET)).not.toBeInTheDocument();
    expect(document.body.textContent).not.toContain(SECRET);
  };

  it("reports a stored key and returns to the masked view", async () => {
    mocked.replaceProviderKey.mockResolvedValue({ status: "valid" });
    const { user, onProvidersChanged } = setup();
    const panel = await replace(user);
    expect(await panel.findByText(/Key replaced\. All history was kept/)).toBeInTheDocument();
    expect(panel.getByLabelText(/hidden, ending in 4f2a/)).toHaveValue("••••••••••••••••4f2a");
    expect(onProvidersChanged).toHaveBeenCalled();
    keyIsGone();
  });

  it.each([
    [{ status: "invalid", reason: "Key format is invalid." }, "The key was not changed. Key format is invalid."],
    [
      { status: "insufficient_permission", hint: "Admin API key required." },
      "The key was not changed. Insufficient permission: Admin API key required.",
    ],
  ] as const)("reports a refused key: $0.status", async (result, text) => {
    mocked.replaceProviderKey.mockResolvedValue(result);
    const { user, onProvidersChanged } = setup();
    const panel = await replace(user);
    expect(await panel.findByRole("alert")).toHaveTextContent(text);
    expect(panel.getByLabelText("New Admin API key")).toHaveValue("");
    expect(onProvidersChanged).not.toHaveBeenCalled();
    keyIsGone();
  });

  it("reports an unreachable provider", async () => {
    mocked.replaceProviderKey.mockRejectedValue({ message: "Could not reach the provider." });
    const { user } = setup();
    const panel = await replace(user);
    expect(await panel.findByText("The key was not changed. Could not reach the provider.")).toBeInTheDocument();
    keyIsGone();
  });

  it("does not let Save discard a typed key", async () => {
    const { user } = setup();
    const panel = await openEdit(user);
    await user.click(panel.getByRole("button", { name: "Replace key" }));
    await user.type(panel.getByLabelText("New Admin API key"), SECRET);
    await user.click(panel.getByRole("button", { name: "Save" }));
    expect(panel.getByText(/has not been stored yet/)).toBeInTheDocument();
    expect(mocked.updateProvider).not.toHaveBeenCalled();
  });

  it("says which key is needed while replacing, where there is something to say", async () => {
    const { user } = setup();
    const panel = await openEdit(user);
    expect(panel.queryByText(OPENAI_HELP)).not.toBeInTheDocument();
    await user.click(panel.getByRole("button", { name: "Replace key" }));
    expect(panel.getByLabelText("New Admin API key")).toHaveAccessibleDescription(OPENAI_HELP);

    await user.click(panel.getByRole("button", { name: "Keep current" }));
    const other = await openEdit(user, "ElevenLabs");
    await user.click(other.getByRole("button", { name: "Replace key" }));
    expect(other.getByLabelText("New API key")).not.toHaveAttribute("aria-describedby");
  });

  it("warns about a project key while replacing, without blocking the check", async () => {
    const { user } = setup();
    const panel = await openEdit(user);
    await user.click(panel.getByRole("button", { name: "Replace key" }));
    const field = panel.getByLabelText("New Admin API key");
    await user.type(field, "sk-proj-abc");
    expect(panel.getByText(OPENAI_WARNING)).toBeInTheDocument();
    expect(field).toHaveAccessibleDescription(`${OPENAI_HELP} ${OPENAI_WARNING}`);
    expect(panel.getByRole("button", { name: "Check and replace" })).toBeEnabled();
    await user.clear(field);
    expect(panel.queryByText(OPENAI_WARNING)).not.toBeInTheDocument();
  });

  it("asks before another row discards a typed key, and forgets the key then", async () => {
    const { user } = setup();
    const panel = await openEdit(user);
    await user.click(panel.getByRole("button", { name: "Replace key" }));
    await user.type(panel.getByLabelText("New Admin API key"), SECRET);
    // The failing row's own "Replace key" opens its panel too.
    const failure = within(screen.getByRole("group", { name: "Sync problem with ElevenLabs" }));
    await user.click(failure.getByRole("button", { name: "Replace key" }));
    expect(panel.getByText(/the key you entered has not been stored/)).toBeInTheDocument();
    await user.click(panel.getByRole("button", { name: "Discard changes" }));
    const other = within(screen.getByRole("form", { name: "Edit ElevenLabs" }));
    expect(other.getByLabelText("New API key")).toHaveValue("");
    keyIsGone();
    const again = await openEdit(user);
    expect(again.queryByLabelText("New Admin API key")).not.toBeInTheDocument();
    keyIsGone();
    expect(mocked.replaceProviderKey).not.toHaveBeenCalled();
  });

  it("tests the stored key", async () => {
    mocked.testProviderKey.mockResolvedValueOnce({ status: "valid" });
    mocked.testProviderKey.mockResolvedValueOnce({ status: "invalid", reason: "No key is stored." });
    const { user } = setup();
    const panel = await openEdit(user);
    await user.click(panel.getByRole("button", { name: "Test" }));
    expect(await panel.findByText("The stored key works.")).toBeInTheDocument();
    await user.click(panel.getByRole("button", { name: "Test" }));
    expect(await panel.findByText("No key is stored.")).toBeInTheDocument();
  });
});

describe("reordering", () => {
  it("moves with the arrow keys, stores the full order and announces it", async () => {
    mocked.reorderProviders.mockResolvedValue([]);
    const { user, onProvidersChanged } = setup();
    button("Reorder OpenAI · Work").focus();
    await user.keyboard("{ArrowUp}");
    expect(mocked.reorderProviders).toHaveBeenCalledExactlyOnceWith([2, 1, 3]);
    expect(rowNames()).toEqual(["OpenAI · Work", "Claude plan", "ElevenLabs"]);
    expect(screen.getByText("OpenAI · Work moved to position 1 of 3")).toBeInTheDocument();
    expect(button("Reorder OpenAI · Work")).toHaveFocus();
    await waitFor(() => expect(onProvidersChanged).toHaveBeenCalled());
  });

  it("collapses moves made while an earlier one is being stored", async () => {
    let finish!: () => void;
    mocked.reorderProviders.mockImplementationOnce(() => new Promise((r) => { finish = () => r([]); }));
    mocked.reorderProviders.mockResolvedValue([]);
    const { user } = setup();
    button("Reorder Claude plan").focus();
    await user.keyboard("{ArrowDown}{ArrowDown}{ArrowUp}{ArrowDown}");
    expect(mocked.reorderProviders).toHaveBeenCalledTimes(1);
    await act(async () => finish());
    expect(mocked.reorderProviders).toHaveBeenCalledTimes(2);
    expect(mocked.reorderProviders).toHaveBeenLastCalledWith([2, 3, 1]);
  });

  it("puts the list back when storing fails", async () => {
    mocked.reorderProviders.mockRejectedValue({ message: "database is locked" });
    const { user } = setup();
    button("Reorder Claude plan").focus();
    await user.keyboard("{End}");
    expect(await screen.findByText(/The new order was not saved.*Database is locked\./)).toBeInTheDocument();
    expect(rowNames()).toEqual(["Claude plan", "OpenAI · Work", "ElevenLabs"]);
  });

  it("drags a row by its handle, and Escape cancels", async () => {
    mocked.reorderProviders.mockResolvedValue([]);
    setup();
    // Rows are 50px tall, laid out by their current position.
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      const top = [...(this.parentElement?.children ?? [])].indexOf(this) * 50;
      return { top, height: 50, bottom: top + 50 } as DOMRect;
    });
    const drag = (y: number) => {
      fireEvent.pointerDown(button("Reorder Claude plan"), { button: 0, clientY: 25 });
      fireEvent.pointerMove(window, { clientY: y });
    };
    drag(130);
    expect(rowNames()).toEqual(["OpenAI · Work", "ElevenLabs", "Claude plan"]);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(rowNames()[0]).toBe("Claude plan");
    expect(mocked.reorderProviders).not.toHaveBeenCalled();

    drag(80);
    await act(async () => {
      fireEvent.pointerUp(window);
    });
    expect(mocked.reorderProviders).toHaveBeenCalledExactlyOnceWith([2, 1, 3]);
    vi.restoreAllMocks();
  });
});

describe("adding", () => {
  it("offers adding from the empty state", async () => {
    const { user } = setup([]);
    await user.click(button("Add your first provider"));
    expect(screen.getByRole("dialog", { name: "Add provider" })).toBeInTheDocument();
    await user.keyboard("{Escape}");
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
    expect(button("Add provider")).toHaveFocus();
  });

  it("leads to the add screen for a Claude subscription, even with one already added", async () => {
    const { user } = setup();
    await user.click(button("Add provider"));
    const dialog = within(screen.getByRole("dialog"));
    await user.selectOptions(dialog.getByLabelText("Provider"), "claude_code");
    expect(dialog.queryByLabelText("Display name")).not.toBeInTheDocument();
    await user.click(dialog.getByRole("button", { name: "Continue" }));
    expect(screen.getByText("Add screen")).toBeInTheDocument();
    expect(mocked.addProvider).not.toHaveBeenCalled();
  });

  it("says which key is needed, where there is something to say", async () => {
    // A backend without the field counts as having nothing to say.
    const { key_help: _, ...withoutHelp } = kind("old", "Old");
    const { user } = setup([], status(), [...kinds, withoutHelp as ProviderKindMeta]);
    await user.click(button("Add your first provider"));
    const dialog = within(screen.getByRole("dialog"));
    const select = dialog.getByLabelText("Provider");

    await user.selectOptions(select, "anthropic");
    expect(dialog.getByRole("option", { name: "Anthropic (organization accounts only)" })).toBeInTheDocument();
    expect(dialog.getByText("Organization accounts only: needs an Admin API key")).toBeInTheDocument();
    expect(dialog.getByLabelText("Admin API key")).toHaveAccessibleDescription(/No Enterprise plan is needed\./);
    expect(dialog.queryByText("Anthropic help from the backend.")).not.toBeInTheDocument();

    await user.selectOptions(select, "openai");
    expect(dialog.getByText("Needs an admin key")).toBeInTheDocument();
    expect(dialog.getByLabelText("Admin API key")).toHaveAccessibleDescription(/Project keys \(sk-proj-…\)/);
    expect(dialog.queryByText(OPENAI_HELP)).not.toBeInTheDocument();

    await user.selectOptions(select, "old");
    expect(dialog.getByLabelText("API key")).not.toHaveAttribute("aria-describedby");
  });

  it("shows the backend's key help where there is no notice", async () => {
    const { user } = setup([], status(), [kind("other", "Other", { key_help: "Use a usage key." })]);
    await user.click(button("Add your first provider"));
    expect(screen.getByLabelText("API key")).toHaveAccessibleDescription("Use a usage key.");
  });

  it("warns about a regular Anthropic key without blocking or replacing the check", async () => {
    mocked.validateProviderKey.mockResolvedValue({ status: "insufficient_permission", hint: "Not an admin key." });
    const { user } = setup([]);
    await user.click(button("Add your first provider"));
    const dialog = within(screen.getByRole("dialog"));
    await user.selectOptions(dialog.getByLabelText("Provider"), "anthropic");
    await user.type(dialog.getByLabelText("Admin API key"), "sk-ant-ad");
    expect(dialog.queryByText(ANTHROPIC_WARNING)).not.toBeInTheDocument();
    await user.clear(dialog.getByLabelText("Admin API key"));
    await user.type(dialog.getByLabelText("Admin API key"), "sk-ant-api03-abc");
    expect(dialog.getByText(ANTHROPIC_WARNING)).toBeInTheDocument();
    await user.click(dialog.getByRole("button", { name: "Validate" }));
    expect(await dialog.findByText("Insufficient permission: Not an admin key.")).toBeInTheDocument();
    expect(dialog.getByText(ANTHROPIC_WARNING)).toBeInTheDocument();
  });

  it("drops the warning once the provider accepts the key", async () => {
    const { user } = setup([]);
    await user.click(button("Add your first provider"));
    const dialog = within(screen.getByRole("dialog"));
    await user.selectOptions(dialog.getByLabelText("Provider"), "anthropic");
    await user.type(dialog.getByLabelText("Admin API key"), "other-credential");
    await user.click(dialog.getByRole("button", { name: "Validate" }));
    expect(await dialog.findByText("Key is valid")).toBeInTheDocument();
    expect(dialog.queryByText(ANTHROPIC_WARNING)).not.toBeInTheDocument();
  });

  it("suggests a label for a second account", async () => {
    mocked.addProvider.mockResolvedValue(9);
    const { user, onProvidersChanged } = setup();
    await user.click(button("Add provider"));
    const dialog = within(screen.getByRole("dialog"));
    expect(dialog.getByLabelText("Provider")).toHaveValue("openai");
    expect(dialog.getByText(/You already have one OpenAI account/)).toBeInTheDocument();

    await user.type(dialog.getByLabelText(/Account label/), " Personal ");
    await user.type(dialog.getByLabelText("Admin API key"), "sk-2");
    const add = dialog.getByRole("button", { name: "Add provider" });
    expect(add).toBeDisabled();
    await user.click(dialog.getByRole("button", { name: "Validate" }));
    expect(await dialog.findByText("Key is valid")).toBeInTheDocument();
    await user.click(add);
    expect(mocked.addProvider).toHaveBeenCalledExactlyOnceWith("openai", "OpenAI", "sk-2", "Personal");
    expect(onProvidersChanged).toHaveBeenCalled();
    expect(screen.queryByRole("dialog")).not.toBeInTheDocument();
  });

  it("ignores a late answer about a key that has since been edited", async () => {
    let answer!: () => void;
    mocked.validateProviderKey.mockImplementationOnce(
      () => new Promise((r) => { answer = () => r({ status: "valid" }); }),
    );
    const { user } = setup();
    await user.click(button("Add provider"));
    const dialog = within(screen.getByRole("dialog"));
    await user.type(dialog.getByLabelText("Admin API key"), "sk-2");
    await user.click(dialog.getByRole("button", { name: "Validate" }));
    await user.type(dialog.getByLabelText("Admin API key"), "x");
    await act(async () => answer());
    expect(dialog.queryByText("Key is valid")).not.toBeInTheDocument();
    expect(dialog.getByRole("button", { name: "Add provider" })).toBeDisabled();
  });
});

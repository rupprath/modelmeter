import { useCallback, useEffect, useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import { Plus, RefreshCw, Server, X } from "lucide-react";
import { getSyncStatus, onProviderSyncComplete, triggerSyncAll, triggerSyncProvider } from "../lib/tauri";
import { type Provider, type ProviderKindMeta, type SyncStatus } from "../lib/types";
import { refreshClaudeSubscription } from "../lib/subscriptions";
import { declinedText } from "../components/subscriptions/format";
import { useSubscriptions } from "../components/subscriptions/hooks";
import { AddProviderDialog } from "./providers/AddProviderDialog";
import { EditPanel } from "./providers/EditPanel";
import {
  CLAUDE,
  errorText,
  fullName,
  isRunning,
  isWaitingToRetry,
  SYNC_POLL_MS,
  type Outcome,
} from "./providers/helpers";
import { OutcomeLine, Spinner } from "./providers/parts";
import { ProviderRow } from "./providers/ProviderRow";
import { useProviderOrder } from "./providers/useProviderOrder";
import "./providers/providers.css";

interface Props {
  providers: Provider[];
  onProvidersChanged: () => void;
  providerKinds: ProviderKindMeta[];
  syncStatus: SyncStatus | null;
  lastSyncedAt: number | null;
}

type Editing = { id: number; keyRequest: number };

export function Providers({ providers, onProvidersChanged, providerKinds, syncStatus }: Props) {
  const [showAdd, setShowAdd] = useState(false);
  const [editing, setEditing] = useState<Editing | null>(null);
  /** The panel to open instead, once the user agrees to lose the changes in the open one. */
  const [switchTo, setSwitchTo] = useState<Editing | null>(null);
  /** Whether the open panel has unsaved changes. */
  const unsaved = useRef(false);
  const [notice, setNotice] = useState<Outcome | null>(null);
  const [announcement, setAnnouncement] = useState("");
  const [live, setLive] = useState<SyncStatus | null>(syncStatus);
  const [requested, setRequested] = useState<ReadonlySet<number>>(new Set());
  const [syncErrors, setSyncErrors] = useState<Record<number, string>>({});
  const [startingAll, setStartingAll] = useState(false);
  const [, tick] = useState(0);

  /** Element to focus once it is on the page, by id. */
  const focusNext = useRef<string | null>(null);
  /** Providers whose sync the user asked for, so its result is announced. */
  const awaited = useRef(new Set<number>());
  const completions = useRef(0);

  const latest = useRef({ providers, onProvidersChanged });
  latest.current = { providers, onProvidersChanged };

  useLayoutEffect(() => {
    if (!focusNext.current) return;
    const el = document.getElementById(focusNext.current);
    focusNext.current = null;
    el?.focus();
  });

  useEffect(() => setLive(syncStatus), [syncStatus]);

  const refreshStatus = useCallback(async (): Promise<SyncStatus | null> => {
    try {
      const status = await getSyncStatus();
      setLive(status);
      return status;
    } catch {
      return null;
    }
  }, []);

  const refreshAll = useCallback(() => {
    latest.current.onProvidersChanged();
    void refreshStatus();
  }, [refreshStatus]);

  useEffect(() => {
    const unsub = onProviderSyncComplete((event) => {
      completions.current++;
      const id = event.provider_id;
      const provider = latest.current.providers.find((p) => p.id === id);
      if (awaited.current.delete(id) && provider) {
        setAnnouncement(`${fullName(provider)}: sync ${event.status === "succeeded" ? "finished" : "failed"}`);
      }
      refreshAll();
    });
    return () => {
      void unsub.then((fn) => fn());
    };
  }, [refreshAll]);

  // Follow running syncs, so a row stops spinning even if an event is missed.
  // There is no event at all when a sync begins to wait for its retry.
  const anyRunning = providers.some((p) => isRunning(live, p.id));
  const anyWaiting = providers.some((p) => isWaitingToRetry(live, p.id));
  const follow = anyRunning || anyWaiting;
  useEffect(() => {
    if (!follow) return;
    const id = setInterval(() => void refreshStatus(), SYNC_POLL_MS);
    return () => clearInterval(id);
  }, [follow, refreshStatus]);

  // Keep "2m ago" current.
  useEffect(() => {
    const id = setInterval(() => tick((t) => t + 1), 30_000);
    return () => clearInterval(id);
  }, []);

  const { data: subscriptions, reload: reloadSubscriptions } = useSubscriptions();

  const { rows, dragId, move, startDrag, rowRef } = useProviderOrder(providers, {
    onSaved: () => latest.current.onProvidersChanged(),
    onError: (message) =>
      setNotice({ tone: "err", text: `The new order was not saved, so the list was put back. ${message}` }),
  });

  const announcePosition = (p: Provider, index: number) =>
    setAnnouncement(`${fullName(p)} moved to position ${index + 1} of ${rows.length}`);

  const handleReorderKey = (p: Provider, e: KeyboardEvent) => {
    const from = rows.findIndex((r) => r.id === p.id);
    const targets: Record<string, number> = {
      ArrowUp: from - 1,
      ArrowDown: from + 1,
      Home: 0,
      End: rows.length - 1,
    };
    const to = targets[e.key];
    if (to === undefined) return;
    e.preventDefault();
    const index = move(p.id, Math.max(0, to));
    if (index === null) {
      setAnnouncement(`${fullName(p)} is already ${from === 0 ? "first" : "last"}`);
      return;
    }
    setNotice(null);
    // Moving the row in the DOM can drop focus from its handle.
    focusNext.current = `pv-handle-${p.id}`;
    announcePosition(p, index);
  };

  const syncOne = async (id: number) => {
    setSyncErrors(({ [id]: _, ...rest }) => rest);
    setRequested((s) => new Set(s).add(id));
    awaited.current.add(id);
    try {
      const provider = latest.current.providers.find((p) => p.id === id);
      if (provider?.provider_type === CLAUDE) {
        // Same as a sync, but tells when the 5-minute rule declines it.
        const result = await refreshClaudeSubscription(id);
        if (!result.checked) {
          awaited.current.delete(id);
          setNotice({ tone: "ok", text: `${fullName(provider)}: ${declinedText(result)}` });
        }
        refreshAll();
      } else {
        await triggerSyncProvider(id);
        await refreshStatus();
      }
    } catch (e) {
      awaited.current.delete(id);
      setSyncErrors((s) => ({ ...s, [id]: errorText(e) }));
    } finally {
      setRequested((s) => {
        const next = new Set(s);
        next.delete(id);
        return next;
      });
    }
  };

  const syncAll = async () => {
    setNotice(null);
    setSyncErrors({});
    setStartingAll(true);
    const before = completions.current;
    try {
      await triggerSyncAll();
      const status = await refreshStatus();
      // The backend silently ignores a second "sync all" within 30 seconds.
      const started =
        !status || completions.current !== before || providers.some((p) => isRunning(status, p.id));
      if (!started) {
        const waiting = providers.some((p) => isWaitingToRetry(status, p.id));
        setNotice({
          tone: "ok",
          text: `${waiting ? "A sync was started" : "Everything was synced"} moments ago. Try again in half a minute.`,
        });
      }
    } catch (e) {
      setNotice({ tone: "err", text: `Could not start a sync. ${errorText(e)}` });
    } finally {
      setStartingAll(false);
    }
  };

  const closeEdit = (id: number) => {
    focusNext.current = `pv-edit-${id}`;
    setEditing(null);
    setSwitchTo(null);
  };

  /** Opens a panel; asks first if that would lose changes in another one. */
  const openEdit = (next: Editing) => {
    if (editing && editing.id !== next.id && unsaved.current) {
      setSwitchTo(next);
      return;
    }
    setSwitchTo(null);
    setEditing(next);
  };

  const closeAdd = () => {
    focusNext.current = "pv-add";
    setShowAdd(false);
  };

  const count = rows.length;
  const allPaused = count > 0 && rows.every((p) => p.sync_paused);
  const syncingAll = startingAll || anyRunning;

  return (
    <div className="sv-feed pv" data-pv-scroll>
      <header className="pv-head">
        <div className="pv-grow">
          <h1>Providers</h1>
          <div className="pv-sub">
            {count === 0
              ? "None connected"
              : `${count} connected${count > 1 ? " · drag a handle to reorder within a dashboard section" : ""}`}
          </div>
        </div>
        {count > 0 && (
          <button
            type="button"
            className="mm-btn"
            disabled={allPaused}
            aria-disabled={syncingAll || allPaused}
            onClick={syncingAll ? undefined : () => void syncAll()}
          >
            {syncingAll ? <Spinner /> : <RefreshCw size={12} aria-hidden="true" />}
            {syncingAll ? "Syncing…" : "Sync all"}
          </button>
        )}
        <button type="button" id="pv-add" className="mm-btn primary" onClick={() => setShowAdd(true)}>
          <Plus size={13} aria-hidden="true" /> Add provider
        </button>
      </header>

      {live?.paused && count > 0 && (
        <div className="pv-notice" role="status">
          Syncing is paused for all providers. Turn it back on from the ModelMeter tray menu.
        </div>
      )}
      {notice && (
        <div className="pv-notice">
          <OutcomeLine outcome={notice} />
          <button type="button" className="mm-iconbtn" aria-label="Dismiss message" onClick={() => setNotice(null)}>
            <X size={13} aria-hidden="true" />
          </button>
        </div>
      )}

      {count === 0 ? (
        <section className="pv-empty">
          <Server size={30} strokeWidth={1.5} aria-hidden="true" />
          <h2>No providers yet</h2>
          <p>
            Connect an AI provider account to see its usage and cost here. You need an API key, or a
            Claude subscription you use with Claude Code.
          </p>
          <button type="button" className="mm-btn primary" onClick={() => setShowAdd(true)}>
            <Plus size={13} aria-hidden="true" /> Add your first provider
          </button>
        </section>
      ) : (
        <ul className={`pv-list${dragId !== null ? " reordering" : ""}`} aria-label="Connected providers">
          {rows.map((p) => {
            const kind = providerKinds.find((k) => k.slug === p.provider_type);
            const isEditing = editing?.id === p.id;
            const subscription = subscriptions?.find((s) => s.id === p.id);
            return (
              <ProviderRow
                key={p.id}
                provider={p}
                kind={kind}
                subscription={subscription}
                sync={live}
                syncing={requested.has(p.id) || isRunning(live, p.id)}
                syncError={syncErrors[p.id] ?? null}
                editing={isEditing}
                dragging={dragId === p.id}
                canReorder={count > 1}
                onSync={() => void syncOne(p.id)}
                onToggleEdit={() => (isEditing ? closeEdit(p.id) : openEdit({ id: p.id, keyRequest: 0 }))}
                onReplaceKey={() =>
                  openEdit({ id: p.id, keyRequest: isEditing ? editing.keyRequest + 1 : 1 })
                }
                onHandlePointerDown={(e) => {
                  setNotice(null);
                  startDrag(p.id, e, (index) => announcePosition(p, index));
                }}
                onHandleKeyDown={(e) => handleReorderKey(p, e)}
                rowRef={rowRef(p.id)}
              >
                {isEditing && (
                  <EditPanel
                    provider={p}
                    kind={kind}
                    subscription={subscription}
                    keyRequest={editing.keyRequest}
                    unsaved={unsaved}
                    leaving={switchTo !== null}
                    onStay={() => setSwitchTo(null)}
                    onLeave={() => {
                      setEditing(switchTo);
                      setSwitchTo(null);
                    }}
                    onClose={() => closeEdit(p.id)}
                    onChanged={() => {
                      refreshAll();
                      if (p.provider_type === CLAUDE) void reloadSubscriptions();
                    }}
                    onRemoved={(open) => {
                      if (open) {
                        focusNext.current = "pv-add";
                        setEditing(null);
                        setSwitchTo(null);
                      }
                      setAnnouncement(`${fullName(p)} removed`);
                      refreshAll();
                    }}
                    onLateOutcome={(o) => setNotice({ ...o, text: `${fullName(p)}: ${o.text}` })}
                  />
                )}
              </ProviderRow>
            );
          })}
        </ul>
      )}

      <div className="pv-footnote">
        Keys are stored in your operating system’s credential store, never in the database or the
        config file.
      </div>

      <div id="pv-reorder-help" className="pv-hidden">
        Press the up or down arrow key to move this provider. Home and End move it to the top or bottom.
      </div>
      <div className="pv-hidden" role="status" aria-live="polite">{announcement}</div>

      {showAdd && (
        <AddProviderDialog
          providers={providers}
          providerKinds={providerKinds}
          onClose={closeAdd}
          onAdded={refreshAll}
        />
      )}
    </div>
  );
}

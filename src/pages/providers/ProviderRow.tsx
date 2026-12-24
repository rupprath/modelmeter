import { useEffect, useRef, useState, type KeyboardEvent, type PointerEvent, type ReactNode } from "react";
import { Clock, Copy, ExternalLink, GripVertical, KeyRound, RefreshCw, TriangleAlert } from "lucide-react";
import { Link } from "react-router-dom";
import type { ClaudeSubscription } from "../../lib/subscriptions";
import { type Provider, type ProviderKindMeta, type SyncStatus } from "../../lib/types";
import { accountText, ADD_SUBSCRIPTION } from "../../components/subscriptions/format";
import { useSignInAgain } from "../../components/subscriptions/hooks";
import { SignInCommand } from "../../components/subscriptions/parts";
import {
  addedMonth,
  ago,
  CLAUDE,
  deriveStatus,
  fullName,
  isWaitingToRetry,
  keyLabel,
  shortDateTime,
  STATUS_LABEL,
  usesKey,
} from "./helpers";
import { OutcomeLine, Spinner } from "./parts";

interface Props {
  provider: Provider;
  kind: ProviderKindMeta | undefined;
  /** The row's Claude subscription, if it is one and once loaded. */
  subscription: ClaudeSubscription | undefined;
  sync: SyncStatus | null;
  syncing: boolean;
  /** Why the last sync request for this row was refused, if it was. */
  syncError: string | null;
  editing: boolean;
  dragging: boolean;
  canReorder: boolean;
  onSync: () => void;
  onToggleEdit: () => void;
  onReplaceKey: () => void;
  onHandlePointerDown: (e: PointerEvent<HTMLButtonElement>) => void;
  onHandleKeyDown: (e: KeyboardEvent<HTMLButtonElement>) => void;
  rowRef: (el: HTMLLIElement | null) => void;
  /** The edit panel, when open. */
  children?: ReactNode;
}

export function ProviderRow({
  provider,
  kind,
  subscription,
  sync,
  syncing,
  syncError,
  editing,
  dragging,
  canReorder,
  onSync,
  onToggleEdit,
  onReplaceKey,
  onHandlePointerDown,
  onHandleKeyDown,
  rowRef,
  children,
}: Props) {
  const status = deriveStatus(provider, sync);
  const hasKey = usesKey(provider, kind);
  const full = fullName(provider);
  const detail = hasKey
    ? `${keyLabel(kind)}${provider.key_hint ? ` ••••${provider.key_hint}` : ""} · added ${addedMonth(provider.created_at)}`
    : ["Claude subscription", subscription && accountText(subscription.sign_in)].filter(Boolean).join(" · ");

  return (
    <li ref={rowRef} className={`pv-item${dragging ? " dragging" : ""}`}>
      <div className="pv-row">
        <button
          type="button"
          id={`pv-handle-${provider.id}`}
          className="pv-handle"
          aria-label={`Reorder ${full}`}
          aria-describedby="pv-reorder-help"
          title="Drag, or press the arrow keys, to reorder"
          disabled={!canReorder}
          onPointerDown={onHandlePointerDown}
          onKeyDown={onHandleKeyDown}
        >
          <GripVertical size={14} aria-hidden="true" />
        </button>
        <span className="pv-mark" style={{ background: kind?.color ?? "#666" }} aria-hidden="true">
          {kind?.short ?? provider.provider_type[0]?.toUpperCase() ?? "?"}
        </span>
        <div className="pv-grow">
          <div className="pv-name" title={full}>
            {provider.display_name}
            {provider.account_label && <span className="pv-account"> · {provider.account_label}</span>}
          </div>
          <div className="pv-sub" title={subscription?.sign_in.email ?? undefined}>{detail}</div>
        </div>
        <span className={`pv-chip ${status}`}>{STATUS_LABEL[status]}</span>
        <span
          className="pv-when"
          title={
            provider.last_sync_succeeded_at
              ? `Last successful sync: ${shortDateTime(provider.last_sync_succeeded_at)}`
              : undefined
          }
        >
          {syncing ? "Syncing…" : provider.last_sync_succeeded_at ? ago(provider.last_sync_succeeded_at) : "Never"}
        </span>
        <button
          type="button"
          className="mm-iconbtn"
          aria-label={`Sync ${full}`}
          title="Sync now"
          disabled={provider.sync_paused}
          aria-disabled={syncing || provider.sync_paused}
          onClick={syncing ? undefined : onSync}
        >
          {syncing ? <Spinner size={13} /> : <RefreshCw size={13} aria-hidden="true" />}
        </button>
        <button
          type="button"
          id={`pv-edit-${provider.id}`}
          className="mm-btn pv-editbtn"
          aria-label={`${editing ? "Close" : "Edit"} ${full}`}
          aria-expanded={editing}
          aria-controls={editing ? `pv-${provider.id}-panel` : undefined}
          onClick={onToggleEdit}
        >
          {editing ? "Close" : "Edit"}
        </button>
      </div>

      {isWaitingToRetry(sync, provider.id) && !provider.sync_paused && !syncing && (
        <div className="pv-rowerror pv-waiting" role="status">
          <Clock size={12} aria-hidden="true" /> Temporary problem, retrying shortly. You can also sync now.
        </div>
      )}
      {syncError && status !== "failing" && (
        <div className="pv-rowerror">
          <OutcomeLine outcome={{ tone: "err", text: `Could not start a sync. ${syncError}` }} />
        </div>
      )}
      {children}
      {status === "failing" && (
        <FailurePanel
          provider={provider}
          hasKey={hasKey}
          subscription={subscription}
          syncing={syncing}
          syncError={syncError}
          onRetry={onSync}
          onReplaceKey={onReplaceKey}
        />
      )}
    </li>
  );
}

function FailurePanel({
  provider,
  hasKey,
  subscription,
  syncing,
  syncError,
  onRetry,
  onReplaceKey,
}: {
  provider: Provider;
  hasKey: boolean;
  subscription: ClaudeSubscription | undefined;
  syncing: boolean;
  syncError: string | null;
  onRetry: () => void;
  onReplaceKey: () => void;
}) {
  const signIn = useSignInAgain(subscription);
  const [copied, setCopied] = useState<"ok" | "failed" | null>(null);
  const timer = useRef<number>();
  useEffect(() => () => window.clearTimeout(timer.current), []);

  const n = provider.consecutive_failures;
  const since = provider.failing_since ? shortDateTime(provider.failing_since) : null;
  const heading =
    n > 1
      ? `Last ${n} syncs failed${since ? ` · first failure ${since}` : ""}`
      : `The last sync failed${since ? ` · ${since}` : ""}`;
  const technical = provider.last_error_detail ?? provider.last_error_message;

  const copy = async () => {
    window.clearTimeout(timer.current);
    try {
      await navigator.clipboard.writeText(technical ?? "");
      setCopied("ok");
      timer.current = window.setTimeout(() => setCopied(null), 2500);
    } catch {
      setCopied("failed");
    }
  };

  return (
    <div className="pv-panel pv-fail" role="group" aria-label={`Sync problem with ${fullName(provider)}`}>
      <TriangleAlert className="pv-failicon" size={15} aria-hidden="true" />
      <div className="pv-grow">
        <div className="pv-strong">{heading}</div>
        <div className="pv-failtext">
          {provider.last_error_message ?? "No reason was recorded."}{" "}
          {provider.last_sync_succeeded_at
            ? `Data shown is from the last good sync on ${shortDateTime(provider.last_sync_succeeded_at)}.`
            : "No sync has succeeded yet, so there is no data to show."}
        </div>
        {syncError && (
          <OutcomeLine outcome={{ tone: "err", text: `Could not start a sync. ${syncError}` }} />
        )}
        {signIn.error && <OutcomeLine outcome={{ tone: "err", text: signIn.error }} />}
        {signIn.opened && <SignInCommand opened={signIn.opened} />}
        <div className="pv-failactions">
          <button type="button" className="mm-btn" aria-disabled={syncing} onClick={syncing ? undefined : onRetry}>
            {syncing ? <Spinner /> : <RefreshCw size={12} aria-hidden="true" />}
            {syncing ? "Syncing…" : "Retry now"}
          </button>
          {hasKey && (
            <button type="button" className="mm-btn" onClick={onReplaceKey}>
              <KeyRound size={12} aria-hidden="true" /> Replace key
            </button>
          )}
          {subscription && provider.last_error_kind === "auth" && (
            <button type="button" className="mm-btn" aria-disabled={signIn.opening} onClick={() => void signIn.open()}>
              {signIn.opening ? <Spinner /> : <ExternalLink size={12} aria-hidden="true" />} Sign in again
            </button>
          )}
          {provider.provider_type === CLAUDE && provider.last_error_kind === "program" && (
            <Link className="mm-btn cs-linkbtn" to={ADD_SUBSCRIPTION} state={{ from: "/providers" }}>
              Set up Claude Code
            </Link>
          )}
          {technical && (
            <button type="button" className="mm-btn ghost" onClick={() => void copy()}>
              <Copy size={12} aria-hidden="true" /> Copy details
            </button>
          )}
          <span className="pv-copied" role="status">
            {copied === "ok" && "Copied"}
            {copied === "failed" && "Could not reach the clipboard."}
          </span>
        </div>
      </div>
    </div>
  );
}

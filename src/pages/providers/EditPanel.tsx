import { useEffect, useRef, useState, type MutableRefObject } from "react";
import { ExternalLink, KeyRound, ShieldCheck } from "lucide-react";
import { removeProvider, replaceProviderKey, testProviderKey, updateProvider } from "../../lib/tauri";
import type { ClaudeSubscription } from "../../lib/subscriptions";
import { useSignInAgain } from "../../components/subscriptions/hooks";
import { SignInCommand } from "../../components/subscriptions/parts";
import { type Provider, type ProviderKindMeta, type ProviderPatch } from "../../lib/types";
import {
  CLAUDE,
  errorText,
  fullName,
  keyLabel,
  keyWarning,
  MAX_NAME_CHARS,
  rejectedOutcome,
  usesKey,
  type Outcome,
} from "./helpers";
import { OutcomeLine, Spinner, SwitchRow } from "./parts";

type Busy = "save" | "replace" | "test" | "remove" | null;

interface Props {
  provider: Provider;
  kind: ProviderKindMeta | undefined;
  /** Its Claude subscription, if it is one and once loaded. */
  subscription: ClaudeSubscription | undefined;
  /** Goes up each time "Replace key" is asked for from outside the panel; 0 = never. */
  keyRequest: number;
  /** Kept up to date with whether closing the panel would lose anything typed. */
  unsaved: MutableRefObject<boolean>;
  /** The user wants to open another panel, which would lose the changes in this one. */
  leaving: boolean;
  onStay: () => void;
  onLeave: () => void;
  /** Called only while the panel is open: a late reply must not close another one. */
  onClose: () => void;
  /** Something was stored; the provider list and sync state should be re-read. */
  onChanged: () => void;
  /** `open`: the panel was still open. */
  onRemoved: (open: boolean) => void;
  /** Reports a result that arrived after the panel was closed. */
  onLateOutcome: (outcome: Outcome) => void;
}

export function EditPanel({
  provider,
  kind,
  subscription,
  keyRequest,
  unsaved,
  leaving,
  onStay,
  onLeave,
  onClose,
  onChanged,
  onRemoved,
  onLateOutcome,
}: Props) {
  // Only what the user touched. Untouched fields follow the provider, so a
  // background refresh can never turn into an unintended edit.
  const [draft, setDraft] = useState<{
    name?: string;
    label?: string;
    include?: boolean;
    paused?: boolean;
  }>({});
  const [busy, setBusy] = useState<Busy>(null);
  const [nameError, setNameError] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);
  const [removeError, setRemoveError] = useState<string | null>(null);
  const [confirming, setConfirming] = useState(false);

  const [replacing, setReplacing] = useState(keyRequest > 0);
  const [newKey, setNewKey] = useState("");
  const signIn = useSignInAgain(subscription);
  const [outcome, setOutcome] = useState<Outcome | null>(null);

  const nameRef = useRef<HTMLInputElement>(null);
  const keyRef = useRef<HTMLInputElement>(null);
  const replaceBtnRef = useRef<HTMLButtonElement>(null);
  const removeBtnRef = useRef<HTMLButtonElement>(null);
  const keepBtnRef = useRef<HTMLButtonElement>(null);
  const stayBtnRef = useRef<HTMLButtonElement>(null);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  useEffect(() => {
    if (keyRequest === 0) nameRef.current?.focus();
    else setReplacing(true);
  }, [keyRequest]);

  // Runs after the key field exists, and again on a repeated request.
  useEffect(() => {
    if (replacing) keyRef.current?.focus();
  }, [replacing, keyRequest]);

  useEffect(() => {
    if (confirming) keepBtnRef.current?.focus();
  }, [confirming]);

  useEffect(() => {
    if (leaving) stayBtnRef.current?.focus();
  }, [leaving]);

  const uid = `pv-${provider.id}`;
  const hasKey = usesKey(provider, kind);
  const isClaude = provider.provider_type === CLAUDE;
  const label = keyLabel(kind);
  const name = draft.name ?? provider.display_name;
  const account = draft.label ?? provider.account_label ?? "";
  const include = draft.include ?? provider.include_in_totals;
  const paused = draft.paused ?? provider.sync_paused;
  const warning = keyWarning(provider.provider_type, newKey);
  const keyDescription = [kind?.key_help ? `${uid}-keyhelp` : null, warning ? `${uid}-keywarn` : null]
    .filter(Boolean)
    .join(" ");

  const patch: ProviderPatch = {};
  if (name.trim() !== provider.display_name) patch.display_name = name.trim();
  if (account.trim() !== (provider.account_label ?? "")) patch.account_label = account.trim() || null;
  if (include !== provider.include_in_totals) patch.include_in_totals = include;
  if (paused !== provider.sync_paused) patch.sync_paused = paused;

  // Changes being saved are not lost by closing.
  const hasUnsaved = newKey.trim() !== "" || (busy !== "save" && Object.keys(patch).length > 0);
  useEffect(() => {
    unsaved.current = hasUnsaved;
    return () => {
      unsaved.current = false;
    };
  }, [unsaved, hasUnsaved]);

  const stopReplacing = () => {
    setReplacing(false);
    setNewKey("");
    // The button is rendered in place of the field on the next commit.
    requestAnimationFrame(() => replaceBtnRef.current?.focus());
  };

  // The field is disabled while a key is checked, which drops its focus.
  const focusKeyField = () => requestAnimationFrame(() => keyRef.current?.focus());

  const report = (o: Outcome) => {
    if (mounted.current) setOutcome(o);
    else onLateOutcome(o);
  };

  const handleReplace = async () => {
    const key = newKey.trim();
    if (!key || busy) return;
    setNewKey("");
    setOutcome(null);
    setBusy("replace");
    try {
      const result = await replaceProviderKey(provider.id, key);
      if (result.status === "valid") {
        report({ tone: "ok", text: "Key replaced. All history was kept and a sync has started." });
        onChanged();
        if (mounted.current) stopReplacing();
      } else {
        report(rejectedOutcome(result, kind, "The key was not changed. "));
        focusKeyField();
      }
    } catch (e) {
      report({ tone: "err", text: `The key was not changed. ${errorText(e)}` });
      focusKeyField();
    } finally {
      setBusy(null);
    }
  };

  const handleTest = async () => {
    if (busy) return;
    setOutcome(null);
    setBusy("test");
    try {
      const result = await testProviderKey(provider.id);
      report(
        result.status === "valid"
          ? { tone: "ok", text: isClaude ? "The sign-in works." : "The stored key works." }
          : rejectedOutcome(result, kind),
      );
      onChanged(); // a test can fill in a missing key hint
    } catch (e) {
      report({ tone: "err", text: `Could not ${isClaude ? "check the sign-in" : "test the key"}. ${errorText(e)}` });
    } finally {
      setBusy(null);
    }
  };

  const handleSave = async () => {
    setNameError(null);
    setSaveError(null);
    if (newKey.trim()) {
      setOutcome({
        tone: "err",
        text: "The new key has not been stored yet. Choose “Check and replace”, or keep the current key.",
      });
      keyRef.current?.focus();
      return;
    }
    if (!name.trim()) {
      setNameError("Enter a display name.");
      nameRef.current?.focus();
      return;
    }
    if (Object.keys(patch).length === 0) {
      onClose();
      return;
    }
    setBusy("save");
    try {
      await updateProvider(provider.id, patch);
      onChanged();
      if (mounted.current) onClose();
    } catch (e) {
      if (!mounted.current) onLateOutcome({ tone: "err", text: `Not saved. ${errorText(e)}` });
      setSaveError(errorText(e));
      setBusy(null);
    }
  };

  const handleRemove = async () => {
    if (busy) return;
    setRemoveError(null);
    setBusy("remove");
    try {
      await removeProvider(provider.id);
      onRemoved(mounted.current);
    } catch (e) {
      if (!mounted.current) onLateOutcome({ tone: "err", text: `Not removed. ${errorText(e)}` });
      setRemoveError(errorText(e));
      setBusy(null);
    }
  };

  return (
    <form
      className="pv-panel pv-edit"
      id={`${uid}-panel`}
      aria-label={`Edit ${fullName(provider)}`}
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        if (!busy) void handleSave();
      }}
    >
      <div className="pv-fields">
        <div className="pv-field">
          <label htmlFor={`${uid}-name`}>Display name</label>
          <input
            ref={nameRef}
            id={`${uid}-name`}
            className="mm-input"
            value={name}
            maxLength={MAX_NAME_CHARS}
            aria-invalid={nameError ? true : undefined}
            aria-describedby={nameError ? `${uid}-name-err` : undefined}
            onChange={(e) => {
              setDraft((d) => ({ ...d, name: e.target.value }));
              setNameError(null);
            }}
          />
          {nameError && (
            <div className="pv-err" id={`${uid}-name-err`} role="alert">{nameError}</div>
          )}
        </div>
        <div className="pv-field">
          <label htmlFor={`${uid}-label`}>Account label (optional)</label>
          <input
            id={`${uid}-label`}
            className="mm-input"
            value={account}
            maxLength={MAX_NAME_CHARS}
            placeholder="e.g. Work"
            onChange={(e) => setDraft((d) => ({ ...d, label: e.target.value }))}
          />
        </div>
      </div>

      {hasKey && (
        <div className="pv-field pv-keyfield">
          <label htmlFor={replacing ? `${uid}-newkey` : `${uid}-key`}>
            {replacing ? `New ${label}` : label}
          </label>
          {replacing ? (
            <div className="pv-keyrow">
              <input
                ref={keyRef}
                id={`${uid}-newkey`}
                className="mm-input"
                type="password"
                autoComplete="off"
                spellCheck={false}
                placeholder="Paste the new key"
                value={newKey}
                disabled={busy === "replace"}
                aria-describedby={keyDescription || undefined}
                onChange={(e) => {
                  setNewKey(e.target.value);
                  setOutcome(null);
                }}
                onKeyDown={(e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    void handleReplace();
                  } else if (e.key === "Escape") {
                    stopReplacing();
                  }
                }}
              />
              <button
                type="button"
                className="mm-btn primary"
                disabled={!newKey.trim() || busy !== null}
                onClick={() => void handleReplace()}
              >
                {busy === "replace" ? <><Spinner /> Checking…</> : "Check and replace"}
              </button>
              <button
                type="button"
                className="mm-btn"
                disabled={busy === "replace"}
                onClick={() => {
                  setOutcome(null);
                  stopReplacing();
                }}
              >
                Keep current
              </button>
            </div>
          ) : (
            <div className="pv-keyrow">
              <input
                id={`${uid}-key`}
                className="mm-input mm-mono"
                readOnly
                value={`••••••••••••••••${provider.key_hint ?? ""}`}
                aria-label={
                  provider.key_hint
                    ? `Stored ${label}, hidden, ending in ${provider.key_hint}`
                    : `Stored ${label}, hidden`
                }
              />
              <button
                ref={replaceBtnRef}
                type="button"
                className="mm-btn"
                disabled={busy !== null}
                onClick={() => {
                  setOutcome(null);
                  setReplacing(true);
                }}
              >
                <KeyRound size={12} aria-hidden="true" /> Replace key
              </button>
              <button
                type="button"
                className="mm-btn"
                aria-disabled={busy !== null}
                onClick={() => void handleTest()}
              >
                {busy === "test" ? <><Spinner /> Testing…</> : "Test"}
              </button>
            </div>
          )}
          {replacing && kind?.key_help && (
            <div className="pv-sub" id={`${uid}-keyhelp`}>{kind.key_help}</div>
          )}
          {warning && <OutcomeLine id={`${uid}-keywarn`} outcome={{ tone: "warn", text: warning }} />}
          {outcome && <OutcomeLine outcome={outcome} />}
          <div className="pv-reassure">
            <ShieldCheck size={13} aria-hidden="true" />
            Replacing the key keeps every stored day of history.
          </div>
        </div>
      )}

      {isClaude && (
        <div className="pv-field pv-keyfield">
          <label htmlFor={`${uid}-folder`}>Claude Code folder</label>
          <div className="pv-keyrow">
            <input
              id={`${uid}-folder`}
              className="mm-input mm-mono"
              readOnly
              value={subscription?.folder ?? ""}
              title={subscription?.folder}
            />
            <button
              type="button"
              className="mm-btn"
              disabled={!subscription}
              aria-disabled={signIn.opening}
              onClick={() => void signIn.open()}
            >
              {signIn.opening ? <Spinner /> : <ExternalLink size={12} aria-hidden="true" />} Sign in again
            </button>
            <button
              type="button"
              className="mm-btn"
              aria-disabled={busy !== null}
              onClick={() => void handleTest()}
            >
              {busy === "test" ? <><Spinner /> Checking…</> : "Check sign-in"}
            </button>
          </div>
          {signIn.error && <OutcomeLine outcome={{ tone: "err", text: signIn.error }} />}
          {signIn.opened && <SignInCommand opened={signIn.opened} />}
          {outcome && <OutcomeLine outcome={outcome} />}
        </div>
      )}

      {/* A Claude subscription has no cost, so it is in no total anyway. */}
      {!isClaude && (
        <SwitchRow
          id={`${uid}-include`}
          title="Count in totals and budgets"
          detail="Turn off to keep the card but leave it out of “All API providers”"
          checked={include}
          onChange={(v) => setDraft((d) => ({ ...d, include: v }))}
        />
      )}
      <SwitchRow
        id={`${uid}-paused`}
        title="Pause syncing for this provider"
        detail="Other providers keep syncing"
        checked={paused}
        onChange={(v) => setDraft((d) => ({ ...d, paused: v }))}
      />

      {saveError && <OutcomeLine outcome={{ tone: "err", text: `Not saved. ${saveError}` }} />}

      {leaving ? (
        <div className="pv-confirm" role="group" aria-labelledby={`${uid}-leave`}>
          <div id={`${uid}-leave`}>
            <span className="pv-strong">Discard unsaved changes to {fullName(provider)}?</span> Opening another
            provider closes this panel{newKey.trim() ? ", and the key you entered has not been stored" : ""}.
          </div>
          <div className="pv-actions">
            <button
              ref={stayBtnRef}
              type="button"
              className="mm-btn"
              onClick={() => {
                onStay();
                (newKey.trim() ? keyRef : nameRef).current?.focus();
              }}
            >
              Keep editing
            </button>
            <button type="button" className="mm-btn pv-danger" onClick={onLeave}>Discard changes</button>
          </div>
        </div>
      ) : confirming ? (
        <div className="pv-confirm" role="group" aria-labelledby={`${uid}-confirm`}>
          <div id={`${uid}-confirm`}>
            <span className="pv-strong">Remove {fullName(provider)}?</span>{" "}
            {isClaude
              ? "Its stored readings are deleted. Its Claude Code folder and the sign-in in it are not touched."
              : `This deletes all of its stored history${hasKey ? " and its saved key" : ""}. It cannot be undone.`}
          </div>
          {removeError && <OutcomeLine outcome={{ tone: "err", text: `Not removed. ${removeError}` }} />}
          <div className="pv-actions">
            <button
              ref={keepBtnRef}
              type="button"
              className="mm-btn"
              disabled={busy === "remove"}
              onClick={() => {
                setConfirming(false);
                setRemoveError(null);
                requestAnimationFrame(() => removeBtnRef.current?.focus());
              }}
            >
              {isClaude ? "Keep subscription" : "Keep provider"}
            </button>
            <button
              type="button"
              className="mm-btn pv-danger"
              aria-disabled={busy !== null}
              onClick={() => void handleRemove()}
            >
              {busy === "remove" ? "Removing…" : isClaude ? "Remove subscription" : "Remove and delete history"}
            </button>
          </div>
        </div>
      ) : (
        <div className="pv-panelfoot">
          <button
            ref={removeBtnRef}
            type="button"
            className="mm-btn ghost pv-removelink"
            disabled={busy !== null}
            onClick={() => setConfirming(true)}
          >
            {isClaude ? "Remove this subscription…" : "Remove provider and its history…"}
          </button>
          <span className="pv-actions">
            <button type="button" className="mm-btn" disabled={busy === "save"} onClick={onClose}>
              Cancel
            </button>
            <button type="submit" className="mm-btn primary" aria-disabled={busy !== null}>
              {busy === "save" ? "Saving…" : "Save"}
            </button>
          </span>
        </div>
      )}
    </form>
  );
}

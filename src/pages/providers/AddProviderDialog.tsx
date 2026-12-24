import { useEffect, useRef, useState, type KeyboardEvent } from "react";
import { useNavigate } from "react-router-dom";
import { KeyRound, ShieldCheck } from "lucide-react";
import { addProvider, validateProviderKey } from "../../lib/tauri";
import { type Provider, type ProviderKindMeta } from "../../lib/types";
import { ADD_SUBSCRIPTION } from "../../components/subscriptions/format";
import {
  CLAUDE,
  errorText,
  keyLabel,
  keyWarning,
  MAX_NAME_CHARS,
  rejectedOutcome,
  type Outcome,
} from "./helpers";
import { OutcomeLine, Spinner } from "./parts";

/** Providers with something to know before a key is created or pasted. */
const SETUP_NOTICE_SLUGS = ["anthropic", "openai", "elevenlabs"];

function ProviderSetupNotice({ slug, id }: { slug: string; id: string }) {
  if (slug === "anthropic") {
    return (
      <div className="pv-setup" id={id}>
        <KeyRound size={14} aria-hidden="true" />
        <div>
          <div className="pv-strong">Organization accounts only: needs an Admin API key</div>
          <p>
            Anthropic gives usage and cost data only to an Admin API key, which starts with
            sk-ant-admin. A regular API key (sk-ant-api…) is refused, even one that works for calling
            Claude.
          </p>
          <p>
            Only an admin of a Claude Console organization can create an Admin key, under Settings →
            Admin keys. An individual account has to set up an organization first, under Settings →
            Organization. No Enterprise plan is needed.
          </p>
        </div>
      </div>
    );
  }
  if (slug === "openai") {
    return (
      <div className="pv-setup" id={id}>
        <KeyRound size={14} aria-hidden="true" />
        <div>
          <div className="pv-strong">Needs an admin key</div>
          <p>
            Project keys (sk-proj-…) and standard user keys cannot read usage and cost data. Create
            an admin key at platform.openai.com/settings/organization/admin-keys.
          </p>
        </div>
      </div>
    );
  }
  if (slug !== "elevenlabs") return null;
  // ElevenLabs scopes each key when it is created: explain the minimum scope so
  // the user creates a truly read-only key on the first try.
  return (
    <div className="pv-setup" id={id}>
      <ShieldCheck size={14} aria-hidden="true" />
      <div>
        <div className="pv-strong">Use a read-only key</div>
        <p>
          ElevenLabs lets you scope each API key when you create it. ModelMeter only ever reads your
          subscription quota — it never generates audio or writes anything. Please scope the key
          narrowly so a leak cannot spend your credits or modify your account.
        </p>
        <p>When creating the key on <strong>elevenlabs.io → Profile → API keys</strong>:</p>
        <ol>
          <li>Set <strong>User → Read</strong> to Access</li>
          <li>
            Set <strong>every other permission group to No Access</strong> — including
            Text-to-Speech, Voices, Models, Workspace, etc.
          </li>
          <li>Save and paste the resulting <code>sk_…</code> key below</li>
        </ol>
        <p>
          If validation fails with “insufficient permission”, recreate the key and check that
          User → Read is enabled. Without that scope the key cannot read your subscription.
        </p>
      </div>
    </div>
  );
}

type Check = { kind: "idle" } | { kind: "checking" } | { kind: "valid" } | { kind: "bad"; outcome: Outcome };

interface Props {
  providers: Provider[];
  providerKinds: ProviderKindMeta[];
  onClose: () => void;
  onAdded: () => void;
}

export function AddProviderDialog({ providers, providerKinds, onClose, onAdded }: Props) {
  const existing = (slug: string) => providers.filter((p) => p.provider_type === slug).length;
  const unavailable = (k: ProviderKindMeta) => !k.allows_multiple && existing(k.slug) > 0;

  const [chosen, setChosen] = useState<string | null>(null);
  const [displayName, setDisplayName] = useState("");
  const [accountLabel, setAccountLabel] = useState("");
  const [key, setKey] = useState("");
  const [check, setCheck] = useState<Check>({ kind: "idle" });
  const [adding, setAdding] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const dialogRef = useRef<HTMLDivElement>(null);
  const typeRef = useRef<HTMLSelectElement>(null);
  // Goes up whenever the type or key changes, so a slow answer about an
  // earlier key can never mark the current one as valid.
  const attempt = useRef(0);

  const kind =
    providerKinds.find((k) => k.slug === chosen) ??
    // Someone with a Claude subscription more likely comes to add something else.
    providerKinds.find((k) => !unavailable(k) && !(k.slug === CLAUDE && existing(CLAUDE) > 0)) ??
    providerKinds.find((k) => !unavailable(k));
  const slug = kind?.slug ?? "";
  const isClaude = slug === CLAUDE;
  const alreadyHave = existing(slug);
  const hasNotice = SETUP_NOTICE_SLUGS.includes(slug);
  // Once the provider has accepted the key, there is no doubt left to voice.
  const warning = check.kind === "valid" ? null : keyWarning(slug, key);
  const keyDescription = [
    hasNotice ? "pv-add-setup" : kind?.key_help ? "pv-add-keyhelp" : null,
    warning ? "pv-add-keywarn" : null,
  ]
    .filter(Boolean)
    .join(" ");
  const navigate = useNavigate();

  useEffect(() => {
    typeRef.current?.focus();
  }, []);

  const runCheck = async (value: string) => {
    const mine = ++attempt.current;
    setCheck({ kind: "checking" });
    setError(null);
    let next: Check;
    try {
      const result = await validateProviderKey(slug, value);
      next =
        result.status === "valid"
          ? { kind: "valid" }
          : { kind: "bad", outcome: rejectedOutcome(result, kind) };
    } catch (e) {
      next = { kind: "bad", outcome: { tone: "err", text: errorText(e) } };
    }
    if (mine === attempt.current) setCheck(next);
  };

  const resetCheck = () => {
    attempt.current++;
    setCheck({ kind: "idle" });
  };

  const canValidate = !!slug && key.trim().length > 0 && check.kind !== "checking" && !adding;
  const canAdd = !!kind && !unavailable(kind) && check.kind === "valid" && !adding;

  const handleAdd = async () => {
    if (!canAdd || !kind) return;
    setAdding(true);
    setError(null);
    try {
      await addProvider(slug, displayName.trim() || kind.display_name, key.trim(), accountLabel.trim() || null);
      setKey("");
      onAdded();
      onClose();
    } catch (e) {
      setError(errorText(e));
      setAdding(false);
    }
  };

  const handleKeyDown = (e: KeyboardEvent) => {
    if (e.key === "Escape" && !adding) {
      e.stopPropagation();
      onClose();
    } else if (e.key === "Tab") {
      const items = dialogRef.current?.querySelectorAll<HTMLElement>(
        "button:not(:disabled), input:not(:disabled), select:not(:disabled)",
      );
      if (!items?.length) return;
      const first = items[0];
      const last = items[items.length - 1];
      const active = document.activeElement;
      if (e.shiftKey && (active === first || active === dialogRef.current)) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && active === last) {
        e.preventDefault();
        first.focus();
      }
    }
  };

  return (
    <div
      className="pv-backdrop"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !adding) onClose();
      }}
    >
      <div
        ref={dialogRef}
        className="pv-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="pv-add-title"
        tabIndex={-1}
        onKeyDown={handleKeyDown}
      >
        <h2 id="pv-add-title">Add provider</h2>

        <div className="pv-dialogbody">
          <div className="pv-field">
            <label htmlFor="pv-add-type">Provider</label>
            <select
              ref={typeRef}
              id="pv-add-type"
              className="mm-input"
              value={slug}
              disabled={adding}
              onChange={(e) => {
                setChosen(e.target.value);
                setKey("");
                setError(null);
                resetCheck();
              }}
            >
              {providerKinds.map((k) => (
                <option key={k.slug} value={k.slug} disabled={unavailable(k)}>
                  {k.display_name}
                  {unavailable(k)
                    ? " (already added)"
                    : k.slug === CLAUDE
                      ? " subscription"
                      : k.slug === "anthropic"
                        ? " (organization accounts only)"
                        : ""}
                </option>
              ))}
            </select>
          </div>

          {isClaude ? (
            <div className="pv-hint">
              A Claude subscription uses a Claude Code sign-in instead of a key. You can add several,
              each with its own sign-in. Continue to choose or create one.
            </div>
          ) : (
            <>
              <div className="pv-fields">
                <div className="pv-field">
                  <label htmlFor="pv-add-name">Display name</label>
                  <input
                    id="pv-add-name"
                    className="mm-input"
                    placeholder={kind?.display_name}
                    value={displayName}
                    maxLength={MAX_NAME_CHARS}
                    disabled={adding}
                    onChange={(e) => setDisplayName(e.target.value)}
                  />
                </div>
                <div className="pv-field">
                  <label htmlFor="pv-add-label">Account label (optional)</label>
                  <input
                    id="pv-add-label"
                    className="mm-input"
                    placeholder="e.g. Work"
                    value={accountLabel}
                    maxLength={MAX_NAME_CHARS}
                    disabled={adding}
                    aria-describedby={alreadyHave > 0 ? "pv-add-second" : undefined}
                    onChange={(e) => setAccountLabel(e.target.value)}
                  />
                </div>
              </div>
              {kind && alreadyHave > 0 && !accountLabel.trim() && (
                <div className="pv-hint" id="pv-add-second">
                  You already have {alreadyHave === 1 ? "one" : alreadyHave} {kind.display_name}{" "}
                  {alreadyHave === 1 ? "account" : "accounts"}. Add a label such as “Work” or “Personal”
                  to tell them apart.
                </div>
              )}

              <ProviderSetupNotice slug={slug} id="pv-add-setup" />

                <div className="pv-field">
                  <label htmlFor="pv-add-key">{keyLabel(kind)}</label>
                  <div className="pv-keyrow">
                    <input
                      id="pv-add-key"
                      className="mm-input"
                      type={kind?.key_is_secret === false ? "text" : "password"}
                      autoComplete="off"
                      spellCheck={false}
                      placeholder="Paste the key"
                      value={key}
                      disabled={adding}
                      aria-describedby={keyDescription || undefined}
                      onChange={(e) => {
                        setKey(e.target.value);
                        resetCheck();
                      }}
                      onKeyDown={(e) => {
                        if (e.key !== "Enter") return;
                        e.preventDefault();
                        if (canAdd) void handleAdd();
                        else if (canValidate) void runCheck(key.trim());
                      }}
                    />
                    <button
                      type="button"
                      className="mm-btn"
                      disabled={!canValidate}
                      onClick={() => void runCheck(key.trim())}
                    >
                      {check.kind === "checking" ? <><Spinner /> Checking…</> : "Validate"}
                    </button>
                  </div>
                  {!hasNotice && kind?.key_help && (
                    <div className="pv-sub" id="pv-add-keyhelp">{kind.key_help}</div>
                  )}
                  {warning && <OutcomeLine id="pv-add-keywarn" outcome={{ tone: "warn", text: warning }} />}
                  {check.kind === "valid" && <OutcomeLine outcome={{ tone: "ok", text: "Key is valid" }} />}
                  {check.kind === "bad" && <OutcomeLine outcome={check.outcome} />}
                  {check.kind === "idle" && (
                    <div className="pv-sub">Validate the key to add this provider.</div>
                  )}
                </div>
            </>
          )}
        </div>

        {error && <OutcomeLine outcome={{ tone: "err", text: `Not added. ${error}` }} />}

        <div className="pv-actions pv-dialogfoot">
          <button type="button" className="mm-btn" onClick={onClose} disabled={adding}>Cancel</button>
          {isClaude ? (
            <button
              type="button"
              className="mm-btn primary"
              onClick={() => navigate(ADD_SUBSCRIPTION, { state: { from: "/providers" } })}
            >
              Continue
            </button>
          ) : (
            <button type="button" className="mm-btn primary" onClick={() => void handleAdd()} disabled={!canAdd}>
              {adding ? "Adding…" : "Add provider"}
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

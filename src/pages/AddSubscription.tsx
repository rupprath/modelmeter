import { useEffect, useRef, useState, type ReactNode } from "react";
import { Link, useLocation } from "react-router-dom";
import { Check, ExternalLink, ShieldCheck } from "lucide-react";
import {
  addClaudeSubscription,
  proposeClaudeFolder,
  refreshClaudeSubscription,
  type ClaudeFolderSignIn,
  type ClaudeProgram,
  type ClaudeSubscription,
} from "../lib/subscriptions";
import { accountText, firstReadingText, maskEmail, namesOf } from "../components/subscriptions/format";
import { useClaudeProgram, useFolderSignIn, useSubscriptions } from "../components/subscriptions/hooks";
import { Line, SignInCommand, Spinner } from "../components/subscriptions/parts";
import { ProgramNotice } from "../components/subscriptions/ProgramNotice";
import "../components/alerts/alerts.css";
import { errorText, MAX_NAME_CHARS } from "./providers/helpers";

/** Name given to the default sign-in; it can be renamed later. */
const DEFAULT_NAME = "Claude";

/** Route element for `/subscriptions/add`. */
export function AddSubscription() {
  const from = (useLocation().state as { from?: string } | null)?.from ?? "/";
  const subs = useSubscriptions();
  const program = useClaudeProgram();
  const [announcement, setAnnouncement] = useState("");
  const [round, setRound] = useState(0);

  const usable = program.data !== null && program.data.problem === null;
  // If the list cannot be read, go on without it: the backend refuses duplicates.
  const known = subs.data ?? (subs.error ? [] : null);

  return (
    <div className="sv-feed cs cs-page">
      <header>
        <h1>Add a Claude subscription</h1>
        <div className="cs-sub">
          Each subscription uses its own Claude Code sign-in. ModelMeter never sees your password or
          sign-in token.
        </div>
      </header>

      {program.data ? (
        <ProgramNotice
          program={program.data}
          onProgram={program.apply}
          onLookAgain={program.reload}
          announce={setAnnouncement}
          withLocation
        />
      ) : (
        program.error && (
          <section className="cs-panel">
            <Line tone="err">Claude Code could not be checked. {program.error}</Line>
          </section>
        )
      )}

      <DefaultSignIn subs={known} usable={usable} onAdded={() => void subs.reload()} />
      <AnotherAccount
        key={round}
        subs={known ?? []}
        usable={usable}
        cancelTo={from}
        onAdded={() => void subs.reload()}
        onAgain={() => setRound((n) => n + 1)}
        startFocused={round > 0}
      />

      <section className="cs-panel cs-how">
        <ShieldCheck size={15} aria-hidden="true" />
        <div>
          <h2 className="cs-strong">How readings are taken</h2>
          ModelMeter asks your installed Claude Code for its usage report, at most once every 5 minutes
          per subscription. It does not read or store sign-in tokens. Sign-ins last about 30 days; the
          dashboard warns you before one expires.
        </div>
      </section>
      <VersionLine program={program.data} />

      <div className="cs-hidden" role="status" aria-live="polite">{announcement}</div>
    </div>
  );
}

function VersionLine({ program }: { program: ClaudeProgram | null }) {
  if (!program) return <div className="cs-version" role="status">Checking Claude Code…</div>;
  return (
    <div className="cs-version" title={program.path ?? undefined}>
      Needs Claude Code {program.minimum_version} or later ·{" "}
      {program.version ? `installed: ${program.version}` : program.found ? "version not known" : "not found"}
      {program.version && !program.meets_minimum && " (too old)"}
      {program.meets_minimum && !program.problem && <Check size={12} aria-label="works" />}
    </div>
  );
}

// ── Adding and the first reading ──────────────────────────────────────────

type Added = { name: string; subscription: ClaudeSubscription | null; error: string | null };

function useAdd(onAdded: () => void) {
  const [adding, setAdding] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** Set once added; its `subscription` once the first check is over. */
  const [added, setAdded] = useState<Added | null>(null);

  const add = async (name: string, folder: string | null) => {
    if (adding || added) return;
    setAdding(true);
    setError(null);
    let id: number;
    try {
      id = (await addClaudeSubscription(name, folder)).id;
    } catch (e) {
      setError(errorText(e));
      setAdding(false);
      return;
    }
    setAdded({ name, subscription: null, error: null });
    onAdded();
    try {
      // Joins the first check, which adding has started.
      const { subscription } = await refreshClaudeSubscription(id);
      setAdded({ name, subscription, error: null });
    } catch (e) {
      setAdded({ name, subscription: null, error: errorText(e) });
    } finally {
      setAdding(false);
    }
  };
  return { adding, error, added, add };
}

function FirstReading({ added, checking }: { added: Added; checking: boolean }) {
  if (checking) return <Line tone="busy">Added. Taking the first reading…</Line>;
  const { subscription: s } = added;
  if (s?.reading) return <Line tone="ok">{firstReadingText(s.reading)}</Line>;
  const failure = added.error ?? s?.last_check?.error_message;
  return failure ? (
    <Line tone="err">“{added.name}” was added, but there is no reading yet. {failure}</Line>
  ) : (
    <Line tone="ok">Added. The first reading will appear on the dashboard.</Line>
  );
}

// ── The default sign-in ───────────────────────────────────────────────────

function DefaultSignIn({
  subs,
  usable,
  onAdded,
}: {
  /** Null while loading. */
  subs: ClaudeSubscription[] | null;
  usable: boolean;
  onAdded: () => void;
}) {
  const flow = useFolderSignIn();
  const { adding, error, added, add } = useAdd(onAdded);
  const existing = subs?.find((s) => s.is_default);
  const ask = usable && subs !== null && !existing && !added;

  const { look } = flow;
  useEffect(() => {
    if (ask) void look(null);
  }, [ask, look]);

  const { info } = flow;
  const signIn = existing?.sign_in ?? info?.sign_in;
  const folder = existing?.folder ?? info?.folder;
  const isAdded = !!existing || !!added || info?.subscription_id != null;
  const ready = !isAdded && signIn?.state === "signed_in";
  const details = signIn && accountText(signIn);

  return (
    <section className="cs-panel" aria-labelledby="cs-default-title">
      <h2 id="cs-default-title">On this computer</h2>
      <div className="cs-default">
        <span className="mm-prov-mark claude_code cs-mark" aria-hidden="true">C</span>
        <div className="cs-grow">
          <div className="cs-strong">Default Claude Code sign-in</div>
          <div className="cs-sub">
            {folder && <span className="cs-path">{folder}</span>}
            {folder && details && " · "}
            {details && <span title={signIn?.email ?? undefined}>{details}</span>}
            {!folder && flow.busy !== "looking" && !usable && "Needs a working Claude Code"}
            {flow.busy === "looking" && <span role="status">Looking who is signed in…</span>}
          </div>
        </div>
        {isAdded ? (
          <span className="cs-added"><Check size={10} aria-hidden="true" /> Added</span>
        ) : ready ? (
          <button
            type="button"
            className="mm-btn primary"
            aria-label="Add the default sign-in"
            aria-disabled={adding || !usable}
            onClick={() => {
              if (!usable) return;
              flow.stop();
              void add(DEFAULT_NAME, null);
            }}
          >
            {adding && <Spinner />} {adding ? "Adding…" : "Add"}
          </button>
        ) : (
          info &&
          usable && (
            <button
              type="button"
              className="mm-btn"
              aria-label="Open sign-in for the default sign-in"
              aria-disabled={flow.busy !== null}
              onClick={() => flow.busy === null && void flow.open(null)}
            >
              {flow.busy === "opening" ? <Spinner /> : <ExternalLink size={12} aria-hidden="true" />} Open sign-in
            </button>
          )
        )}
      </div>
      {!isAdded && info && <SameAccount info={info} subs={subs ?? []} />}
      {!isAdded && info?.sign_in.state === "signed_out" && !flow.opened && (
        <div className="cs-hint">Nobody is signed in here yet.</div>
      )}
      {!isAdded && <SignInProgress flow={flow} />}
      {!isAdded && !info && flow.error && (
        <button type="button" className="mm-btn" onClick={() => void look(null)}>Check again</button>
      )}
      {error && <Line tone="err">Not added. {error}</Line>}
      {added && (
        <>
          <FirstReading added={added} checking={adding} />
          <div className="cs-hint">
            It is called “{DEFAULT_NAME}”; you can rename it on the{" "}
            <Link className="al-link" to="/providers">Providers page</Link>.{" "}
            <Link className="al-link" to="/">Go to the dashboard</Link>
          </div>
        </>
      )}
    </section>
  );
}

// ── Shared sign-in states ─────────────────────────────────────────────────

function SameAccount({ info, subs }: { info: ClaudeFolderSignIn; subs: ClaudeSubscription[] }) {
  return info.same_account_as.length ? (
    <Line tone="info">
      This is the same account as {namesOf(info.same_account_as, subs)}. You can still add it, but both
      will show the same limits.
    </Line>
  ) : null;
}

/** The command, the wait, and whatever went wrong. */
function SignInProgress({ flow }: { flow: ReturnType<typeof useFolderSignIn> }) {
  const { info, opened, waiting, gaveUp, error } = flow;
  const state = info?.sign_in.state;
  const wrongKind = state === "not_subscription";
  return (
    <>
      {wrongKind && (
        <Line tone="err">
          {info?.sign_in.email ? `${maskEmail(info.sign_in.email)} is signed in, but not` : "Signed in, but not"}{" "}
          with a Claude subscription. Sign in with a claude.ai account that has a Claude plan.
        </Line>
      )}
      {opened && (waiting || gaveUp) && <SignInCommand opened={opened} />}
      {waiting && !error && (
        <Line tone="busy">Waiting for you to finish the sign-in in your browser… You can leave this screen at any time.</Line>
      )}
      {gaveUp && !wrongKind && (
        <Line tone="info">The sign-in was not completed within 15 minutes. Open it again when you are ready.</Line>
      )}
      {error && <Line tone="err">{error}</Line>}
    </>
  );
}

// ── Another account ───────────────────────────────────────────────────────

function Step({
  n,
  current,
  title,
  children,
}: {
  n: number;
  /** The step the user is at; 4 when all are done. */
  current: number;
  title: string;
  children?: ReactNode;
}) {
  const state = n < current ? "done" : n === current ? "now" : "later";
  return (
    <li className={`cs-step ${state}`} aria-current={state === "now" ? "step" : undefined}>
      <span className="cs-num" aria-hidden="true">{state === "done" ? <Check size={11} strokeWidth={3} /> : n}</span>
      <div className="cs-grow">
        <h3 id={`cs-step-${n}`} tabIndex={-1}>
          {title}
          {state === "done" && <span className="cs-hidden"> (done)</span>}
        </h3>
        {children}
      </div>
    </li>
  );
}

const PROPOSE_MS = 250;

function AnotherAccount({
  subs,
  usable,
  cancelTo,
  onAdded,
  onAgain,
  startFocused,
}: {
  subs: ClaudeSubscription[];
  usable: boolean;
  cancelTo: string;
  onAdded: () => void;
  onAgain: () => void;
  startFocused: boolean;
}) {
  const [name, setName] = useState("");
  const [folder, setFolder] = useState("");
  /** The user has chosen the folder, so it no longer follows the name. */
  const [edited, setEdited] = useState(false);
  const [existing, setExisting] = useState<string | null>(null);
  const [nameError, setNameError] = useState<string | null>(null);
  const [folderError, setFolderError] = useState<string | null>(null);
  /** The folder being signed in to; null while step 1 is open. */
  const [chosen, setChosen] = useState<string | null>(null);
  /** Step 1 is being checked. */
  const [checking, setChecking] = useState(false);
  /** Goes up with every request for a proposal, so late answers to earlier ones are dropped. */
  const proposal = useRef(0);

  const flow = useFolderSignIn();
  const { adding, error: addError, added, add } = useAdd(onAdded);

  const panelRef = useRef<HTMLElement>(null);
  const nameRef = useRef<HTMLInputElement>(null);
  const folderRef = useRef<HTMLInputElement>(null);

  const signedIn = flow.info?.sign_in.state === "signed_in";
  const step = added ? 4 : chosen === null ? 1 : signedIn ? 3 : 2;

  useEffect(() => {
    if (startFocused) nameRef.current?.focus();
  }, [startFocused]);

  // Follow the name with a proposed folder.
  const wanted = name.trim();
  useEffect(() => {
    if (edited || chosen !== null) return;
    if (!wanted) {
      setFolder("");
      return;
    }
    const mine = ++proposal.current;
    const timer = window.setTimeout(() => {
      if (mine !== proposal.current) return;
      proposeClaudeFolder(wanted)
        .then((p) => {
          if (mine !== proposal.current) return;
          setFolder(p.folder);
          setExisting(p.exists ? p.folder : null);
          setFolderError(null);
        })
        .catch((e) => mine === proposal.current && setFolderError(errorText(e)));
    }, PROPOSE_MS);
    return () => {
      proposal.current++;
      window.clearTimeout(timer);
    };
  }, [wanted, edited, chosen]);

  // Move focus along with the steps, unless the user is busy elsewhere.
  const previous = useRef(step);
  useEffect(() => {
    if (previous.current === step) return;
    const forward = step > previous.current;
    previous.current = step;
    const active = document.activeElement;
    if (active && active !== document.body && !panelRef.current?.contains(active)) return;
    if (step === 1) nameRef.current?.focus();
    else if (forward) document.getElementById(`cs-step-${Math.min(step, 3)}`)?.focus();
  }, [step]);

  const proceed = async () => {
    if (checking || flow.busy || !usable) return;
    setNameError(null);
    setFolderError(null);
    if (!wanted) {
      setNameError("Enter a name, such as “Work”.");
      nameRef.current?.focus();
      return;
    }
    setChecking(true);
    await checkFolder();
    setChecking(false);
  };

  const checkFolder = async () => {
    let path = folder.trim();
    if (!edited) {
      // The folder shown may still be the one for an earlier name.
      const mine = ++proposal.current;
      try {
        path = (await proposeClaudeFolder(wanted)).folder;
      } catch (e) {
        if (mine === proposal.current) setFolderError(errorText(e));
        return;
      }
      if (mine !== proposal.current) return; // the screen is gone
      setFolder(path);
    }
    if (!path) {
      setFolderError("Enter a folder for this sign-in.");
      folderRef.current?.focus();
      return;
    }
    const info = await flow.look(path);
    if (!info) return; // `flow.error` says why
    if (info.subscription_id !== null) {
      flow.reset();
      setFolderError(`${namesOf([info.subscription_id], subs)} already uses this folder. Choose another one.`);
      folderRef.current?.focus();
      return;
    }
    setFolder(info.folder);
    setChosen(info.folder);
  };

  const goBack = () => {
    flow.reset();
    setChosen(null);
  };

  const problem = folderError ?? (step === 1 ? flow.error : null);
  const locked = chosen !== null;
  const who = flow.info && accountText(flow.info.sign_in, true);
  const signingIn = flow.waiting || flow.busy === "opening";

  const signInButton = (label: string, primary: boolean) => (
    <button
      type="button"
      className={`mm-btn${primary ? " primary" : ""}`}
      disabled={!usable}
      aria-disabled={flow.busy !== null || adding}
      onClick={() => flow.busy === null && !adding && void flow.open(chosen)}
    >
      {flow.busy === "opening" ? <Spinner /> : <ExternalLink size={12} aria-hidden="true" />} {label}
    </button>
  );

  return (
    <section className="cs-panel" ref={panelRef} aria-labelledby="cs-another-title">
      <h2 id="cs-another-title">Add another account</h2>
      <ol className="cs-steps">
        <Step n={1} current={step} title="Name it">
          <form
            noValidate
            onSubmit={(e) => {
              e.preventDefault();
              if (!locked) void proceed();
            }}
          >
            <div className="cs-fields">
              <div className="cs-field-name">
                <label className="cs-label" htmlFor="cs-name">Name</label>
                <input
                  ref={nameRef}
                  id="cs-name"
                  className="mm-input"
                  placeholder="e.g. Work"
                  autoComplete="off"
                  maxLength={MAX_NAME_CHARS}
                  value={name}
                  readOnly={locked || checking}
                  disabled={!usable}
                  aria-invalid={nameError ? true : undefined}
                  aria-describedby={nameError ? "cs-name-err" : undefined}
                  onChange={(e) => {
                    setName(e.target.value);
                    setNameError(null);
                    if (!folder.trim()) setEdited(false);
                  }}
                />
              </div>
              <div className="cs-grow">
                <label className="cs-label" htmlFor="cs-folder">Profile folder</label>
                <input
                  ref={folderRef}
                  id="cs-folder"
                  className="mm-input mm-mono"
                  autoComplete="off"
                  spellCheck={false}
                  value={folder}
                  title={folder}
                  readOnly={locked || checking}
                  disabled={!usable}
                  aria-invalid={problem ? true : undefined}
                  aria-describedby={problem ? "cs-folder-err" : "cs-folder-hint"}
                  onChange={(e) => {
                    setFolder(e.target.value);
                    setEdited(true);
                    setFolderError(null);
                    flow.reset();
                  }}
                />
              </div>
              {locked ? (
                !added && (
                  <button type="button" className="mm-btn" disabled={adding} onClick={goBack}>Change</button>
                )
              ) : (
                <button type="submit" className="mm-btn primary" disabled={!usable} aria-disabled={checking || flow.busy !== null}>
                  {checking ? <><Spinner /> Checking…</> : "Continue"}
                </button>
              )}
            </div>
            {nameError && <div id="cs-name-err"><Line tone="err">{nameError}</Line></div>}
            {problem && <div id="cs-folder-err"><Line tone="err">{problem}</Line></div>}
            {!locked && existing !== null && existing === folder && (
              <div className="cs-hint strong" role="status">
                This folder already exists and may still be signed in.
              </div>
            )}
            <div className="cs-hint" id="cs-folder-hint">
              A separate folder keeps this sign-in apart from your main one.
            </div>
          </form>
        </Step>

        <Step n={2} current={step} title="Sign in">
          {locked && (
            <div className="cs-steprow">
              <div className="cs-grow">
                {signedIn ? (
                  <Line tone="ok">
                    <span title={flow.info?.sign_in.email ?? undefined}>Signed in{who ? ` as ${who}` : ""}</span>
                  </Line>
                ) : (
                  "Opens Claude Code’s own sign-in in your browser, for this folder only."
                )}
              </div>
              {!added &&
                (signedIn
                  ? signInButton("Use a different account", false)
                  : signInButton(flow.opened ? "Open sign-in again" : "Open sign-in", !flow.opened))}
            </div>
          )}
          {locked && !added && <SignInProgress flow={flow} />}
          {signedIn && !added && flow.info && <SameAccount info={flow.info} subs={subs} />}
        </Step>

        <Step n={3} current={step} title="Add it">
          {!added && (
            <div className="cs-steprow" id="cs-add-note">
              {signedIn && signingIn
                ? "Finish the new sign-in first. To add the account that is signed in now, choose “Change”, then “Continue”."
                : "The first reading is taken as soon as the subscription is added."}
            </div>
          )}
          {addError && <Line tone="err">Not added. {addError}</Line>}
          {added && <FirstReading added={added} checking={adding} />}
        </Step>
      </ol>

      <div className="cs-stepfoot">
        {added ? (
          <>
            {!adding && <button type="button" className="mm-btn" onClick={onAgain}>Add another</button>}
            <Link className="mm-btn primary cs-linkbtn" to="/">Go to the dashboard</Link>
          </>
        ) : (
          <>
            <Link className="mm-btn cs-linkbtn" to={cancelTo}>Cancel</Link>
            <button
              type="button"
              className={`mm-btn${step === 3 ? " primary" : ""}`}
              disabled={step !== 3 || !usable}
              aria-disabled={adding || signingIn}
              aria-describedby="cs-add-note"
              onClick={() => {
                if (chosen === null || adding || signingIn) return;
                flow.stop();
                void add(wanted, chosen);
              }}
            >
              {adding && <Spinner />} {adding ? "Adding…" : "Add subscription"}
            </button>
          </>
        )}
      </div>
    </section>
  );
}

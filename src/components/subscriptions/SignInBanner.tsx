import { useEffect, useRef, useState } from "react";
import { TriangleAlert } from "lucide-react";
import type { ClaudeSubscription } from "../../lib/subscriptions";
import { removeProvider } from "../../lib/tauri";
import { errorText } from "../../pages/providers/helpers";
import { subscriptionName, type SignInProblem } from "./format";
import { useSignInAgain } from "./hooks";
import { Line, SignInCommand, Spinner } from "./parts";

/** A subscription that gets no readings until the user signs in again. */
export function SignInBanner({
  subscription: s,
  problem,
  allPaused,
  onRemoved,
}: {
  subscription: ClaudeSubscription;
  problem: SignInProblem;
  /** Syncing is paused for all providers, so a new sign-in is not noticed. */
  allPaused: boolean;
  onRemoved: () => void;
}) {
  const name = subscriptionName(s);
  const signIn = useSignInAgain(s);
  const [confirming, setConfirming] = useState(false);
  const [removing, setRemoving] = useState(false);
  const [removeError, setRemoveError] = useState<string | null>(null);
  const keepRef = useRef<HTMLButtonElement>(null);
  const removeRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    if (confirming) keepRef.current?.focus();
  }, [confirming]);

  const remove = async () => {
    if (removing) return;
    setRemoving(true);
    setRemoveError(null);
    try {
      await removeProvider(s.id);
      onRemoved();
    } catch (e) {
      setRemoveError(errorText(e));
      setRemoving(false);
    }
  };

  return (
    <section className="cs-banner err" aria-label={`${name}: ${problem.title}`}>
      <TriangleAlert className="cs-banner-icon" size={16} aria-hidden="true" />
      <div className="cs-grow">
        <div className="cs-banner-row">
          <div className="cs-grow">
            <div className="cs-strong">{name}: {problem.title}</div>
            <div className="cs-banner-text">{problem.text}</div>
            {allPaused && (
              <div className="cs-banner-text">
                Syncing is paused, so this notice stays after you sign in. It updates once syncing is resumed.
              </div>
            )}
          </div>
          {!confirming && (
            <div className="cs-actions">
              <button
                type="button"
                className="mm-btn"
                aria-label={`Sign in again to ${name}`}
                aria-disabled={signIn.opening}
                onClick={() => void signIn.open()}
              >
                {signIn.opening && <Spinner />} Sign in again
              </button>
              <button
                ref={removeRef}
                type="button"
                className="mm-btn ghost"
                aria-label={`Remove ${name}`}
                onClick={() => setConfirming(true)}
              >
                Remove
              </button>
            </div>
          )}
        </div>
        {signIn.error && <Line tone="err">{signIn.error}</Line>}
        {signIn.opened && !confirming && <SignInCommand opened={signIn.opened} />}
        {confirming && (
          <div className="cs-confirm" role="group" aria-labelledby={`cs-remove-${s.id}`}>
            <div id={`cs-remove-${s.id}`}>
              <span className="cs-strong">Remove {name} from ModelMeter?</span> Its stored readings are
              deleted. Its Claude Code folder and the sign-in in it are not touched.
            </div>
            {removeError && <Line tone="err">Not removed. {removeError}</Line>}
            <div className="cs-actions">
              <button
                ref={keepRef}
                type="button"
                className="mm-btn"
                disabled={removing}
                onClick={() => {
                  setConfirming(false);
                  setRemoveError(null);
                  requestAnimationFrame(() => removeRef.current?.focus());
                }}
              >
                Keep subscription
              </button>
              <button type="button" className="mm-btn cs-danger" aria-disabled={removing} onClick={() => void remove()}>
                {removing ? "Removing…" : "Remove subscription"}
              </button>
            </div>
          </div>
        )}
      </div>
    </section>
  );
}

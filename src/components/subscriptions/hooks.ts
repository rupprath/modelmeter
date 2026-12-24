import { useCallback, useEffect, useRef, useState } from "react";
import { getAlertSettings, onAlertsChanged } from "../../lib/alerts";
import {
  getClaudeProgram,
  getClaudeSignIn,
  listClaudeSubscriptions,
  onClaudeSubscriptionsChanged,
  openClaudeSignIn,
  type ClaudeFolderSignIn,
  type ClaudeOpenedSignIn,
} from "../../lib/subscriptions";
import { errorText } from "../../pages/providers/helpers";
import { useLiveData } from "../alerts/useLiveData";

const onChange = (reload: () => void) => onClaudeSubscriptionsChanged(reload);
const onAlerts = (reload: () => void) => onAlertsChanged(reload);

/** All subscriptions, kept current by the change event. */
export const useSubscriptions = () => useLiveData(listClaudeSubscriptions, onChange);

/** State of the Claude Code program, kept current by the change event. */
export const useClaudeProgram = () => useLiveData(getClaudeProgram, onChange);

/** The "plan limits" alert rule: its percentage while it is on, else null. */
export function usePlanAlert(): { percent: number; paused: boolean } | null {
  const { data } = useLiveData(getAlertSettings, onAlerts);
  return data?.plan_limits.enabled
    ? { percent: data.plan_limits.alert_percent, paused: data.paused }
    : null;
}

/** Opens Claude Code's sign-in for an existing subscription. The backend notices its end. */
export function useSignInAgain(s: { is_default: boolean; folder: string } | undefined) {
  const [opening, setOpening] = useState(false);
  const [opened, setOpened] = useState<ClaudeOpenedSignIn | null>(null);
  const [error, setError] = useState<string | null>(null);

  const open = async () => {
    if (!s || opening) return;
    setOpening(true);
    setError(null);
    try {
      setOpened(await openClaudeSignIn(s.is_default ? null : s.folder));
    } catch (e) {
      setError(errorText(e));
    } finally {
      setOpening(false);
    }
  };
  return { opening, opened, error, open };
}

const POLL_MS = 3000;
/** How long the backend waits for a sign-in. */
const WAIT_MS = 15 * 60 * 1000;

/** Sign-in of a folder that is not a subscription yet: look, open, and wait for the user. */
export function useFolderSignIn() {
  const [info, setInfo] = useState<ClaudeFolderSignIn | null>(null);
  const [busy, setBusy] = useState<"looking" | "opening" | null>(null);
  const [opened, setOpened] = useState<ClaudeOpenedSignIn | null>(null);
  const [waiting, setWaiting] = useState(false);
  /** The wait ended without a usable sign-in. */
  const [gaveUp, setGaveUp] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Goes up with every action, so late answers to earlier ones are dropped.
  const turn = useRef(0);
  const timer = useRef<number>();

  const begin = useCallback((): number => {
    window.clearTimeout(timer.current);
    setError(null);
    setWaiting(false);
    setGaveUp(false);
    return ++turn.current;
  }, []);

  useEffect(
    () => () => {
      turn.current++;
      window.clearTimeout(timer.current);
    },
    [],
  );

  /** Stops waiting for a sign-in; what is known about the folder stays. */
  const stop = useCallback(() => {
    begin();
    setOpened(null);
    setBusy(null);
  }, [begin]);

  const reset = useCallback(() => {
    stop();
    setInfo(null);
  }, [stop]);

  /** Resolves to null if it failed (see `error`) or no longer matters. */
  const look = useCallback(
    async (folder: string | null): Promise<ClaudeFolderSignIn | null> => {
      const mine = begin();
      setBusy("looking");
      try {
        const next = await getClaudeSignIn(folder);
        if (mine !== turn.current) return null;
        setInfo(next);
        return next;
      } catch (e) {
        if (mine === turn.current) setError(errorText(e));
        return null;
      } finally {
        if (mine === turn.current) setBusy(null);
      }
    },
    [begin],
  );

  const open = useCallback(
    async (folder: string | null) => {
      const mine = begin();
      setBusy("opening");
      try {
        const result = await openClaudeSignIn(folder);
        if (mine !== turn.current) return;
        setOpened(result);
        setWaiting(true);
        const deadline = Date.now() + WAIT_MS;
        const poll = () => {
          timer.current = window.setTimeout(async () => {
            let pending = true;
            try {
              const next = await getClaudeSignIn(folder);
              if (mine !== turn.current) return;
              setInfo(next);
              setError(null);
              pending = next.sign_in_pending;
              if (!pending) setGaveUp(next.sign_in.state !== "signed_in");
            } catch (e) {
              if (mine !== turn.current) return;
              setError(errorText(e));
              pending = Date.now() < deadline;
              if (!pending) setGaveUp(true);
            }
            if (pending) poll();
            else setWaiting(false);
          }, POLL_MS);
        };
        poll();
      } catch (e) {
        if (mine === turn.current) setError(errorText(e));
      } finally {
        if (mine === turn.current) setBusy(null);
      }
    },
    [begin],
  );

  return { info, busy, opened, waiting, gaveUp, error, look, open, stop, reset };
}

import { useCallback, useEffect, useRef, useState } from "react";
import { errorText } from "../../pages/providers/helpers";

export interface LiveData<T> {
  /** Null until the first load has succeeded. */
  data: T | null;
  /** Why the latest load failed; null once one succeeds. Earlier data is kept. */
  error: string | null;
  reload: () => Promise<void>;
  /** Shows data a command has just returned. */
  apply: (data: T) => void;
}

/**
 * Loads data on mount and again on every change notice, never letting a slow
 * older answer replace a newer one. Both arguments must be stable functions.
 */
export function useLiveData<T>(
  load: () => Promise<T>,
  subscribe: (onChange: () => void) => Promise<() => void>,
): LiveData<T> {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<string | null>(null);
  const started = useRef(0);
  const shown = useRef(0);

  const apply = useCallback((next: T) => {
    shown.current = ++started.current;
    setData(next);
    setError(null);
  }, []);

  const reload = useCallback(async (): Promise<void> => {
    const request = ++started.current;
    try {
      const next = await load();
      if (request < shown.current) {
        // Something newer is on screen, but this load may have been asked for
        // by a change that one does not include: look again.
        return reload();
      }
      shown.current = request;
      setData(next);
      setError(null);
    } catch (e) {
      if (request > shown.current) setError(errorText(e));
    }
  }, [load]);

  useEffect(() => {
    void reload();
    const unsub = subscribe(() => void reload());
    return () => {
      unsub.then((fn) => fn()).catch(() => {});
    };
  }, [reload, subscribe]);

  return { data, error, reload, apply };
}

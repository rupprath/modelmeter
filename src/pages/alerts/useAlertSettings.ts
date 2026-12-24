import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { getAlertSettings, setAlertSettings, type AlertSettings } from "../../lib/alerts";
import { errorText } from "../providers/helpers";

export type Patch = (s: AlertSettings) => AlertSettings;

/**
 * Alert settings that save on every change. `settings` is what is stored plus
 * the changes still being saved, so a refused change disappears by itself.
 * Saves run one after the other, each sending the complete object.
 */
export function useAlertSettings(onSaved: () => void) {
  const [stored, setStored] = useState<AlertSettings | null>(null);
  const [saving, setSaving] = useState<Patch[]>([]);
  const [loadError, setLoadError] = useState<string | null>(null);
  const latest = useRef<AlertSettings | null>(null);
  const queue = useRef<Promise<void>>(Promise.resolve());
  const onSavedRef = useRef(onSaved);
  onSavedRef.current = onSaved;

  const store = (s: AlertSettings) => {
    latest.current = s;
    setStored(s);
  };

  const load = useCallback(() => {
    setLoadError(null);
    getAlertSettings().then(store).catch((e) => setLoadError(errorText(e)));
  }, []);
  useEffect(load, [load]);

  /** Rejects with the backend's error if the change was refused. */
  const save = useCallback((patch: Patch): Promise<void> => {
    setSaving((all) => [...all, patch]);
    const run = queue.current.then(async () => {
      try {
        if (!latest.current) return;
        const next = patch(latest.current);
        await setAlertSettings(next);
        store(next);
        onSavedRef.current();
      } finally {
        setSaving((all) => all.filter((p) => p !== patch));
      }
    });
    queue.current = run.catch(() => {});
    return run;
  }, []);

  const settings = useMemo(
    () => stored && saving.reduce((s, patch) => patch(s), stored),
    [stored, saving],
  );
  return { settings, loadError, load, save };
}

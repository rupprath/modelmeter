import { useEffect, useRef, useState, type PointerEvent } from "react";
import { reorderProviders } from "../../lib/tauri";
import { type Provider } from "../../lib/types";
import { applyOrder, errorText, moveId, sameOrder } from "./helpers";

const SCROLL_EDGE = 36;

/**
 * The provider list in the order to display, with drag and keyboard moves.
 *
 * Moves show at once and are stored in the background, one request at a time:
 * moves made while a request is running collapse into a single follow-up with
 * the latest order. If storing fails the list returns to the last stored order.
 */
export function useProviderOrder(
  providers: Provider[],
  { onSaved, onError }: { onSaved: () => void; onError: (message: string) => void },
) {
  const [order, setOrder] = useState<number[] | null>(null);
  const [dragId, setDragId] = useState<number | null>(null);

  const rows = applyOrder(providers, order);
  const ids = rows.map((p) => p.id);

  const idsRef = useRef(ids);
  idsRef.current = ids;
  const callbacks = useRef({ onSaved, onError });
  callbacks.current = { onSaved, onError };

  const stored = useRef<number[]>([]);
  const saving = useRef(false);
  const queued = useRef<number[] | null>(null);
  const dragging = useRef(false);
  const endDrag = useRef<(() => void) | null>(null);
  const rowEls = useRef(new Map<number, HTMLElement>());

  // Fresh data from the backend carries the stored order.
  useEffect(() => {
    if (!saving.current && !dragging.current) setOrder(null);
  }, [providers]);

  useEffect(() => () => endDrag.current?.(), []);

  const show = (next: number[]) => {
    idsRef.current = next;
    setOrder(next);
  };

  const save = async (next: number[]) => {
    if (saving.current) {
      queued.current = next;
      return;
    }
    saving.current = true;
    let current: number[] | null = next;
    while (current) {
      try {
        await reorderProviders(current);
        stored.current = current;
        current = queued.current;
        queued.current = null;
      } catch (e) {
        queued.current = null;
        current = null;
        show(stored.current);
        callbacks.current.onError(errorText(e));
      }
    }
    saving.current = false;
    callbacks.current.onSaved();
  };

  /** Moves a row to an index. Returns its new index, or null if it did not move. */
  const move = (id: number, toIndex: number): number | null => {
    const before = idsRef.current;
    const next = moveId(before, id, toIndex);
    if (sameOrder(before, next)) return null;
    if (!saving.current) stored.current = before;
    show(next);
    void save(next);
    return next.indexOf(id);
  };

  const startDrag = (id: number, e: PointerEvent<HTMLElement>, onDropped: (index: number) => void) => {
    if (e.button !== 0 || dragging.current) return;
    const before = idsRef.current;
    const pointer = e.pointerId;
    const scroller = e.currentTarget.closest<HTMLElement>("[data-pv-scroll]");
    dragging.current = true;
    setDragId(id);

    // Listen on the window rather than capturing the pointer: reordering moves
    // the handle in the DOM, which would drop the capture.
    const onMove = (ev: globalThis.PointerEvent) => {
      if (ev.pointerId !== pointer) return;
      if (scroller) {
        const box = scroller.getBoundingClientRect();
        if (ev.clientY < box.top + SCROLL_EDGE) scroller.scrollTop -= 10;
        else if (ev.clientY > box.bottom - SCROLL_EDGE) scroller.scrollTop += 10;
      }
      // Step past each neighbour whose middle the pointer has crossed.
      const list = idsRef.current;
      const from = list.indexOf(id);
      if (from < 0) return;
      const middle = (i: number) => {
        const box = rowEls.current.get(list[i])?.getBoundingClientRect();
        return box ? box.top + box.height / 2 : null;
      };
      let to = from;
      for (let i = from + 1; i < list.length; i++) {
        const y = middle(i);
        if (y === null || ev.clientY <= y) break;
        to = i;
      }
      for (let i = from - 1; to <= from && i >= 0; i--) {
        const y = middle(i);
        if (y === null || ev.clientY >= y) break;
        to = i;
      }
      if (to !== from) show(moveId(list, id, to));
    };

    const finish = (keep: boolean) => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onCancel);
      window.removeEventListener("keydown", onKey, true);
      endDrag.current = null;
      dragging.current = false;
      setDragId(null);
      const after = idsRef.current;
      if (sameOrder(before, after)) return;
      if (!keep) {
        show(before);
        return;
      }
      if (!saving.current) stored.current = before;
      void save(after);
      onDropped(after.indexOf(id));
    };
    const onUp = (ev: globalThis.PointerEvent) => {
      if (ev.pointerId === pointer) finish(true);
    };
    const onCancel = (ev: globalThis.PointerEvent) => {
      if (ev.pointerId === pointer) finish(false);
    };
    const onKey = (ev: globalThis.KeyboardEvent) => {
      if (ev.key !== "Escape") return;
      ev.preventDefault();
      ev.stopPropagation();
      finish(false);
    };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onCancel);
    window.addEventListener("keydown", onKey, true);
    endDrag.current = () => finish(false);
  };

  const rowRef = (id: number) => (el: HTMLElement | null) => {
    if (el) rowEls.current.set(id, el);
    else rowEls.current.delete(id);
  };

  return { rows, dragId, move, startDrag, rowRef };
}

import { useLayoutEffect, useRef, useState } from "react";
import type { DetailGranularity, DetailMetric } from "../../lib/types";
import { formatBucket, formatMetric, type ChartSeries } from "./format";

const WIDTH = 600;
const HEIGHT = 120;
/** Narrowest slot per bar, in px, before the chart starts to scroll sideways. */
const MIN_SLOT_PX = 3;

interface Props {
  buckets: number[];
  series: ChartSeries[];
  metric: DetailMetric;
  granularity: DetailGranularity;
  /** Accessible name of the chart. */
  label: string;
}

interface Tick {
  key: number;
  text: string;
  style: React.CSSProperties;
}

const centred = (fraction: number) => ({ left: `${fraction * 100}%`, transform: "translateX(-50%)" });

/**
 * Date labels under the bars. More than two days of hourly bars are labelled
 * at local midnights, newest first, so the spacing stays even.
 */
function ticksFor(buckets: number[], granularity: DetailGranularity): Tick[] {
  const n = buckets.length;
  if (granularity === "hour" && n > 48) {
    const slotPx = Math.max(WIDTH / n, MIN_SLOT_PX);
    const every = Math.ceil(70 / (24 * slotPx));
    return buckets
      .map((ts, i) => ({ ts, i }))
      .filter(({ ts }) => new Date(ts * 1000).getHours() === 0)
      .reverse()
      .filter((_, k) => k % every === 0)
      .filter(({ i }) => i * slotPx > 25 && (n - i) * slotPx > 25)
      .map(({ ts, i }) => ({
        key: i,
        text: new Date(ts * 1000).toLocaleDateString(undefined, { month: "short", day: "numeric" }),
        style: centred(i / n),
      }));
  }
  const indices = tickIndices(n);
  return indices.map((i, k) => ({
    key: i,
    text: formatBucket(buckets[i], granularity),
    style:
      k === 0 ? { left: 0 }
      : k === indices.length - 1 ? { right: 0 }
      : centred((i + 0.5) / n),
  }));
}

function tickIndices(n: number): number[] {
  const scrollWidth = n * MIN_SLOT_PX;
  const wanted = n <= 7 ? n : scrollWidth > WIDTH ? Math.ceil(scrollWidth / 130) : 5;
  if (wanted <= 1) return [0];
  return Array.from({ length: wanted }, (_, i) => Math.round((i * (n - 1)) / (wanted - 1)));
}

/** Stacked bars, one per bucket, drawn like DailyBars: a stretched SVG. */
export function StackedBars({ buckets, series, metric, granularity, label }: Props) {
  const n = buckets.length;
  const wrapRef = useRef<HTMLDivElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const plotRef = useRef<HTMLDivElement>(null);
  const [active, setActive] = useState<{ i: number; x: number; frac: number } | null>(null);
  /** Where this component last scrolled the chart to. */
  const ownScroll = useRef<number | null>(null);
  /** The focus about to arrive comes from a press on the chart. */
  const pressed = useRef(false);
  const pointer = useRef<{ x: number; y: number } | null>(null);

  const scrollTo = (el: HTMLElement, left: number) => {
    el.scrollLeft = left;
    ownScroll.current = el.scrollLeft; // the browser may have clamped it
  };

  // A chart too wide to fit starts at the newest end.
  useLayoutEffect(() => {
    const el = scrollRef.current;
    if (el) scrollTo(el, el.scrollWidth);
    setActive(null);
  }, [n, granularity, buckets[0]]); // eslint-disable-line react-hooks/exhaustive-deps

  const totals = buckets.map((_, i) => series.reduce((s, x) => s + Math.max(x.values[i] ?? 0, 0), 0));
  const max = Math.max(...totals, 0) * 1.05 || 1;
  const slot = WIDTH / n;
  const gap = Math.min(2, slot * 0.2);
  const bw = slot - gap;

  const base = new Array<number>(n).fill(0);
  const paths = series.map((s) => {
    let d = "";
    for (let i = 0; i < n; i++) {
      const h = (Math.max(s.values[i] ?? 0, 0) / max) * HEIGHT;
      if (h <= 0) continue;
      // A hairline of card surface separates stacked segments.
      const drawn = h > 3 && base[i] > 0 ? h - 1 : h;
      const y = HEIGHT - base[i] - h;
      d += `M${(i * slot).toFixed(2)} ${y.toFixed(2)}h${bw.toFixed(2)}v${drawn.toFixed(2)}h-${bw.toFixed(2)}z`;
      base[i] += h;
    }
    return { ...s, d };
  });

  const describe = (i: number): string => {
    const parts = series
      .filter((s) => (s.values[i] ?? 0) > 0)
      .map((s) => `${s.label} ${formatMetric(metric, s.values[i])}`);
    const when = formatBucket(buckets[i], granularity);
    if (parts.length === 0) return `${when}: nothing recorded`;
    return `${when}: total ${formatMetric(metric, totals[i])}; ${parts.join(", ")}`;
  };

  /** Selects bar `i` and places its tooltip, scrolling it into view if asked. */
  const show = (i: number, reveal: boolean) => {
    const wrap = wrapRef.current;
    const plot = plotRef.current;
    const scroller = scrollRef.current;
    if (!wrap || !plot || !scroller) return;
    if (reveal) {
      const centre = ((i + 0.5) / n) * plot.clientWidth;
      if (centre < scroller.scrollLeft) scrollTo(scroller, centre - 20);
      else if (centre > scroller.scrollLeft + scroller.clientWidth) {
        scrollTo(scroller, centre - scroller.clientWidth + 20);
      }
    }
    const plotBox = plot.getBoundingClientRect();
    const wrapBox = wrap.getBoundingClientRect();
    const x = plotBox.left - wrapBox.left + ((i + 0.5) / n) * plotBox.width;
    setActive({ i, x, frac: wrapBox.width ? x / wrapBox.width : 0.5 });
  };

  // Scrolling by the user leaves the tooltip in the wrong place; scrolling to
  // the bar the user has moved to does not.
  const handleScroll = () => {
    if (scrollRef.current?.scrollLeft === ownScroll.current) return;
    ownScroll.current = null;
    pointer.current = null;
    setActive(null);
  };

  const handleMove = (e: React.MouseEvent) => {
    // Browsers also send this when the chart scrolls under a resting pointer,
    // which must not take the selection from the keyboard.
    if (pointer.current?.x === e.clientX && pointer.current.y === e.clientY) return;
    pointer.current = { x: e.clientX, y: e.clientY };
    showAt(e);
  };

  const showAt = (e: React.MouseEvent) => {
    const box = plotRef.current?.getBoundingClientRect();
    if (!box || !box.width) return;
    const i = Math.floor(((e.clientX - box.left) / box.width) * n);
    show(Math.min(Math.max(i, 0), n - 1), false);
  };

  const handleLeave = () => {
    pointer.current = null;
    setActive(null);
  };

  const handlePress = (e: React.MouseEvent) => {
    pressed.current = true;
    showAt(e);
  };

  const handleFocus = () => {
    if (!pressed.current) show(n - 1, true);
    pressed.current = false;
  };

  const handleKey = (e: React.KeyboardEvent) => {
    const from = active?.i ?? n - 1;
    const to =
      e.key === "ArrowLeft" || e.key === "ArrowDown" ? from - 1
      : e.key === "ArrowRight" || e.key === "ArrowUp" ? from + 1
      : e.key === "Home" ? 0
      : e.key === "End" ? n - 1
      : e.key === "Escape" ? null
      : undefined;
    if (to === undefined) return;
    e.preventDefault();
    if (to === null) setActive(null);
    else show(Math.min(Math.max(to, 0), n - 1), true);
  };

  const current = active && active.i < n ? active : null;
  const spoken = current?.i ?? n - 1;
  const ticks = ticksFor(buckets, granularity);

  return (
    <div className="pd-chart" ref={wrapRef} onMouseLeave={handleLeave}>
      <div className="pd-chart-scroll" ref={scrollRef} onScroll={handleScroll}>
        <div
          className="pd-plot"
          ref={plotRef}
          style={{ width: `max(100%, ${n * MIN_SLOT_PX}px)` }}
          role="slider"
          tabIndex={0}
          aria-label={`${label}. Use the arrow keys to read each bar.`}
          aria-orientation="horizontal"
          aria-valuemin={0}
          aria-valuemax={n - 1}
          aria-valuenow={spoken}
          aria-valuetext={describe(spoken)}
          onMouseMove={handleMove}
          onMouseDown={handlePress}
          onFocus={handleFocus}
          onBlur={() => {
            pressed.current = false;
            setActive(null);
          }}
          onKeyDown={handleKey}
        >
          <svg
            viewBox={`0 0 ${WIDTH} ${HEIGHT}`}
            width="100%"
            height={HEIGHT}
            preserveAspectRatio="none"
            aria-hidden="true"
          >
            {[0.33, 0.66].map((f) => (
              <line
                key={f}
                x1={0}
                x2={WIDTH}
                y1={HEIGHT * f}
                y2={HEIGHT * f}
                stroke="var(--mm-border)"
                strokeDasharray="2 3"
                vectorEffect="non-scaling-stroke"
              />
            ))}
            {current && (
              <rect x={current.i * slot} y={0} width={bw} height={HEIGHT} fill="var(--mm-border-strong)" />
            )}
            {paths.map((p) => (
              <path key={p.key} data-series={p.label} d={p.d} style={{ fill: p.color }} />
            ))}
          </svg>
          <div className="pd-ticks" aria-hidden="true">
            {ticks.map((t) => (
              <span key={t.key} style={t.style}>
                {t.text}
              </span>
            ))}
          </div>
        </div>
      </div>

      {current && (
        <div
          className="pd-tip"
          // The slider's value text already says this to screen readers.
          aria-hidden="true"
          style={{
            left: current.x,
            transform: `translate(${current.frac < 0.3 ? "-12px" : current.frac > 0.7 ? "calc(-100% + 12px)" : "-50%"}, -100%)`,
          }}
        >
          <div className="pd-tip-head">
            <span>{formatBucket(buckets[current.i], granularity)}</span>
            <span>{formatMetric(metric, totals[current.i])}</span>
          </div>
          {[...series].reverse().map((s) =>
            (s.values[current.i] ?? 0) > 0 ? (
              <div className="pd-tip-row" key={s.key}>
                <span className="pd-swatch" style={{ background: s.color }} />
                <span>{s.label}</span>
                <span className="pd-tip-val">{formatMetric(metric, s.values[current.i])}</span>
              </div>
            ) : null,
          )}
        </div>
      )}
    </div>
  );
}

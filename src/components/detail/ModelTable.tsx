import type { DetailTotals, ModelDetail } from "../../lib/types";
import { formatCount, formatMoney, formatTokens, modelLabel, OTHER_COLOR } from "./format";

/** A figure the provider did not report: a dash, spelled out for screen readers. */
export function NotReported() {
  return (
    <>
      <span aria-hidden="true" title="Not reported">–</span>
      <span className="pd-sr">not reported</span>
    </>
  );
}

export function Figure({ value, format }: { value: number | null; format: (v: number) => string }) {
  return value === null ? <NotReported /> : <>{format(value)}</>;
}

function Numbers({ totals }: { totals: DetailTotals }) {
  return (
    <>
      <td className="pd-num"><Figure value={totals.requests} format={formatCount} /></td>
      <td className="pd-num" title={totals.input_tokens === null ? undefined : formatCount(totals.input_tokens)}>
        <Figure value={totals.input_tokens} format={formatTokens} />
      </td>
      <td className="pd-num" title={totals.output_tokens === null ? undefined : formatCount(totals.output_tokens)}>
        <Figure value={totals.output_tokens} format={formatTokens} />
      </td>
      <td className="pd-num pd-strong"><Figure value={totals.cost_usd} format={formatMoney} /></td>
    </>
  );
}

interface Props {
  models: ModelDetail[];
  totals: DetailTotals;
  colors: Map<string, string>;
}

export function ModelTable({ models, totals, colors }: Props) {
  return (
    <div className="pd-table-wrap">
      <table className="pd-table" aria-labelledby="pd-by-model">
        <thead>
          <tr>
            <th scope="col" className="pd-col-model">Model</th>
            <th scope="col" className="pd-num">Requests</th>
            <th scope="col" className="pd-num">Input</th>
            <th scope="col" className="pd-num">Output</th>
            <th scope="col" className="pd-num">Cost</th>
            <th scope="col" className="pd-col-share">Share<span className="pd-sr"> of cost</span></th>
          </tr>
        </thead>
        <tbody>
          {models.map((m) => {
            const color = colors.get(m.model) ?? OTHER_COLOR;
            const pct = m.cost_share === null || m.totals.cost_usd === null ? null : m.cost_share * 100;
            return (
              <tr key={m.model}>
                <th scope="row">
                  <span className="pd-model">
                    <span className="pd-swatch" style={{ background: color }} aria-hidden="true" />
                    <span
                      className={m.model === "" ? "pd-unattributed" : undefined}
                      title={m.model === "" ? "The provider did not say which model this usage belongs to" : undefined}
                    >
                      {modelLabel(m.model)}
                    </span>
                  </span>
                </th>
                <Numbers totals={m.totals} />
                <td>
                  {pct === null ? (
                    <span className="pd-share"><NotReported /></span>
                  ) : (
                    <span className="pd-share">
                      <span className="pd-share-track" aria-hidden="true">
                        <span style={{ width: `${Math.min(Math.max(pct, 0), 100)}%`, background: color }} />
                      </span>
                      <span className="pd-share-pct">{pct > 0 && pct < 0.5 ? "<1" : Math.round(pct)}%</span>
                    </span>
                  )}
                </td>
              </tr>
            );
          })}
        </tbody>
        <tfoot>
          <tr>
            <th scope="row">Total</th>
            <Numbers totals={totals} />
            <td />
          </tr>
        </tfoot>
      </table>
    </div>
  );
}

import { Link } from "react-router-dom";
import { useAlerts } from "./AlertsContext";
import { passesText } from "./format";
import { SeverityIcon } from "./parts";

/** The most important active alert, at the top of the dashboard. */
export function AlertBanner() {
  const { data } = useAlerts();
  if (!data || data.paused || data.active.length === 0) return null;
  const [first, ...rest] = data.active;
  const passes = passesText(first);

  return (
    <section className={`al-banner ${first.severity}`} aria-label="Alerts">
      <SeverityIcon severity={first.severity} size={16} />
      <div className="al-grow">
        <div className="al-strong">{first.title}</div>
        <div className="al-banner-detail">
          {first.detail}
          {passes && ` ${passes}`}
          {rest.length > 0 && <span className="al-strong"> +{rest.length} more</span>}
        </div>
      </div>
      <Link className="mm-btn al-linkbtn" to="/alerts">View alerts</Link>
    </section>
  );
}

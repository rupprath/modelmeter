import { createContext, useContext, type ReactNode } from "react";
import { listAlerts, onAlertsChanged, type AlertList } from "../../lib/alerts";
import { useLiveData, type LiveData } from "./useLiveData";

const AlertsContext = createContext<LiveData<AlertList>>({
  data: null,
  error: null,
  reload: async () => {},
  apply: () => {},
});

const subscribe = (onChange: () => void) => onAlertsChanged(onChange);

/**
 * Holds the one copy of the alert list that the rail badge, the dashboard
 * banner and the Alerts page all read.
 */
export function AlertsProvider({ children }: { children: ReactNode }) {
  return (
    <AlertsContext.Provider value={useLiveData(listAlerts, subscribe)}>{children}</AlertsContext.Provider>
  );
}

export const useAlerts = () => useContext(AlertsContext);

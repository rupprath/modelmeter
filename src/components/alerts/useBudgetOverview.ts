import { getBudgetOverview } from "../../lib/alerts";
import { onProviderSyncComplete } from "../../lib/tauri";
import { useLiveData } from "./useLiveData";

const subscribe = (onChange: () => void) => onProviderSyncComplete(onChange);

/** This month's spend, projection and budget for every scope, kept current. */
export const useBudgetOverview = () => useLiveData(getBudgetOverview, subscribe);

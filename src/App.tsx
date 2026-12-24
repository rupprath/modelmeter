import { useCallback, useEffect, useState } from "react";
import { MemoryRouter, Routes, Route, Navigate } from "react-router-dom";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { LogicalSize } from "@tauri-apps/api/dpi";

import { AppShell } from "./components/layout/AppShell";
import { TitleBar } from "./components/layout/TitleBar";
import { Dashboard } from "./pages/Dashboard";
import { Providers } from "./pages/Providers";
import { ProviderDetail } from "./pages/ProviderDetail";
import { Alerts } from "./pages/Alerts";
import { AddSubscription } from "./pages/AddSubscription";
import { AlertsProvider } from "./components/alerts/AlertsContext";
import { useLiveData } from "./components/alerts/useLiveData";
import { ADD_SUBSCRIPTION } from "./components/subscriptions/format";
import { GeneralSettings } from "./pages/settings/GeneralSettings";

import { listProviders, listProviderKinds, getSyncStatus, triggerSyncAll, onProviderSyncComplete, getConfig } from "./lib/tauri";
import { onClaudeSubscriptionsChanged } from "./lib/subscriptions";
import { type ProviderKindMeta } from "./lib/types";
import { applyThemePref, onThemeChanged, type ThemePref } from "./lib/theme";

/** Whatever can change the provider list or the sync state. */
const onAnyChange = (reload: () => void): Promise<() => void> =>
  Promise.all([onProviderSyncComplete(reload), onClaudeSubscriptionsChanged(reload)]).then(
    (unsubs) => () => unsubs.forEach((fn) => fn()),
  );

function AppRoutes() {
  const { data: list, error: listError, reload: reloadProviders } = useLiveData(listProviders, onAnyChange);
  const { data: syncStatus, reload: reloadStatus } = useLiveData(getSyncStatus, onAnyChange);
  const [providerKinds, setProviderKinds] = useState<ProviderKindMeta[]>([]);
  /** Show the app without providers rather than wait any longer. */
  const [timedOut, setTimedOut] = useState(false);
  const providers = list ?? (listError !== null || timedOut ? [] : null);

  const refreshProviders = useCallback(() => {
    void reloadProviders();
    void reloadStatus();
  }, [reloadProviders, reloadStatus]);

  useEffect(() => {
    listProviderKinds().then(setProviderKinds).catch(() => {});
    const timer = setTimeout(() => setTimedOut(true), 5000);
    return () => clearTimeout(timer);
  }, []);

  const handleRefresh = () => {
    triggerSyncAll().catch(() => {});
    void reloadStatus();
  };

  if (providers === null) {
    return (
      <div style={{ width: "100vw", height: "100vh", background: "var(--mm-bg)" }}>
        <TitleBar />
      </div>
    );
  }

  const hasProviders = providers.length > 0;
  const lastSyncedAt = providers.reduce<number>((max, p) => Math.max(max, p.last_sync_succeeded_at ?? 0), 0) || null;

  return (
    <Routes>
      <Route
        path="/"
        element={
          <AppShell onRefresh={handleRefresh}>
            <Dashboard providers={providers} syncStatus={syncStatus} />
          </AppShell>
        }
      />
      <Route
        path="/provider/:id"
        element={
          <AppShell onRefresh={handleRefresh}>
            <ProviderDetail providers={providers} syncStatus={syncStatus} />
          </AppShell>
        }
      />
      <Route
        path="/providers"
        element={
          <AppShell onRefresh={handleRefresh}>
            <Providers
              providers={providers}
              providerKinds={providerKinds}
              syncStatus={syncStatus}
              lastSyncedAt={lastSyncedAt}
              onProvidersChanged={refreshProviders}
            />
          </AppShell>
        }
      />
      <Route
        path={ADD_SUBSCRIPTION}
        element={
          <AppShell onRefresh={handleRefresh}>
            <AddSubscription />
          </AppShell>
        }
      />
      <Route
        path="/alerts"
        element={
          <AppShell onRefresh={handleRefresh}>
            <Alerts providers={providers} />
          </AppShell>
        }
      />
      <Route
        path="/settings"
        element={
          <AppShell onRefresh={handleRefresh}>
            <GeneralSettings syncStatus={syncStatus} lastSyncedAt={lastSyncedAt} />
          </AppShell>
        }
      />
      <Route path="*" element={<Navigate to={hasProviders ? "/" : "/providers"} replace />} />
    </Routes>
  );
}

export default function App() {
  useEffect(() => {
    getConfig()
      .then(async (cfg) => {
        applyThemePref((cfg.theme as ThemePref) ?? "system");

        if (cfg.window_height_px != null) {
          const win = getCurrentWindow();
          const outer = await win.outerSize();
          await win.setSize(new LogicalSize(outer.width, cfg.window_height_px));
        }
      })
      .catch(() => applyThemePref("system"));

    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const onMqChange = () => {
      getConfig()
        .then((cfg) => {
          if ((cfg.theme ?? "system") === "system") applyThemePref("system");
        })
        .catch(() => {});
    };
    mq.addEventListener("change", onMqChange);

    const unsub = onThemeChanged(applyThemePref);

    return () => {
      mq.removeEventListener("change", onMqChange);
      unsub.then((fn) => fn());
    };
  }, []);

  return (
    <MemoryRouter>
      <AlertsProvider>
        <AppRoutes />
      </AlertsProvider>
    </MemoryRouter>
  );
}

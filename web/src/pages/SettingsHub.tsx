import { TabbedPage } from "../components/common";
import { useDaemon } from "../state/daemon";
import { tabOf, tabs, type SettingsTab } from "../state/route";
import { MaintenancePage } from "./Maintenance";
import { SettingsPage } from "./Settings";
import { UpdatesPage } from "./Updates";

const labels: Record<SettingsTab, string> = { configuration: "Configuration", updates: "Updates", maintenance: "Maintenance" };

/** Settings: the configuration, updates and maintenance of the server. */
export function SettingsHub({ params, navigate }: { params: URLSearchParams; navigate: (to: string) => void }) {
  const daemon = useDaemon();
  const current = tabOf(params, tabs.settings);
  const update = daemon.update?.update_available && !daemon.update.dismissed ? 1 : 0;
  return (
    <TabbedPage
      title="Settings"
      subtitle="Configuration, updates and maintenance."
      tabs={tabs.settings.map((value) => ({ value, label: labels[value], badge: value === "updates" ? update : 0 }))}
      current={current}
      onChange={(tab) => navigate(tab === "configuration" ? "settings" : `settings?tab=${tab}`)}
    >
      {current === "updates" ? <UpdatesPage /> : current === "maintenance" ? <MaintenancePage navigate={navigate} /> : <SettingsPage section={params.get("section")} navigate={navigate} />}
    </TabbedPage>
  );
}

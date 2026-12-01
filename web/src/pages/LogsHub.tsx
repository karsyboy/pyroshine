import { TabbedPage } from "../components/common";
import { tabOf, tabs, type LogsTab } from "../state/route";
import { DiagnosticsPage } from "./Diagnostics";
import { HistoryPageView } from "./History";

const labels: Record<LogsTab, string> = { diagnostics: "Diagnostics", history: "Session history" };

/** Logs: what the server checked and reported, and the sessions it streamed. */
export function LogsHub({ params, navigate }: { params: URLSearchParams; navigate: (to: string) => void }) {
  const current = tabOf(params, tabs.logs);
  const session = Number(params.get("session"));
  return (
    <TabbedPage
      title="Logs"
      subtitle="Startup checks, recent events and the GPU's load, a support bundle for bug reports, and every session streamed."
      tabs={tabs.logs.map((value) => ({ value, label: labels[value] }))}
      current={current}
      onChange={(tab) => navigate(tab === "diagnostics" ? "logs" : `logs?tab=${tab}`)}
    >
      {current === "history" ? (
        <HistoryPageView selected={Number.isInteger(session) && session > 0 ? session : null} navigate={navigate} />
      ) : (
        <DiagnosticsPage />
      )}
    </TabbedPage>
  );
}

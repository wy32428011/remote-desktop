import React from "react";
import { AlertCircle, CheckCircle2, Info, X, AlertTriangle } from "lucide-react";
import { AuthPromptModal } from "./components/AuthPromptModal";
import { Sidebar } from "./components/Sidebar";
import { UpdateModal } from "./components/UpdateModal";
import { useBackendEvents } from "./hooks/useBackendEvents";
import { DevicesPage } from "./pages/DevicesPage";
import { DiagnosticsPage } from "./pages/DiagnosticsPage";
import { FileTransferPage } from "./pages/FileTransferPage";
import { HistoryPage } from "./pages/HistoryPage";
import { HomePage } from "./pages/HomePage";
import { SecurityPage } from "./pages/SecurityPage";
import { SessionPage } from "./pages/SessionPage";
import { SettingsPage } from "./pages/SettingsPage";
import { useAppStore } from "./stores/appStore";

export const App: React.FC = () => {
  useBackendEvents();

  const tab = useAppStore((s) => s.tab);
  const toasts = useAppStore((s) => s.toasts);
  const dismissToast = useAppStore((s) => s.dismissToast);

  const renderPage = () => {
    switch (tab) {
      case "home":
        return <HomePage />;
      case "devices":
        return <DevicesPage />;
      case "session":
        return <SessionPage />;
      case "files":
        return <FileTransferPage />;
      case "history":
        return <HistoryPage />;
      case "diagnostics":
        return <DiagnosticsPage />;
      case "security":
        return <SecurityPage />;
      case "settings":
        return <SettingsPage />;
    }
  };

  return (
    <div className="h-screen w-screen overflow-hidden flex telemetry-canvas text-slate-100">
      <Sidebar />

      <main className="flex-1 overflow-y-auto px-6 py-5">{renderPage()}</main>

      <UpdateModal />
      <AuthPromptModal />

      {toasts.length > 0 && (
        <div className="fixed bottom-4 right-4 z-50 flex flex-col gap-2 w-80 max-w-[90vw]">
          {toasts.map((t) => {
            const palette =
              t.level === "success"
                ? "bg-emerald-950/95 border-emerald-500/45 text-emerald-100"
                : t.level === "warn"
                  ? "bg-amber-950/95 border-amber-500/45 text-amber-100"
                  : t.level === "error"
                    ? "bg-rose-950/95 border-rose-500/45 text-rose-100"
                    : "bg-slate-900/95 border-cyan-500/40 text-slate-100";

            const Icon =
              t.level === "success"
                ? CheckCircle2
                : t.level === "warn"
                  ? AlertTriangle
                  : t.level === "error"
                    ? AlertCircle
                    : Info;

            return (
              <div
                key={t.id}
                className={`rounded-xl border backdrop-blur-md px-3.5 py-2.5 shadow-xl flex items-start gap-2.5 text-xs ${palette}`}
              >
                <Icon className="w-4 h-4 shrink-0 mt-0.5" />
                <span className="flex-1 leading-relaxed break-words">{t.message}</span>
                <button
                  onClick={() => dismissToast(t.id)}
                  className="text-slate-400 hover:text-white shrink-0 cursor-pointer"
                >
                  <X className="w-3.5 h-3.5" />
                </button>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
};

export default App;

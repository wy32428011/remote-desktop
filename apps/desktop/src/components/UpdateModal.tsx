import React from "react";
import {
  AlertTriangle,
  ArrowUpCircle,
  Download,
  ExternalLink,
  RefreshCw,
  ShieldCheck,
  X,
} from "lucide-react";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import { formatBundleKind, formatBytes, formatIsoDate } from "../utils/format";

export const UpdateModal: React.FC = () => {
  const updateState = useAppStore((s) => s.updateState);
  const updateModalOpen = useAppStore((s) => s.updateModalOpen);
  const setUpdateModalOpen = useAppStore((s) => s.setUpdateModalOpen);
  const downloadAndInstallUpdate = useAppStore((s) => s.downloadAndInstallUpdate);
  const skipUpdateVersion = useAppStore((s) => s.skipUpdateVersion);
  const session = useAppStore((s) => s.session);
  const pushToast = useAppStore((s) => s.pushToast);

  const available = updateState?.available;
  if (!updateModalOpen || !updateState || !available) {
    return null;
  }

  const phase = updateState.phase;
  const isBusy =
    phase === "downloading" || phase === "verifying" || phase === "installing";

  const hasActiveSession =
    session?.state === "active" ||
    session?.state === "degraded" ||
    session?.state === "reconnecting";

  const pct = Math.max(0, Math.min(100, Math.round(updateState.progress_percent || 0)));

  const handleOpenGithub = async () => {
    try {
      await api.openReleasePage(available.release_url);
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  return (
    <div className="fixed inset-0 z-40 bg-black/75 backdrop-blur-sm flex items-center justify-center p-4">
      <div className="w-full max-w-xl rounded-2xl console-card border border-cyan-500/40 p-6 space-y-4 shadow-[0_0_60px_rgba(34,211,238,0.18)]">
        <div className="flex items-start justify-between gap-4">
          <div className="flex items-center gap-3">
            <div className="w-11 h-11 rounded-xl bg-cyan-500/15 border border-cyan-400/40 flex items-center justify-center">
              <ArrowUpCircle className="w-6 h-6 text-cyan-300" />
            </div>
            <div>
              <h2 className="text-base font-semibold text-slate-100">
                发现 RemoteDesktop 新版本
              </h2>
              <p className="text-xs text-slate-400 mt-0.5 font-mono">
                v{updateState.current_version} → v{available.version} ({available.tag})
              </p>
            </div>
          </div>

          <button
            type="button"
            disabled={isBusy}
            onClick={() => setUpdateModalOpen(false)}
            className="p-1.5 rounded-lg text-slate-400 hover:text-slate-100 hover:bg-slate-800/70 transition-colors cursor-pointer disabled:opacity-40"
            title="稍后提醒"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="rounded-xl bg-slate-900/90 border border-slate-800 p-3.5 space-y-2 text-xs">
          <div className="flex items-center justify-between gap-3">
            <span className="text-slate-400">发布时间</span>
            <span className="text-slate-200">{formatIsoDate(available.pub_date)}</span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-slate-400">匹配安装包</span>
            <span className="font-mono text-cyan-300 truncate">
              {formatBundleKind(available.installer_kind)} ·{" "}
              {available.size > 0 ? formatBytes(available.size) : "未知大小"}
            </span>
          </div>
          <div className="flex items-center justify-between gap-3">
            <span className="text-slate-400 shrink-0">SHA-256 校验</span>
            <span
              className="font-mono text-[11px] text-emerald-300/90 truncate"
              title={available.sha256}
            >
              {available.sha256.slice(0, 16)}...{available.sha256.slice(-12)}
            </span>
          </div>
        </div>

        <div>
          <div className="text-xs font-medium text-slate-300 mb-1.5">更新日志</div>
          <div className="max-h-44 overflow-y-auto rounded-xl bg-slate-950/90 border border-slate-800 px-3.5 py-2.5 text-xs text-slate-300 leading-relaxed whitespace-pre-wrap">
            {available.notes.trim() || "本次发布未附带额外更新说明，可在 GitHub Release 查看详情。"}
          </div>
        </div>

        {hasActiveSession && (
          <div className="flex items-center gap-2 text-[11px] text-amber-300/95 bg-amber-500/10 border border-amber-500/30 rounded-lg px-3 py-2">
            <AlertTriangle className="w-4 h-4 shrink-0" />
            <span>
              检测到当前存在活跃远程会话，启动安装器前将自动断开连接并安全释放所有远程输入。
            </span>
          </div>
        )}

        {isBusy && (
          <div className="rounded-xl bg-slate-900/90 border border-cyan-500/30 p-3 space-y-2 text-xs">
            <div className="flex items-center justify-between">
              <span className="text-cyan-200 flex items-center gap-1.5 font-medium">
                <RefreshCw className="w-3.5 h-3.5 animate-spin" />
                {phase === "downloading"
                  ? "正在从 GitHub 下载安装包..."
                  : phase === "verifying"
                    ? "正在执行 SHA-256 与文件完整性校验..."
                    : "正在拉起 Windows 安装程序并准备重启..."}
              </span>
              <span className="font-mono text-cyan-300">
                {updateState.total_bytes
                  ? `${formatBytes(updateState.downloaded_bytes)} / ${formatBytes(updateState.total_bytes)} (${pct}%)`
                  : `${formatBytes(updateState.downloaded_bytes)}`}
              </span>
            </div>
            <div className="h-2 rounded-full bg-slate-800 overflow-hidden">
              <div
                className="h-full bg-gradient-to-r from-cyan-400 to-emerald-400 transition-all duration-150"
                style={{
                  width: `${phase === "downloading" ? pct : 100}%`,
                }}
              />
            </div>
          </div>
        )}

        {updateState.error && (
          <div className="flex items-start gap-2 text-xs text-rose-200 bg-rose-500/10 border border-rose-500/35 rounded-lg px-3 py-2.5">
            <AlertTriangle className="w-4 h-4 shrink-0 mt-0.5 text-rose-400" />
            <span className="break-words">{updateState.error}</span>
          </div>
        )}

        {updateState.cached_installer_ready && !isBusy && (
          <div className="flex items-center gap-2 text-[11px] text-emerald-300 bg-emerald-500/10 border border-emerald-500/25 rounded-lg px-3 py-2">
            <ShieldCheck className="w-4 h-4 shrink-0" />
            <span>安装包已在本地缓存并通过 SHA-256 校验，点击即可直接覆盖更新并重启。</span>
          </div>
        )}

        <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
          <button
            type="button"
            onClick={handleOpenGithub}
            className="px-3 py-2 rounded-lg bg-slate-900 hover:bg-slate-800 border border-slate-700 text-xs text-slate-300 flex items-center gap-1.5 transition-colors cursor-pointer"
          >
            <ExternalLink className="w-3.5 h-3.5" />
            <span>在 GitHub 查看</span>
          </button>

          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={isBusy}
              onClick={() => skipUpdateVersion(available.version)}
              className="px-3 py-2 rounded-lg bg-slate-800/80 hover:bg-slate-800 border border-slate-700 text-xs text-slate-300 transition-colors cursor-pointer disabled:opacity-50"
            >
              跳过此版本
            </button>
            <button
              type="button"
              disabled={isBusy}
              onClick={() => setUpdateModalOpen(false)}
              className="px-3 py-2 rounded-lg bg-slate-800 hover:bg-slate-700 border border-slate-700 text-xs text-slate-200 transition-colors cursor-pointer disabled:opacity-50"
            >
              稍后提醒
            </button>
            <button
              type="button"
              disabled={isBusy}
              onClick={() => downloadAndInstallUpdate()}
              className="px-4 py-2 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold text-xs flex items-center gap-1.5 transition-colors cursor-pointer disabled:opacity-50"
            >
              <Download className="w-3.5 h-3.5" />
              <span>
                {isBusy
                  ? "处理中..."
                  : updateState.cached_installer_ready
                    ? "立即安装并重启"
                    : "立即更新并重启"}
              </span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
};

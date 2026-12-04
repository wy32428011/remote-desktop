import React, { useEffect, useState } from "react";
import {
  AlertTriangle,
  Check,
  FileUp,
  FolderOpen,
  Gauge,
  PauseCircle,
  RefreshCw,
  ShieldCheck,
  X,
} from "lucide-react";
import { api } from "../services/tauri";
import { useAppStore } from "../stores/appStore";
import { formatBitrateKbps, formatBytes, formatTransferRate } from "../utils/format";
import { resolveFileBudgetKbps } from "../utils/videoOptions";

export const FileTransferPage: React.FC = () => {
  const session = useAppStore((s) => s.session);
  const telemetry = useAppStore((s) => s.telemetry);
  const config = useAppStore((s) => s.config);
  const transfers = useAppStore((s) => s.transfers);
  const fileHistory = useAppStore((s) => s.fileHistory);
  const pendingFileOffers = useAppStore((s) => s.pendingFileOffers);
  const removeFileOffer = useAppStore((s) => s.removeFileOffer);
  const refreshTransfers = useAppStore((s) => s.refreshTransfers);
  const pushToast = useAppStore((s) => s.pushToast);

  const [selectedPath, setSelectedPath] = useState("");
  const [sending, setSending] = useState(false);

  useEffect(() => {
    void refreshTransfers();
  }, [refreshTransfers]);

  const handleBrowse = async () => {
    try {
      const path = await api.pickLocalFile();
      if (path) {
        setSelectedPath(path);
      }
    } catch (e) {
      pushToast("error", `打开文件选择框失败: ${String(e)}`);
    }
  };

  const handleSend = async () => {
    if (!selectedPath.trim()) {
      pushToast("warn", "请先选择要发送的本地文件");
      return;
    }
    setSending(true);
    try {
      await api.sendFile(selectedPath.trim());
      pushToast("success", "已发送 FILE_OFFER，等待对端确认并按 QoS 限速分块传输");
      await refreshTransfers();
    } catch (e) {
      pushToast("error", `发送文件失败: ${String(e)}`);
    } finally {
      setSending(false);
    }
  };

  const handleRespondOffer = async (transferId: number, accept: boolean) => {
    try {
      await api.respondIncomingFileOffer(transferId, accept);
      removeFileOffer(transferId);
      pushToast(accept ? "success" : "info", accept ? "已同意接收文件" : "已拒绝文件请求");
      await refreshTransfers();
    } catch (e) {
      pushToast("error", String(e));
    }
  };

  const sessionActive =
    session?.state === "active" || session?.state === "degraded";
  const isDegraded = Boolean(
    session?.state === "degraded" || session?.degraded || telemetry?.degraded
  );
  const isLowBw = Boolean(session?.low_bandwidth_mode || telemetry?.low_bandwidth_mode);
  const adaptiveLimitOn = config?.file_transfer.adaptive_limit ?? true;
  const fileBudgetKbps = resolveFileBudgetKbps(telemetry, session);

  const isYieldPaused = Boolean(sessionActive && fileBudgetKbps === 0);
  const isYieldThrottled = Boolean(
    sessionActive &&
      fileBudgetKbps != null &&
      fileBudgetKbps > 0 &&
      (isDegraded || isLowBw || fileBudgetKbps < 1000)
  );

  return (
    <div className="space-y-5">
      <div className="flex items-center justify-between">
        <div>
          <h1 className="text-xl font-semibold text-slate-100">文件传输与断点续传</h1>
          <p className="text-xs text-slate-400 mt-1">
            动态分块流传输、全文件 BLAKE3 校验、.rdpart 断点持久化，且双向实时服从 QoS 拥塞退让调度
          </p>
        </div>
        <button
          onClick={() => refreshTransfers()}
          className="px-3 py-1.5 rounded-lg bg-slate-800 hover:bg-slate-700 border border-slate-700 text-xs text-slate-200 flex items-center gap-1.5 cursor-pointer"
        >
          <RefreshCw className="w-3.5 h-3.5" />
          刷新状态
        </button>
      </div>

      {/* 实时 QoS 文件带宽预算与操控让路状态栏 */}
      <section
        className={`rounded-2xl border px-4 py-3 flex flex-wrap items-center justify-between gap-3 text-xs ${
          isYieldPaused
            ? "bg-rose-950/25 border-rose-500/40"
            : isYieldThrottled
              ? "bg-amber-950/25 border-amber-500/40"
              : "console-card border-slate-800/90"
        }`}
      >
        <div className="flex items-start gap-2.5 min-w-0">
          {isYieldPaused ? (
            <PauseCircle className="w-4 h-4 text-rose-400 shrink-0 mt-0.5" />
          ) : isYieldThrottled ? (
            <AlertTriangle className="w-4 h-4 text-amber-400 shrink-0 mt-0.5" />
          ) : (
            <Gauge className="w-4 h-4 text-cyan-400 shrink-0 mt-0.5" />
          )}
          <div className="space-y-0.5 min-w-0">
            <div className="font-semibold text-slate-100 flex flex-wrap items-center gap-2">
              {isYieldPaused ? (
                <span className="text-rose-200">
                  文件传输已自动暂停让路给实时操控 (QoS 预算: 0 kbps)
                </span>
              ) : isYieldThrottled && fileBudgetKbps != null ? (
                <span className="text-amber-200">
                  QoS 弱网退让限速中 · 当前文件预算 {formatBitrateKbps(fileBudgetKbps, 1)}
                </span>
              ) : sessionActive && fileBudgetKbps != null && fileBudgetKbps > 0 ? (
                <span className="text-emerald-200">
                  QoS 实时文件带宽预算：{formatBitrateKbps(fileBudgetKbps, 1)}
                </span>
              ) : (
                <span className="text-slate-200">
                  QoS 实时调度策略：{adaptiveLimitOn ? "自适应限速已启用（操控优先）" : "自适应限速已关闭"}
                </span>
              )}
            </div>
            <div className="text-[11px] text-slate-400">
              {isYieldPaused
                ? "当前检测到链路拥塞或实时键鼠活跃，系统已优先保障鼠标键盘与画面恢复，待网络空闲后将自动恢复续传。"
                : isYieldThrottled
                  ? "窄带或弱网保护期间已动态压低单块大小与吞吐速率，防止文件流量挤占键鼠和关键帧通道。"
                  : adaptiveLimitOn
                    ? "会话期间实时接收 Host/ABR 拥塞预算并响应本地键鼠操作自动退让。"
                    : "当前在系统设置中关闭了 file_transfer.adaptive_limit，弱网下可能与视频/键鼠竞争带宽。"}
            </div>
          </div>
        </div>

        <div className="flex flex-wrap items-center gap-1.5 font-mono text-[11px] shrink-0">
          <span
            className={`px-2 py-0.5 rounded border ${
              adaptiveLimitOn
                ? "bg-emerald-500/15 border-emerald-500/35 text-emerald-300"
                : "bg-amber-500/15 border-amber-500/35 text-amber-300"
            }`}
          >
            自适应退让: {adaptiveLimitOn ? "ON" : "OFF"}
          </span>
          {sessionActive && telemetry?.path_label && (
            <span className="px-2 py-0.5 rounded bg-slate-900 border border-slate-700 text-slate-300">
              {telemetry.path_label}
              {telemetry.rtt_ms != null ? ` · ${telemetry.rtt_ms.toFixed(0)}ms` : ""}
            </span>
          )}
          {isDegraded && (
            <span className="px-2 py-0.5 rounded bg-rose-500/15 border border-rose-500/35 text-rose-200">
              弱网降级中
            </span>
          )}
        </div>
      </section>

      {/* 入站文件传输审批卡片 */}
      {pendingFileOffers.length > 0 && (
        <section className="space-y-2.5">
          {pendingFileOffers.map((offer) => (
            <div
              key={offer.transfer_id}
              className="console-card rounded-2xl border border-cyan-500/45 p-4 flex flex-wrap items-center justify-between gap-4"
            >
              <div>
                <div className="text-sm font-semibold text-cyan-200">
                  对端请求向本机发送文件：{offer.file_name}
                </div>
                <div className="text-xs font-mono text-slate-400 mt-0.5">
                  大小 {formatBytes(offer.total_bytes)} · 来自 {offer.peer_endpoint_id.slice(0, 14)}...
                </div>
              </div>
              <div className="flex items-center gap-2">
                <button
                  onClick={() => handleRespondOffer(offer.transfer_id, false)}
                  className="px-3.5 py-1.5 rounded-lg bg-slate-800 hover:bg-rose-500/20 border border-slate-700 text-xs text-slate-200 flex items-center gap-1 cursor-pointer"
                >
                  <X className="w-3.5 h-3.5" />
                  拒绝
                </button>
                <button
                  onClick={() => handleRespondOffer(offer.transfer_id, true)}
                  className="px-4 py-1.5 rounded-lg bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold text-xs flex items-center gap-1 cursor-pointer"
                >
                  <Check className="w-3.5 h-3.5" />
                  同意接收并校验
                </button>
              </div>
            </div>
          ))}
        </section>
      )}

      {/* 发送文件栏 */}
      <section className="console-card rounded-2xl p-4 space-y-3">
        <div className="text-sm font-semibold text-slate-100">向当前已连接对端发送文件</div>
        <div className="flex flex-wrap gap-2.5">
          <input
            value={selectedPath}
            onChange={(e) => setSelectedPath(e.target.value)}
            placeholder="选择或输入本地文件完整路径..."
            className="flex-1 min-w-[260px] rounded-xl bg-slate-950 border border-slate-800 px-3.5 py-2 text-xs font-mono text-slate-100 focus:border-cyan-400/60 focus:outline-none"
          />
          <button
            onClick={handleBrowse}
            className="px-3.5 py-2 rounded-xl bg-slate-800 hover:bg-slate-700 border border-slate-700 text-xs text-slate-200 flex items-center gap-1.5 cursor-pointer"
          >
            <FolderOpen className="w-4 h-4" />
            浏览文件
          </button>
          <button
            disabled={!sessionActive || sending}
            onClick={handleSend}
            className="px-4 py-2 rounded-xl bg-cyan-500 hover:bg-cyan-400 text-slate-950 font-semibold text-xs flex items-center gap-1.5 cursor-pointer disabled:opacity-40"
          >
            <FileUp className="w-4 h-4" />
            {sending ? "准备哈希..." : "发起传输"}
          </button>
        </div>
        {!sessionActive && (
          <div className="text-[11px] text-amber-300/90">
            当前没有处于激活状态的会话；请先在主页或设备页建立会话（并授权文件传输权限）。
          </div>
        )}
      </section>

      {/* 当前传输队列 */}
      <section className="console-card rounded-2xl p-4 space-y-3">
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold text-slate-100">实时传输进度 ({transfers.length})</h2>
          {isYieldPaused && transfers.some((t) => t.status !== "completed" && t.status !== "error") && (
            <span className="text-[11px] font-mono text-amber-300">
              正在等待实时操控让路窗口...
            </span>
          )}
        </div>
        {transfers.length === 0 ? (
          <div className="py-6 text-center text-xs text-slate-500">本次会话尚无活跃传输任务</div>
        ) : (
          <div className="space-y-2.5">
            {transfers.map((item) => {
              const pct =
                item.total_bytes > 0
                  ? Math.min(100, Math.round((item.transferred_bytes / item.total_bytes) * 100))
                  : 100;
              const isInProgress =
                item.status !== "completed" &&
                item.status !== "error" &&
                item.status !== "rejected";
              return (
                <div
                  key={item.transfer_id}
                  className="rounded-xl bg-slate-900/75 border border-slate-800 p-3 space-y-2"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
                    <div className="flex items-center gap-2">
                      <span className="font-medium text-slate-100">{item.file_name}</span>
                      <span className="px-1.5 py-0.5 rounded bg-slate-800 font-mono text-[10px] text-slate-300">
                        {item.direction === "upload" ? "发送" : "接收"}
                      </span>
                      {isInProgress && isYieldPaused && (
                        <span className="px-1.5 py-0.5 rounded bg-rose-500/15 border border-rose-500/35 text-rose-200 text-[10px] font-mono">
                          让路暂停中
                        </span>
                      )}
                      {isInProgress && isYieldThrottled && fileBudgetKbps != null && (
                        <span className="px-1.5 py-0.5 rounded bg-amber-500/15 border border-amber-500/35 text-amber-200 text-[10px] font-mono">
                          限速 ≤{formatBitrateKbps(fileBudgetKbps, 1)}
                        </span>
                      )}
                      {item.blake3_verified && (
                        <span className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-emerald-500/15 border border-emerald-500/35 text-emerald-300 text-[10px]">
                          <ShieldCheck className="w-3 h-3" /> BLAKE3 已验证
                        </span>
                      )}
                    </div>
                    <div className="font-mono text-slate-300">
                      {formatBytes(item.transferred_bytes)} / {formatBytes(item.total_bytes)} ({pct}%)
                      {item.rate_bytes_per_sec > 0 &&
                        ` · ${formatTransferRate(item.rate_bytes_per_sec)}`}
                    </div>
                  </div>
                  <div className="w-full h-1.5 rounded-full bg-slate-800 overflow-hidden">
                    <div
                      className={`h-full transition-all ${
                        item.status === "error"
                          ? "bg-rose-500"
                          : item.status === "completed"
                            ? "bg-emerald-400"
                            : isYieldPaused
                              ? "bg-amber-400"
                              : "bg-cyan-400"
                      }`}
                      style={{ width: `${pct}%` }}
                    />
                  </div>
                  {item.error && <div className="text-[11px] text-rose-300">{item.error}</div>}
                </div>
              );
            })}
          </div>
        )}
      </section>

      {/* SQLite 断点/历史记录 */}
      <section className="console-card rounded-2xl p-4 space-y-3">
        <h2 className="text-sm font-semibold text-slate-100">持久化断点与完成记录</h2>
        <div className="overflow-x-auto">
          <table className="w-full text-left border-collapse text-xs">
            <thead>
              <tr className="border-b border-slate-800 text-slate-400">
                <th className="py-2 pr-3 font-medium">文件名</th>
                <th className="py-2 pr-3 font-medium">已落盘 / 总大小</th>
                <th className="py-2 pr-3 font-medium">状态</th>
                <th className="py-2 font-medium">BLAKE3 摘要</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-slate-800/70">
              {fileHistory.map((row) => (
                <tr key={row.transfer_id} className="hover:bg-slate-900/40">
                  <td className="py-2 pr-3 font-medium text-slate-200">{row.file_name}</td>
                  <td className="py-2 pr-3 font-mono text-slate-300">
                    {formatBytes(row.offset)} / {formatBytes(row.total_bytes)}
                  </td>
                  <td className="py-2 pr-3 font-mono text-cyan-300">{row.status}</td>
                  <td className="py-2 font-mono text-[11px] text-slate-400 truncate max-w-[240px]">
                    {row.hash}
                  </td>
                </tr>
              ))}
              {fileHistory.length === 0 && (
                <tr>
                  <td colSpan={4} className="py-5 text-center text-slate-500">
                    暂无历史文件传输记录
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
      </section>
    </div>
  );
};
